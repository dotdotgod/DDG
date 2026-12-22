use super::{
    Caller, HostService, HostState, busy, ensure_visible, find_tab, is_overlay,
    new_tab, running_close_target, validate_launch,
};
use ddg_agents_proto::{
    frame::{CONTROL_CHANNEL, FrameKind, encode_frame},
    host::{RoomVisibility, SessionCreateResult, SessionMoveTarget, view_control::*},
    id::{BROWSER_PREFIX, parse_browser_id, parse_session_id},
    rpc::{ErrorKind, Notification, RpcError},
};
use serde_json::json;
use std::{
    collections::HashMap,
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING: usize = 16;

type Outcome = Result<ViewControlResult, RpcError>;

struct Pending {
    caller: u64,
    native: u64,
    scope: Scope,
    deadline: Instant,
    command: Option<ViewCommand>,
    reply: oneshot::Sender<Outcome>,
}

enum Scope {
    Operator,
    Run(ViewRun),
    Child(ChildPlacement),
}

struct ChildPlacement {
    parent: ViewRun,
    child: ViewRun,
    token: String,
    layout: ViewLayout,
}

#[derive(Default)]
pub(super) struct ViewControlState {
    native: HashMap<u64, bool>,
    pending: HashMap<String, Pending>,
}

impl ViewControlState {
    pub(super) fn revoke_connection(&mut self, conn: u64) {
        self.native.remove(&conn);
        for (_, pending) in self
            .pending
            .extract_if(|_, p| p.caller == conn || p.native == conn)
        {
            let error = if pending.command.is_some() {
                unavailable(
                    "native_unavailable",
                    "view control connection closed before claim",
                )
            } else {
                unavailable(
                    "view_control_uncertain",
                    "view control connection closed after claim; check state before retrying",
                )
            };
            let _ = pending.reply.send(Err(error));
        }
    }
}

fn unavailable(code: &str, message: &str) -> RpcError {
    RpcError::with_code(ErrorKind::Unavailable, code, message, None)
}

fn denied() -> RpcError {
    RpcError::permission_denied("view controls cannot target another session run")
}

fn active_run(st: &HostState, id: &str) -> Result<ViewRun, RpcError> {
    let (_, tab) = find_tab(&st.catalog, id)?;
    if !st.term.is_alive() || !running_close_target(tab) || is_overlay(tab) || busy(&st.ops, id) {
        return Err(RpcError::session_not_running(
            "session is not an eligible live run",
        ));
    }
    if tab.plugin_origin.is_some() {
        return Err(RpcError::permission_denied(
            "plugin sessions are not eligible for view controls",
        ));
    }
    Ok(ViewRun {
        session_id: id.into(),
        run_generation: tab.run_generation,
    })
}

fn authenticated_run(st: &HostState, token: &str) -> Result<ViewRun, RpcError> {
    let caller = st.tokens.verify(token)?;
    let run = active_run(st, &caller.session_id)?;
    if caller.run_generation != run.run_generation {
        return Err(denied());
    }
    Ok(run)
}

fn check_run(st: &HostState, expected: &ViewRun) -> Result<(), RpcError> {
    if active_run(st, &expected.session_id)? != *expected {
        return Err(RpcError::generation_mismatch("session run changed"));
    }
    Ok(())
}

impl ChildPlacement {
    fn check_child(&self, st: &HostState) -> Result<(), RpcError> {
        check_run(st, &self.parent)?;
        check_run(st, &self.child)?;
        if authenticated_run(st, &self.token)? != self.parent {
            return Err(denied());
        }
        let (_, child) = find_tab(&st.catalog, &self.child.session_id)?;
        if child.parent_session_id.as_deref() != Some(self.parent.session_id.as_str())
            || child.parent_host_id.as_ref().is_some_and(|host| host != &st.catalog.host_id)
        {
            return Err(denied());
        }
        Ok(())
    }

    fn check_layout(&self, st: &HostState) -> Result<(), RpcError> {
        self.check_child(st)?;
        let (room, _) = find_tab(&st.catalog, &self.child.session_id)?;
        let (parent_room, _) = find_tab(&st.catalog, &self.parent.session_id)?;
        let valid = match self.layout {
            ViewLayout::Modal => room.visibility == RoomVisibility::Hidden,
            ViewLayout::Tab => room.visibility == RoomVisibility::Visible && room.id == parent_room.id,
            ViewLayout::Split { .. } => room.visibility == RoomVisibility::Visible
                && room.id == parent_room.id
                && room.layout.as_ref().is_some_and(|layout| layout.groups.iter().any(|group| {
                    group.contains(&self.child.session_id) && group.contains(&self.parent.session_id)
                })),
            _ => false,
        };
        if !valid {
            return Err(super::conflict("child placement changed"));
        }
        Ok(())
    }
}

fn view_target(st: &HostState, v2: bool) -> Result<u64, RpcError> {
    let mut native = st.view_control.native.iter();
    let (&target, &placement_v2) = native.next().ok_or_else(|| unavailable(
        "native_unavailable", "no connected local DDG Native window supports view controls",
    ))?;
    if native.next().is_some() {
        return Err(unavailable("native_ambiguous", "more than one local DDG Native connection is registered"));
    }
    if v2 && !placement_v2 {
        return Err(unavailable("native_update_required", "DDG Native does not support explicit view placement"));
    }
    Ok(target)
}

fn legacy_result(mut result: ViewControlResult) -> ViewControlResult {
    let normalize = |browser: &mut BrowserViewInfo| {
        browser.layout = match browser.layout {
            ViewLayout::Tab => ViewLayout::Background,
            ViewLayout::Modal => ViewLayout::Single,
            layout => layout,
        };
    };
    match &mut result {
        ViewControlResult::Browser { browser } => normalize(browser),
        ViewControlResult::Browsers { browsers } => browsers.iter_mut().for_each(normalize),
        ViewControlResult::Changed { .. } => {}
    }
    result
}

fn validate(command: &ViewCommand) -> Result<(), RpcError> {
    match command {
        ViewCommand::Create { url, layout, .. } => {
            if url
                .as_ref()
                .is_some_and(|url| url.is_empty() || url.len() > 8192)
            {
                return Err(RpcError::invalid_params("invalid initial browser URL"));
            }
            if !layout.valid() {
                return Err(RpcError::invalid_params("invalid split ratio"));
            }
        }
        ViewCommand::Layout { layout, .. }
            if *layout == ViewLayout::Background || !layout.valid() =>
        {
            return Err(RpcError::invalid_params("invalid session layout"));
        }
        _ => {}
    }
    if let Some(id) = command.session_target() {
        parse_session_id(id).map_err(|_| RpcError::invalid_params("expected a session ID"))?;
    } else if let ViewCommand::Focus { id }
    | ViewCommand::Layout { id, .. }
    | ViewCommand::Background { id }
    | ViewCommand::Close { id } = command
    {
        if !id.starts_with(BROWSER_PREFIX) || parse_browser_id(id).is_err() {
            return Err(RpcError::invalid_params("expected a browser ID"));
        }
    }
    Ok(())
}

impl HostService {
    pub(crate) async fn view_operator_pid(&self, pid: u32) -> bool {
        let Ok(term) = self.term() else { return false };
        let Ok(list) = term
            .call::<ddg_agents_proto::terminal::PtyListResult>("pty.list", json!({}))
            .await
        else {
            return false;
        };
        super::service_registry::inspect::outside_process_tree(pid, |pid| {
            list.ptys.iter().any(|pty| pty.pid == pid) || self.is_plugin_pid(pid)
        })
    }

    pub(crate) fn view_control_ready(
        &self,
        conn: u64,
        placement_v2: bool,
        live: impl FnOnce() -> bool,
    ) -> Result<(), RpcError> {
        let mut st = self.lock();
        if !live() || !st.clients.iter().any(|c| c.conn_id == conn) {
            return Err(denied());
        }
        st.view_control.native.insert(conn, placement_v2);
        Ok(())
    }

    pub(crate) fn revoke_view_control(&self, conn: u64) {
        self.lock().view_control.revoke_connection(conn);
    }

    pub(crate) async fn view_control_run(
        &self,
        conn: u64,
        params: ViewControlParams,
        v2: bool,
        live: impl FnOnce() -> bool,
    ) -> Outcome {
        validate(&params.command)?;
        let target = params.command.session_target().map(str::to_owned);
        if !v2 && matches!(params.command,
            ViewCommand::Create { layout: ViewLayout::Tab | ViewLayout::Modal, .. }
            | ViewCommand::Layout { layout: ViewLayout::Tab | ViewLayout::Modal, .. })
        {
            return Err(RpcError::invalid_params("explicit view placement requires v2"));
        }
        self.request_view(conn, params.command, v2, live, |st| {
            match params.session_token {
                Some(token) => {
                    let run = authenticated_run(st, &token)?;
                    if target.as_ref().is_some_and(|id| id != &run.session_id) {
                        return Err(denied());
                    }
                    Ok(Scope::Run(run))
                }
                None => target.as_deref().map_or(Ok(Scope::Operator), |id| {
                    active_run(st, id).map(Scope::Run)
                }),
            }
        }).await.map(|result| if v2 { result } else { legacy_result(result) })
    }

    async fn request_view(
        &self,
        conn: u64,
        command: ViewCommand,
        v2: bool,
        live: impl FnOnce() -> bool,
        authorize: impl FnOnce(&HostState) -> Result<Scope, RpcError>,
    ) -> Outcome {
        let (request, reply, deadline) = {
            let mut st = self.lock();
            if !live() {
                return Err(denied());
            }
            let scope = authorize(&st)?;
            let target = view_target(&st, v2)?;
            if st.view_control.pending.len() >= MAX_PENDING {
                return Err(unavailable(
                    "native_busy",
                    "DDG Native has too many pending view controls",
                ));
            }
            let sink = st
                .clients
                .iter()
                .find(|client| client.conn_id == target)
                .ok_or_else(|| unavailable("native_unavailable", "DDG Native disconnected"))?;
            let request = Uuid::new_v4().to_string();
            let ticket = ViewControlTicket {
                conn_id: target,
                request: request.clone(),
            };
            let note = serde_json::to_vec(&Notification::new(VIEW_CONTROL_PENDING, json!(ticket)))
                .map_err(super::internal)?;
            let frame =
                encode_frame(CONTROL_CHANNEL, FrameKind::Data, &note).map_err(super::internal)?;
            let deadline = Instant::now() + TIMEOUT;
            sink.tx
                .send(frame)
                .map_err(|_| unavailable("native_unavailable", "DDG Native disconnected"))?;
            let (tx, rx) = oneshot::channel();
            st.view_control.pending.insert(
                request.clone(),
                Pending {
                    caller: conn,
                    native: target,
                    scope,
                    reply: tx,
                    deadline,
                    command: Some(command),
                },
            );
            (request, rx, deadline)
        };
        let reply = tokio::time::timeout_at(deadline, reply).await;
        let pending = self.lock().view_control.pending.remove(&request);
        match reply {
            Ok(Ok(result)) => result,
            _ if pending.is_some_and(|pending| pending.command.is_some()) => Err(unavailable(
                "native_unavailable",
                "DDG Native did not claim the request",
            )),
            _ => Err(unavailable(
                "view_control_uncertain",
                "no acknowledgement from DDG Native; check state before retrying",
            )),
        }
    }

    pub(crate) async fn view_child_create(
        &self,
        conn: u64,
        p: ViewChildCreateParams,
        live: impl Fn() -> bool,
    ) -> Result<SessionCreateResult, RpcError> {
        use ddg_agents_proto::host::DEFAULT_SPLIT_RATIO_BP;

        if !matches!(p.layout, ViewLayout::Tab | ViewLayout::Modal | ViewLayout::Split { ratio_bp: DEFAULT_SPLIT_RATIO_BP, .. }) {
            return Err(RpcError::invalid_params("expected tab, modal, or a default-ratio split"));
        }
        validate_launch(&p.executor, p.agent_profile.as_deref())?;
        let (parent, parent_room, service_parent) = {
            let st = self.lock();
            if !live() {
                return Err(denied());
            }
            let parent = authenticated_run(&st, &p.session_token)?;
            view_target(&st, true)?;
            let (room, _) = find_tab(&st.catalog, &parent.session_id)?;
            if p.layout != ViewLayout::Modal {
                ensure_visible(room)?;
            }
            let caller = Caller {
                sender_name: None,
                session_id: parent.session_id.clone(),
                host_id: self.host_id.clone(),
                is_remote: false,
            };
            let service_parent = st.session_service_parent(&caller, &p.session_token);
            (parent, room.id.clone(), service_parent)
        };
        let mut tab = new_tab(p.cwd, p.executor, p.name.clone(), p.agent_profile, p.name)?;
        tab.parent_session_id = Some(parent.session_id.clone());
        let child = ViewRun { session_id: tab.id.clone(), run_generation: tab.run_generation };
        let inherit = p.cols.is_none() || p.rows.is_none();
        let parent_pty = if inherit { self.live_parent_pty(&parent.session_id).await? } else { None };
        let (cols, rows) = parent_pty.as_ref().map_or((80, 24), |pty| (pty.cols, pty.rows));
        let default_size = p.cols.is_none() && p.rows.is_none()
            && parent_pty.as_ref().is_none_or(|pty| pty.awaiting_initial_fit);
        let grant = ChildPlacement { parent, child, token: p.session_token, layout: p.layout };
        let room = self.create_checked(
            self.create_target(None)?, tab, (p.cols.unwrap_or(cols), p.rows.unwrap_or(rows)),
            default_size, false, service_parent, |st| {
                if !live() || authenticated_run(st, &grant.token)? != grant.parent {
                    return Err(denied());
                }
                let (room, _) = find_tab(&st.catalog, &grant.parent.session_id)?;
                if room.id != parent_room {
                    return Err(super::conflict("parent room changed"));
                }
                view_target(st, true).map(|_| ())
            },
        ).await?;
        let mut session = self.summary(&room, room.tabs.last().expect("created child"));
        let child_id = grant.child.session_id.clone();
        let placement_error = |mut error: RpcError| {
            error.message = format!("created {child_id} but placement failed: {}; check ddg session ls --include-hidden before retrying", error.message);
            error
        };
        let target = match grant.layout {
            ViewLayout::Tab => Some(SessionMoveTarget::ExistingRoom { room_id: parent_room.clone() }),
            ViewLayout::Split { axis, .. } => Some(SessionMoveTarget::ParentSplit {
                parent_id: grant.parent.session_id.clone(),
                expected_run_generation: grant.child.run_generation,
                axis,
            }),
            _ => None,
        };
        if let Some(target) = target {
            let moved = (|| {
                let mut st = self.lock();
                if !live() {
                    return Err(denied());
                }
                view_target(&st, true)?;
                grant.check_child(&st)?;
                let (room, _) = find_tab(&st.catalog, &grant.parent.session_id)?;
                if room.id != parent_room {
                    return Err(super::conflict("parent room changed"));
                }
                self.move_tab_locked(&mut st, &child_id, target, None)
            })().map_err(placement_error)?;
            session = moved.0.session;
        }
        let command = ViewCommand::Layout { id: child_id.clone(), layout: grant.layout };
        self.request_view(conn, command, true, live, |st| {
            grant.check_layout(st)?;
            Ok(Scope::Child(grant))
        }).await.map_err(placement_error)?;
        Ok(SessionCreateResult { session })
    }

    pub(crate) fn view_control_claim(
        &self,
        conn: u64,
        ticket: ViewControlTicket,
        live: impl FnOnce() -> bool,
    ) -> Result<ViewControlJob, RpcError> {
        let mut st = self.lock();
        if !live() {
            return Err(denied());
        }
        let pending = st
            .view_control
            .pending
            .get(&ticket.request)
            .filter(|p| ticket.conn_id == conn && p.native == conn && p.command.is_some())
            .ok_or_else(denied)?;
        let deadline = pending.deadline;
        let min_catalog_seq = matches!(pending.scope, Scope::Child(_)).then_some(st.seq);
        let result = if deadline <= Instant::now() {
            Err(unavailable("native_unavailable", "view control expired"))
        } else {
            match &pending.scope {
                Scope::Operator => Ok(st.catalog.rooms.iter().flat_map(|r| r.tabs.iter())
                    .filter_map(|tab| active_run(&st, &tab.id).ok()).collect()),
                Scope::Run(run) => check_run(&st, run).map(|()| vec![run.clone()]),
                Scope::Child(grant) => grant.check_layout(&st)
                    .map(|()| vec![grant.parent.clone(), grant.child.clone()]),
            }
        };
        let ttl_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        let result = result.and_then(|runs| {
            if ttl_ms != 0 {
                Ok(runs)
            } else {
                Err(unavailable("native_unavailable", "view control expired"))
            }
        });
        match result {
            Ok(runs) => {
                let command = st
                    .view_control
                    .pending
                    .get_mut(&ticket.request)
                    .unwrap()
                    .command
                    .take()
                    .unwrap();
                Ok(ViewControlJob {
                    command,
                    runs,
                    min_catalog_seq,
                    ttl_ms,
                })
            }
            Err(error) => {
                let pending = st.view_control.pending.remove(&ticket.request).unwrap();
                let _ = pending.reply.send(Err(error.clone()));
                Err(error)
            }
        }
    }

    pub(crate) fn view_control_ack(
        &self,
        conn: u64,
        ack: ViewControlAck,
        live: impl FnOnce() -> bool,
    ) -> Result<(), RpcError> {
        let mut st = self.lock();
        if !live() {
            return Err(denied());
        }
        let ticket = ack.ticket;
        if !st
            .view_control
            .pending
            .get(&ticket.request)
            .is_some_and(|p| ticket.conn_id == conn && p.native == conn && p.command.is_none())
        {
            return Err(denied());
        }
        let pending = st.view_control.pending.remove(&ticket.request).unwrap();
        let _ = pending.reply.send(ack.outcome);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::host_service::tests::{CHILD, Fixture, PARENT, VISIBLE, fixture_catalog};
    use ddg_agents_proto::{frame::HEADER_LEN, host::{DEFAULT_SPLIT_RATIO_BP, ExecutorSpec, SplitAxis}};
    use tokio::sync::mpsc;

    fn local_native(host: &HostService, conn: u64) -> mpsc::UnboundedReceiver<Vec<u8>> {
        let (send, recv) = mpsc::unbounded_channel();
        host.register_client(conn, send);
        host.view_control_ready(conn, false, || true).unwrap();
        recv
    }

    async fn pending(recv: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> ViewControlTicket {
        let bytes = tokio::time::timeout(Duration::from_secs(1), recv.recv())
            .await
            .unwrap()
            .unwrap();
        let note: Notification = serde_json::from_slice(&bytes[HEADER_LEN..]).unwrap();
        assert_eq!(note.method, VIEW_CONTROL_PENDING);
        serde_json::from_value(note.params).unwrap()
    }

    #[tokio::test]
    async fn browser_control_host_only_accepts_scoped_claim_and_matching_ack() {
        let f = Fixture::new(fixture_catalog()).await;
        let token = f.host.lock().tokens.issue(PARENT, 1).unwrap();
        let params = || ViewControlParams {
            session_token: Some(token.clone()),
            command: ViewCommand::Create {
                parent: None,
                url: None,
                layout: ViewLayout::Background,
            },
        };
        assert_eq!(
            f.host
                .view_control_run(1, params(), false, || true)
                .await
                .unwrap_err()
                .data
                .code
                .as_deref(),
            Some("native_unavailable")
        );
        let wrong = ViewControlParams {
            command: ViewCommand::Focus { id: CHILD.into() },
            ..params()
        };
        assert_eq!(
            f.host
                .view_control_run(1, wrong, false, || true)
                .await
                .unwrap_err()
                .data
                .kind,
            ErrorKind::PermissionDenied
        );
        let mut events = local_native(&f.host, 2);
        let start = || {
            let host = f.host.clone();
            let params = params();
            tokio::spawn(async move { host.view_control_run(1, params, false, || true).await })
        };
        let running = start();
        let ticket = pending(&mut events).await;
        assert!(
            f.host
                .view_control_claim(3, ticket.clone(), || true)
                .is_err()
        );
        let ack = || ViewControlAck {
            ticket: ticket.clone(),
            outcome: Ok(ViewControlResult::Browsers { browsers: vec![] }),
        };
        assert!(f.host.view_control_ack(2, ack(), || true).is_err());
        let job = f
            .host
            .view_control_claim(2, ticket.clone(), || true)
            .unwrap();
        assert_eq!(
            job.runs,
            [ViewRun {
                session_id: PARENT.into(),
                run_generation: 1
            }]
        );
        assert_eq!(job.min_catalog_seq, None);
        assert!(job.ttl_ms > 0 && job.ttl_ms <= 5000);
        assert!(
            f.host
                .view_control_claim(2, ticket.clone(), || true)
                .is_err()
        );
        assert!(f.host.view_control_ack(3, ack(), || true).is_err());
        f.host.view_control_ack(2, ack(), || true).unwrap();
        assert!(running.await.unwrap().is_ok());
        assert!(f.host.view_control_ack(2, ack(), || true).is_err());

        let expired = start();
        let ticket = pending(&mut events).await;
        f.host
            .lock()
            .view_control
            .pending
            .get_mut(&ticket.request)
            .unwrap()
            .deadline = Instant::now();
        assert!(f.host.view_control_claim(2, ticket, || true).is_err());
        assert_eq!(
            expired.await.unwrap().unwrap_err().data.code.as_deref(),
            Some("native_unavailable")
        );

        let restarted = start();
        let before_restart = pending(&mut events).await;
        f.host.lock().catalog.rooms[0].tabs[0].run_generation = 2;
        assert!(
            f.host
                .view_control_claim(2, before_restart, || true)
                .is_err()
        );
        assert_eq!(
            restarted.await.unwrap().unwrap_err().data.code.as_deref(),
            Some("generation_mismatch")
        );
    }

    #[tokio::test]
    async fn browser_control_client_disconnect_revokes_pending_request() {
        let f = Fixture::new(fixture_catalog()).await;
        let mut events = local_native(&f.host, 2);
        let host = f.host.clone();
        let running = tokio::spawn(async move {
            host.view_control_run(
                1,
                ViewControlParams {
                    session_token: None,
                    command: ViewCommand::List,
                },
                false,
                || true,
            )
            .await
        });
        let ticket = pending(&mut events).await;
        f.host.disconnect_conn(1);
        assert!(f.host.view_control_claim(2, ticket, || true).is_err());
        assert!(running.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn placement_negotiates_native_and_keeps_v1_browser_list_readable() {
        let f = Fixture::new(fixture_catalog()).await;
        let mut events = local_native(&f.host, 2);
        let params = || ViewControlParams { session_token: None, command: ViewCommand::List };
        assert_eq!(f.host.view_control_run(1, params(), true, || true).await
            .unwrap_err().data.code.as_deref(), Some("native_update_required"));
        assert!(events.try_recv().is_err());
        f.host.view_control_ready(2, true, || true).unwrap();
        for v2 in [false, true] {
            let host = f.host.clone();
            let result = tokio::spawn(async move { host.view_control_run(1, params(), v2, || true).await });
            let ticket = pending(&mut events).await;
            f.host.view_control_claim(2, ticket.clone(), || true).unwrap();
            let browsers = [ViewLayout::Modal, ViewLayout::Tab].into_iter().map(|layout| BrowserViewInfo {
                id: "brw_fixture".into(),
                parent: ViewRun { session_id: PARENT.into(), run_generation: 1 },
                layout,
            }).collect();
            f.host.view_control_ack(2, ViewControlAck { ticket, outcome: Ok(ViewControlResult::Browsers { browsers }) }, || true).unwrap();
            let ViewControlResult::Browsers { browsers } = result.await.unwrap().unwrap() else { panic!("expected list") };
            let layouts: Vec<_> = browsers.iter().map(|b| b.layout).collect();
            assert_eq!(layouts, if v2 { [ViewLayout::Modal, ViewLayout::Tab] } else { [ViewLayout::Single, ViewLayout::Background] });
        }
    }

    fn child_params(token: String, layout: ViewLayout) -> ViewChildCreateParams {
        ViewChildCreateParams {
            session_token: token, layout, cwd: None, name: Some("worker".into()), agent_profile: Some("pi".into()),
            executor: ExecutorSpec::DefaultShell, cols: Some(100), rows: Some(32),
        }
    }

    #[tokio::test]
    async fn child_placement_keeps_spawn_identity_and_scopes_native_job_to_exact_runs() {
        for layout in [ViewLayout::Tab, ViewLayout::Modal, ViewLayout::Split {
            axis: SplitAxis::Vertical, ratio_bp: DEFAULT_SPLIT_RATIO_BP,
        }] {
            let mut f = Fixture::new(fixture_catalog()).await;
            let token = f.host.lock().tokens.issue(PARENT, 1).unwrap();
            let mut events = local_native(&f.host, 2);
            assert_eq!(f.host.view_child_create(1, child_params(token.clone(), layout), || true).await
                .unwrap_err().data.code.as_deref(), Some("native_update_required"));
            f.host.view_control_ready(2, true, || true).unwrap();
            assert_eq!(f.host.view_child_create(1, child_params("invalid".into(), layout), || true).await
                .unwrap_err().data.code.as_deref(), Some("token_invalid"));
            let host = f.host.clone();
            let create = tokio::spawn(async move { host.view_child_create(1, child_params(token, layout), || true).await });
            let spawn = f.expect("pty.spawn").await;
            let id = spawn.params["session_id"].as_str().unwrap().to_owned();
            assert_eq!(spawn.params["run_generation"], 1);
            f.reply(spawn, json!({"pty_id": 12, "pid": 112})).await;
            let ticket = pending(&mut events).await;
            let job = f.host.view_control_claim(2, ticket.clone(), || true).unwrap();
            assert_eq!(job.command, ViewCommand::Layout { id: id.clone(), layout });
            assert_eq!(job.min_catalog_seq, Some(f.host.lock().seq));
            assert_eq!(job.runs, [ViewRun { session_id: PARENT.into(), run_generation: 1 }, ViewRun { session_id: id.clone(), run_generation: 1 }]);
            f.host.view_control_ack(2, ViewControlAck { ticket, outcome: Ok(ViewControlResult::Changed { id: id.clone() }) }, || true).unwrap();
            let session = create.await.unwrap().unwrap().session;
            assert_eq!(session.session_id, id);
            assert_eq!(session.parent_session_id.as_deref(), Some(PARENT));
            assert_eq!(session.run_generation, 1);
            let st = f.host.lock();
            let (room, tab) = find_tab(&st.catalog, &id).unwrap();
            assert_eq!(tab.pty_id, Some(12));
            assert_eq!(tab.name.as_deref(), Some("worker"));
            if layout == ViewLayout::Modal {
                assert_eq!(room.visibility, RoomVisibility::Hidden);
            } else {
                assert_eq!(room.id, VISIBLE);
                let paired = room.layout.as_ref().is_some_and(|l| l.groups.iter().any(|g| g.contains(PARENT) && g.contains(&id)));
                assert_eq!(paired, matches!(layout, ViewLayout::Split { .. }));
            }
        }
    }

    #[tokio::test]
    async fn child_placement_rechecks_parent_and_child_generations_and_token_at_claim() {
        for change in ["parent", "child", "revoke", "lineage"] {
            let mut f = Fixture::new(fixture_catalog()).await;
            let token = f.host.lock().tokens.issue(PARENT, 1).unwrap();
            let mut events = local_native(&f.host, 2);
            f.host.view_control_ready(2, true, || true).unwrap();
            let host = f.host.clone();
            let create = tokio::spawn(async move { host.view_child_create(1, child_params(token, ViewLayout::Modal), || true).await });
            let spawn = f.expect("pty.spawn").await;
            let id = spawn.params["session_id"].as_str().unwrap().to_owned();
            f.reply(spawn, json!({"pty_id": 12, "pid": 112})).await;
            let ticket = pending(&mut events).await;
            {
                let mut st = f.host.lock();
                match change {
                    "parent" => st.catalog.rooms[0].tabs[0].run_generation += 1,
                    "child" => st.catalog.rooms.iter_mut().flat_map(|r| r.tabs.iter_mut())
                        .find(|tab| tab.id == id).unwrap().run_generation += 1,
                    "revoke" => st.tokens.revoke(PARENT, 1),
                    "lineage" => st.catalog.rooms.iter_mut().flat_map(|r| r.tabs.iter_mut())
                        .find(|tab| tab.id == id).unwrap().parent_host_id = Some("foreign".into()),
                    _ => unreachable!(),
                }
            }
            assert!(f.host.view_control_claim(2, ticket, || true).is_err());
            let error = create.await.unwrap().unwrap_err();
            assert!(error.message.contains(&format!("created {id} but placement failed")), "{error:?}");
            assert_eq!(find_tab(&f.host.lock().catalog, &id).unwrap().1.pty_id, Some(12));
        }
    }
}
