use super::attachments::{Store, UploadOwner, denied};
use super::*;
use ddg_agents_proto::terminal::FEATURE_LEASE_FENCE_V1;

const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

fn same_core(a: &TermConn, b: &TermConn) -> bool {
    a.hello.server_id == b.hello.server_id && a.hello.boot_generation == b.hello.boot_generation
}

fn current_link(st: &HostState, link: &TermConn) -> bool {
    st.term.is_alive()
        && link.is_alive()
        && same_core(&st.term, link)
        && link.supports_feature(FEATURE_LEASE_FENCE_V1)
}

fn current_target(st: &HostState, owner: &UploadOwner) -> bool {
    current_link(st, &owner.term)
        && find_tab(&st.catalog, &owner.session).is_ok_and(|(_, tab)| {
            tab.run_generation == owner.generation
                && tab.pty_id == Some(owner.pty)
                && matches!(tab.runtime, TabRuntimeState::Running { .. })
        })
}

impl HostService {
    pub(crate) fn attachment_link(&self, link: &TermConn) -> bool {
        current_link(&self.lock(), link) && self.attachments.lock().is_some()
    }

    pub(crate) fn with_attachment_target<T>(
        &self,
        owner: &UploadOwner,
        op: impl FnOnce(&mut Store) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let st = self.lock();
        if !current_target(&st, owner) {
            return Err(denied());
        }
        op(self.attachments.lock().as_mut().ok_or_else(denied)?)
    }

    pub(crate) fn attachment_commit(
        &self,
        owner: &UploadOwner,
    ) -> Result<AttachmentCommit<'_>, RpcError> {
        let mut st = self.lock();
        if !current_target(&st, owner) {
            return Err(denied());
        }
        st.ops.in_flight_attachment_commits += 1;
        // Also invalidates a GC snapshot spanning an entire commit.
        let mut store = self.attachments.lock();
        if let Some(store) = store.as_mut() {
            store.revision = store.revision.wrapping_add(1);
        }
        Ok(AttachmentCommit(self))
    }

    pub(super) fn reap_attachments(&self, st: &HostState, term: &TermConn, tab: &TabRecord) {
        // Identical Core, not just server ID: numeric PTY IDs can be reused.
        if tab.pty_id.is_some()
            && same_core(&st.term, term)
            && st.term.is_alive()
            && term.is_alive()
            && let Some(store) = self.attachments.lock().as_mut()
        {
            store.reap(&tab.id, tab.run_generation);
        }
    }

    // Called only after the daemon holds the state lockfile, including restore.
    pub(crate) fn start_attachments(self: &Arc<Self>) {
        self.attachments.initialize(&self.paths.state_dir);
        if self.attachments.lock().is_none() {
            return;
        }
        let weak = Arc::downgrade(self);
        let lease_changed = self.attachments.lease_changed.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            let mut next_gc = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    _ = tick.tick() => {},
                    _ = lease_changed.notified() => {},
                }
                let Some(host) = weak.upgrade() else {
                    return;
                };
                let Ok(gate) = host.reload_gate.try_read() else {
                    continue;
                };
                let term = host.lock().term.clone();
                let active = {
                    let mut store = host.attachments.lock();
                    let Some(store) = store.as_mut() else {
                        return;
                    };
                    store.expire();
                    store.active()
                };
                if !active.is_empty() {
                    // Missing notifications and direct operator handoffs are handled
                    // without trusting a stale ControlChanged event to revoke an ABA-new upload.
                    let live = list(&term).await;
                    let st = host.lock();
                    let same_link = Arc::ptr_eq(&st.term, &term);
                    if let Some(store) = host.attachments.lock().as_mut() {
                        for (id, owner) in active {
                            if !current_target(&st, &owner)
                                || (same_link
                                    && live.as_ref().is_ok_and(|live| {
                                        !live.ptys.iter().any(|pty| owner.matches_pty(pty))
                                    }))
                            {
                                store.invalidate_listed(&id);
                            }
                        }
                    }
                }
                drop(gate);
                if tokio::time::Instant::now() >= next_gc {
                    host.attachment_gc().await;
                    next_gc = tokio::time::Instant::now() + Duration::from_secs(60);
                }
            }
        });
    }

    pub(super) async fn attachment_gc(&self) {
        // Exclude daemon handoff through both snapshots and deletion.
        let Ok(_gate) = self.reload_gate.try_read() else {
            return;
        };
        let (queried, seq, revision) = {
            let st = self.lock();
            let store = self.attachments.lock();
            let Some(store) = store.as_ref() else {
                return;
            };
            if !quiescent(&st) {
                return;
            }
            (st.term.clone(), st.seq, store.revision)
        };
        let Ok(live) = list(&queried).await else {
            return;
        };
        let st = self.lock();
        let mut store = self.attachments.lock();
        let Some(store) = store.as_mut() else {
            return;
        };
        if !Arc::ptr_eq(&st.term, &queried)
            || !same_core(&st.term, &queried)
            || st.term.hello.server_id != self.host_id
            || st.term.hello.conn_id != queried.hello.conn_id
            || !st.term.is_alive()
            || st.seq != seq
            || store.revision != revision
            || !quiescent(&st)
        {
            return;
        }
        let _ = store.gc(|session, generation| {
            live.ptys
                .iter()
                .any(|p| p.session_id == session && p.run_generation == generation)
                || find_tab(&st.catalog, session).is_ok_and(|(_, tab)| {
                    tab.run_generation == generation
                        && matches!(tab.runtime, TabRuntimeState::Running { .. })
                })
        });
    }
}

fn quiescent(st: &HostState) -> bool {
    st.ops.spawning.is_empty()
        && st.ops.in_flight_restarts.is_empty()
        && st.ops.in_flight_closes.is_empty()
        && st.ops.in_flight_attachment_commits == 0
}

pub(crate) async fn list(term: &TermConn) -> Result<PtyListResult, RpcError> {
    tokio::time::timeout(QUERY_TIMEOUT, term.call("pty.list", json!({})))
        .await
        .map_err(|_| denied())?
}

pub(crate) struct AttachmentCommit<'a>(&'a HostService);
impl Drop for AttachmentCommit<'_> {
    fn drop(&mut self) {
        self.0.lock().ops.in_flight_attachment_commits -= 1;
    }
}
