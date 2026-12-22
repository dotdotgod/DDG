use super::{HostService, HostState, RpcError, busy, conflict, running_parent};
use ddg_agents_proto::{
    host::{
        BROWSER_AGENT_MAX_SEQUENCE, BrowserAgentMode, BrowserAgentRequest, BrowserAgentResult,
        BrowserAgentSendParams, BrowserAgentWork, BrowserPointerAction, BrowserPointerPollParams,
        BrowserPointerPollResult, BrowserPointerSendParams,
    },
    process_name::strip_update_backup_suffix,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

// Five missed 100 ms Native polls expire the lease; no input is stored for later reconnects.
const LEASE_TTL: Duration = Duration::from_millis(500);
const ACTION_TTL: Duration = Duration::from_millis(500);
const MAX_QUEUED: usize = 4;
const REQUEST_TTL: Duration = Duration::from_secs(5);

pub(in crate::host_service) struct PointerLease {
    generation: u64,
    conn_id: u64,
    grant: String,
    expires_at: Instant,
    queue: VecDeque<(Instant, BrowserPointerAction)>,
    mode: Option<BrowserAgentMode>,
    last_request: u64,
    pending: Option<PendingRequest>,
}

struct PendingRequest {
    id: u64,
    request: Option<BrowserAgentRequest>,
    screenshot: bool,
    expires_at: Instant,
    reply: tokio::sync::oneshot::Sender<BrowserAgentResult>,
}

impl PointerLease {
    fn prune_requests(&mut self, now: Instant) -> Result<(), RpcError> {
        if self.pending.as_ref().is_some_and(|p| now >= p.expires_at || p.reply.is_closed()) {
            let abandoned = self.pending.take().unwrap();
            if abandoned.request.is_none() {
                // Already handed to Native; expire the lease so delayed input cannot run on retry.
                self.revoke(now);
                return Err(no_grant());
            }
        }
        Ok(())
    }

    fn revoke(&mut self, now: Instant) {
        self.expires_at = now;
        self.queue.clear();
        self.pending = None;
    }
}

fn no_grant() -> RpcError {
    RpcError::permission_denied("no active Browser page for this agent run; open or select an eligible child Browser in Native")
}

fn check_parent(st: &HostState, id: &str, generation: u64) -> Result<(), RpcError> {
    let tab = running_parent(&st.catalog, id)
        .filter(|tab| tab.run_generation == generation && st.term.is_alive())
        .ok_or_else(|| {
            RpcError::generation_mismatch(
                "browser parent is not running at the requested generation",
            )
        })?;
    if tab.plugin_origin.is_some() || tab.agent_profile.is_none() {
        return Err(RpcError::permission_denied(
            "browser pointer requires an agent profile session",
        ));
    }
    if busy(&st.ops, id) {
        return Err(conflict("session lifecycle operation in flight"));
    }
    if st.activities.get(id)
        .filter(|a| a.run_generation == generation)
        .and_then(|a| a.foreground.as_ref())
        .is_some_and(|fg| is_shell(&fg.comm))
    {
        return Err(no_grant());
    }
    Ok(())
}

fn is_shell(comm: &str) -> bool {
    let name = comm.rsplit(['/', '\\']).next().unwrap_or(comm).trim_start_matches('-');
    let name = strip_update_backup_suffix(name).to_ascii_lowercase();
    matches!(
        name.strip_suffix(".exe").unwrap_or(&name),
        "sh" | "bash" | "zsh" | "fish" | "dash" | "nu" | "pwsh" | "powershell" | "cmd"
            | "elvish" | "xonsh" | "tcsh" | "csh" | "ksh" | "ion"
    )
}

impl HostState {
    pub(in crate::host_service) fn expire_browser_pointer_run(&mut self, id: &str, generation: u64) {
        if let Some(lease) = self.ops.browser_pointer.get_mut(id)
            && lease.generation == generation
        {
            // Keep the grant ID so the next poll cannot revive the old consent.
            lease.revoke(Instant::now());
        }
    }

    pub(in crate::host_service) fn prune_browser_pointer(&mut self) {
        self.ops.browser_pointer.retain(|id, lease| {
            running_parent(&self.catalog, id).is_some_and(|tab| {
                tab.run_generation == lease.generation
                    && tab.agent_profile.is_some()
                    && tab.plugin_origin.is_none()
            })
        });
    }

    pub(super) fn revoke_browser_pointer_run(&mut self, id: &str, generation: u64) {
        if self
            .ops
            .browser_pointer
            .get(id)
            .is_some_and(|lease| lease.generation == generation)
        {
            self.ops.browser_pointer.remove(id);
        }
    }
}

impl HostService {
    pub(crate) fn revoke_browser_pointer_connection(&self, conn_id: u64) {
        let now = Instant::now();
        for lease in self
            .lock()
            .ops
            .browser_pointer
            .values_mut()
            .filter(|lease| lease.conn_id == conn_id)
        {
            lease.revoke(now);
        }
    }

    pub(crate) fn browser_pointer_poll(
        &self,
        params: Value,
        conn_id: u64,
        check_live: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        let BrowserPointerPollParams {
            host_id,
            parent_id,
            generation,
            grant,
            mode,
            completed,
            stop,
        } = serde_json::from_value(params)
            .map_err(|_| RpcError::invalid_params("invalid browser pointer poll parameters"))?;
        if host_id != self.host_id
            || grant.is_empty()
            || grant.len() > 128
            || !grant
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(RpcError::invalid_params(
                "invalid browser pointer host or grant",
            ));
        }
        let generation = generation.get();
        let mut st = self.lock();
        check_live()?;
        check_parent(&st, &parent_id, generation)?;
        let now = Instant::now();
        if let Some(lease) = st.ops.browser_pointer.get_mut(&parent_id)
            && lease.generation == generation
        {
            if now < lease.expires_at {
                if lease.conn_id != conn_id || lease.grant != grant || lease.mode != mode {
                    return Err(conflict(
                        "another browser grant is active for this parent",
                    ));
                }
                if stop {
                    lease.revoke(now);
                    return Ok(json!(BrowserPointerPollResult::default()));
                }
                lease.expires_at = now + LEASE_TTL;
                lease.queue.retain(|(expiry, _)| now < *expiry);
                lease.prune_requests(now)?;
                if let Some(done) = completed
                    && lease.pending.as_ref().is_some_and(|p| p.id == done.id && p.request.is_none())
                {
                    let pending = lease.pending.take().unwrap();
                    let _ = pending.reply.send(done.result.checked(pending.screenshot));
                }
                let action = lease.queue.pop_front().map(|(_, action)| action);
                let request = lease.pending.as_mut().and_then(|p| {
                    p.request.take().map(|request| BrowserAgentWork { id: p.id, request })
                });
                return Ok(json!(BrowserPointerPollResult { action, request }));
            }
            lease.revoke(now);
            if lease.grant == grant {
                return Err(no_grant());
            }
        }
        if stop || completed.is_some() {
            return Err(no_grant());
        }
        st.ops.browser_pointer.insert(
            parent_id,
            PointerLease {
                generation,
                conn_id,
                grant,
                expires_at: now + LEASE_TTL,
                queue: VecDeque::new(),
                mode,
                last_request: 0,
                pending: None,
            },
        );
        Ok(json!({"action": null}))
    }

    pub(crate) fn browser_pointer_send(&self, params: Value) -> Result<Value, RpcError> {
        if !params["session_token"].is_string() {
            return Err(RpcError::token_invalid("session token required"));
        }
        let BrowserPointerSendParams {
            session_token,
            action,
        } = serde_json::from_value(params)
            .map_err(|_| RpcError::invalid_params("invalid browser pointer action"))?;
        if !action.is_normalized() {
            return Err(RpcError::invalid_params(
                "browser pointer coordinates must be in [0, 1)",
            ));
        }
        let mut st = self.lock();
        let caller = st.tokens.verify(&session_token)?;
        check_parent(&st, &caller.session_id, caller.run_generation)?;
        let lease = st
            .ops
            .browser_pointer
            .get_mut(&caller.session_id)
            .filter(|lease| lease.generation == caller.run_generation)
            .ok_or_else(no_grant)?;
        let now = Instant::now();
        if now >= lease.expires_at {
            lease.revoke(now);
            return Err(no_grant());
        }
        if lease.mode == Some(BrowserAgentMode::Observe) {
            return Err(RpcError::permission_denied("browser pointer is unavailable on a read-only Browser connection"));
        }
        lease.queue.retain(|(expiry, _)| now < *expiry);
        if lease.queue.len() >= MAX_QUEUED {
            return Err(conflict("browser pointer queue is full"));
        }
        lease.queue.push_back((now + ACTION_TTL, action));
        Ok(json!({"queued": true}))
    }

    pub(crate) async fn browser_agent_request(
        &self,
        params: Value,
        check_live: impl Fn() -> bool,
    ) -> Result<Value, RpcError> {
        if !params["session_token"].is_string() {
            return Err(RpcError::token_invalid("session token required"));
        }
        let BrowserAgentSendParams { session_token, request } = serde_json::from_value(params)
            .map_err(|_| RpcError::invalid_params("invalid browser request"))?;
        if !request.valid() {
            return Err(RpcError::invalid_params("invalid browser request arguments"));
        }
        let now = Instant::now();
        let deadline = now + REQUEST_TTL;
        let (grant, conn_id, reply) = {
            let mut st = self.lock();
            if !check_live() { return Err(no_grant()); }
            let caller = st.tokens.verify(&session_token)?;
            check_parent(&st, &caller.session_id, caller.run_generation)?;
            let lease = st.ops.browser_pointer.get_mut(&caller.session_id)
                .filter(|lease| lease.generation == caller.run_generation && now < lease.expires_at)
                .ok_or_else(no_grant)?;
            if !request.allowed(lease.mode) {
                return Err(RpcError::permission_denied("this Browser connection supports legacy pointer commands only"));
            }
            lease.prune_requests(now)?;
            if lease.pending.is_some() {
                return Err(conflict("a browser request is already pending"));
            }
            if lease.last_request == BROWSER_AGENT_MAX_SEQUENCE { return Err(no_grant()); }
            lease.last_request += 1;
            let (send, reply) = tokio::sync::oneshot::channel();
            lease.pending = Some(PendingRequest {
                id: lease.last_request,
                screenshot: matches!(request, BrowserAgentRequest::Screenshot {}),
                request: Some(request),
                expires_at: deadline,
                reply: send,
            });
            (lease.grant.clone(), lease.conn_id, reply)
        };
        let result = tokio::time::timeout_at(deadline.into(), reply).await
            .map_err(|_| RpcError::new(ddg_agents_proto::rpc::ErrorKind::Unavailable, "browser request timed out", None))?
            .map_err(|_| no_grant())?;
        let result = match &result {
            BrowserAgentResult::Screenshot(image) => {
                use ddg_attachment_validate::{Format, validate_bytes};
                let valid = ddg_agents_proto::id::decode_base64_bounded(
                    &image.jpeg, ddg_agents_proto::host::BROWSER_AGENT_MAX_RESULT,
                ).ok().and_then(|bytes| validate_bytes(Format::Jpeg, &bytes).ok())
                    .is_some_and(|meta| meta.width == image.width && meta.height == image.height);
                if valid { result } else { BrowserAgentResult::failure() }
            }
            _ => result,
        };
        let st = self.lock();
        if !check_live() || Instant::now() >= deadline { return Err(no_grant()); }
        let caller = st.tokens.verify(&session_token)?;
        check_parent(&st, &caller.session_id, caller.run_generation)?;
        if !st.ops.browser_pointer.get(&caller.session_id).is_some_and(|lease| {
            lease.generation == caller.run_generation && lease.conn_id == conn_id
                && lease.grant == grant && Instant::now() < lease.expires_at
        }) {
            return Err(no_grant());
        }
        Ok(json!(result))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::host_service::tests::{CHILD, Fixture, PARENT, fixture_catalog};
    use ddg_agents_proto::rpc::ErrorKind;

    #[tokio::test]
    async fn browser_pointer_lease_scope_expiry_and_queue_limits() {
        let mut catalog = fixture_catalog();
        for room in &mut catalog.rooms {
            room.tabs[0].agent_profile = Some("pi".into());
        }
        let f = Fixture::new(catalog).await;
        let host = &f.host;
        let (parent, child) = {
            let mut st = host.lock();
            (
                st.tokens.issue(PARENT, 1).unwrap(),
                st.tokens.issue(CHILD, 1).unwrap(),
            )
        };
        let click = json!({"click": true, "x": 0.375, "y": 0.75});
        let move_ = json!({"click": false, "x": 0.0, "y": 0.25});
        let send = |token: &str, action| {
            host.browser_pointer_send(json!({"session_token": token, "action": action}))
        };
        let poll = |conn, grant: &str, generation| {
            host.browser_pointer_poll(
            json!({"hostId": "test", "parentId": PARENT, "generation": generation, "grant": grant}),
            conn, || Ok(()),
        )
        };
        assert!(send(&parent, click.clone()).is_err());
        assert!(poll(1, "", 1).is_err());
        assert!(poll(1, "first", 2).is_err());
        assert_eq!(poll(1, "first", 1).unwrap(), json!({"action": null}));
        assert!(send(&child, click.clone()).is_err());
        assert!(send("invalid", click.clone()).is_err());
        assert_eq!(
            send(&parent, json!({"click": true, "x": 1.0, "y": 0.75}))
                .unwrap_err()
                .data
                .kind,
            ErrorKind::InvalidParams,
        );
        assert!(poll(1, "competing", 1).is_err());
        assert!(poll(2, "first", 1).is_err());
        assert!(poll(2, "competing", 1).is_err());
        send(&parent, move_.clone()).unwrap();
        for _ in 1..MAX_QUEUED {
            send(&parent, click.clone()).unwrap();
        }
        assert!(send(&parent, click.clone()).is_err());
        assert_eq!(poll(1, "first", 1).unwrap(), json!({"action": move_}));
        assert_eq!(poll(1, "first", 1).unwrap(), json!({"action": click}));

        // Renew only the lease, not old queued input.
        for (expiry, _) in &mut host
            .lock()
            .ops
            .browser_pointer
            .get_mut(PARENT)
            .unwrap()
            .queue
        {
            *expiry = Instant::now();
        }
        assert_eq!(poll(1, "first", 1).unwrap(), json!({"action": null}));
        send(&parent, click.clone()).unwrap();
        host.lock()
            .ops
            .browser_pointer
            .get_mut(PARENT)
            .unwrap()
            .expires_at = Instant::now();
        assert!(send(&parent, click.clone()).is_err());
        assert!(poll(1, "first", 1).is_err());
        assert_eq!(poll(2, "new", 1).unwrap(), json!({"action": null}));
        send(&parent, click.clone()).unwrap();
        host.revoke_browser_pointer_connection(2);
        assert!(send(&parent, click.clone()).is_err());
        assert!(poll(3, "new", 1).is_err());
        assert_eq!(poll(3, "fresh", 1).unwrap(), json!({"action": null}));
        send(&parent, click.clone()).unwrap();
        {
            let mut st = host.lock();
            st.catalog.rooms[0].tabs[0].run_generation = 2;
            st.prune_browser_pointer();
        }
        assert!(poll(3, "fresh", 1).is_err());
        assert!(send(&parent, click).is_err());
        assert_eq!(poll(3, "next-run", 2).unwrap(), json!({"action": null}));
    }

    #[tokio::test]
    async fn browser_pointer_runtime_never_grants_and_foreground_change_expires_existing_lease() {
        use ddg_agents_proto::terminal::ForegroundHint;

        let f = Fixture::new(fixture_catalog()).await;
        let host = &f.host;
        let set_foreground = |comm: &str| {
            let mut st = host.lock();
            st.set_browser_foreground(PARENT, Some(ForegroundHint {
                pid: 42,
                comm: comm.into(),
                script_hint: None,
            }));
        };
        let poll = |grant| host.browser_pointer_poll(
            json!({"hostId": "test", "parentId": PARENT, "generation": 1, "grant": grant}),
            1, || Ok(()),
        );
        set_foreground("pi");
        assert!(poll("unprofiled").is_err());
        host.lock().catalog.rooms[0].tabs[0].agent_profile = Some("pi".into());
        assert!(poll("first").is_ok());
        set_foreground("/bin/zsh");
        assert!(poll("first").is_err());
        assert!(poll("during-shell").is_err());
        set_foreground("pi");
        assert!(poll("first").is_err());
        assert!(poll("new").is_ok());
    }
}
