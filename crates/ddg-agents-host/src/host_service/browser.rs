//! Built-in browser child registry, peer channel, and parent-bound RPC handlers.

use super::{
    Catalog, HostService, HostState, RpcError, TabRecord, busy, conflict, find_tab, internal,
    is_overlay, running_close_target,
};
use ddg_agents_proto::app::{
    BrowserChild, BrowserChildState, BrowserCommand, BrowserMode, BrowserParent, BrowserV1,
};
use std::collections::hash_map::Entry;
use tokio::sync::oneshot;
use uuid::Uuid;

mod channel;
mod pointer;
pub(super) use pointer::PointerLease;
#[cfg(unix)] // The built-in peer runtime supports macOS and Linux.
pub(crate) mod launch;

// Bound the number of live registrations across the host, including detached views.
const MAX_BROWSER_CHILDREN: usize = 64;

pub(super) struct Registration {
    parent: BrowserParent,
    child: BrowserChild,
    // Removing the registration also wakes an idle or backpressured handler.
    _revocation: oneshot::Sender<()>,
}

fn running_parent<'a>(catalog: &'a Catalog, id: &str) -> Option<&'a TabRecord> {
    let (_, tab) = find_tab(catalog, id).ok()?;
    (running_close_target(tab) && !is_overlay(tab)).then_some(tab)
}

fn parent_is_current(catalog: &Catalog, parent: &BrowserParent) -> bool {
    catalog.host_id == parent.host_id
        && running_parent(catalog, &parent.session_id)
            .is_some_and(|tab| tab.run_generation == parent.run_generation.get())
}

impl HostState {
    pub(super) fn prune_browser_children(&mut self) {
        self.ops.browser_children.retain(|_, entry| parent_is_current(&self.catalog, &entry.parent));
    }

    pub(super) fn revoke_browser_children(&mut self, session_id: &str, generation: u64) {
        self.ops.browser_children.retain(|_, entry| {
            entry.parent.session_id != session_id || entry.parent.run_generation.get() != generation
        });
        self.revoke_browser_pointer_run(session_id, generation);
    }
}

impl HostService {
    fn browser_child_open(
        &self,
        parent: &BrowserParent,
        mode: BrowserMode,
    ) -> Result<(BrowserCommand, oneshot::Receiver<()>), RpcError> {
        let mut st = self.lock();
        if !parent_is_current(&st.catalog, parent)
            || busy(&st.ops, &parent.session_id)
            || !st.term.is_alive()
        {
            return Err(conflict("browser parent run is unavailable"));
        }
        if st.ops.browser_children.len() >= MAX_BROWSER_CHILDREN {
            return Err(conflict("host browser child limit reached"));
        }
        let app_instance = Uuid::new_v4().to_string();
        let Entry::Vacant(entry) = st.ops.browser_children.entry(app_instance.clone()) else {
            return Err(internal("browser instance collision"));
        };
        let mut child = BrowserChild::new(
            app_instance.clone(),
            BrowserParent {
                host_id: parent.host_id.clone(),
                session_id: parent.session_id.clone(),
                run_generation: parent.run_generation,
            },
            mode,
        )
        .map_err(|e| internal(format!("invalid browser assignment: {e:?}")))?;
        let open = BrowserCommand::Open {
            version: BrowserV1,
            app_instance,
            host_id: parent.host_id.clone(),
            parent_id: parent.session_id.clone(),
            generation: parent.run_generation,
            mode,
        };
        child.apply(&open, Some(parent))
            .map_err(|e| internal(format!("browser open failed: {e:?}")))?;
        let (revocation, revoked) = oneshot::channel();
        entry.insert(Registration {
            parent: BrowserParent {
                host_id: parent.host_id.clone(),
                session_id: parent.session_id.clone(),
                run_generation: parent.run_generation,
            },
            child,
            _revocation: revocation,
        });
        Ok((open, revoked))
    }

    /// `scope` comes from the caller's trusted assignment, not the wire command.
    /// Closing an already removed instance is a no-op; we retain no tombstones.
    fn browser_child_apply(
        &self,
        scope: &BrowserParent,
        command: &BrowserCommand,
    ) -> Result<Option<BrowserChildState>, RpcError> {
        let (app_instance, closing) = match command {
            BrowserCommand::Attach { app_instance, .. } | BrowserCommand::Detach { app_instance, .. } => (app_instance, false),
            BrowserCommand::Close { app_instance, .. } => (app_instance, true),
            BrowserCommand::Open { .. } => return Err(conflict("browser open requires a host assignment")),
        };
        let mut st = self.lock();
        if scope.host_id != st.catalog.host_id {
            return Err(RpcError::permission_denied("browser child belongs to another host"));
        }
        let current = parent_is_current(&st.catalog, scope);
        let available = current && !busy(&st.ops, &scope.session_id) && st.term.is_alive();
        let Some(entry) = st.ops.browser_children.get_mut(app_instance) else {
            return if closing { Ok(None) } else { Err(conflict("browser child is not registered")) };
        };
        if &entry.parent != scope {
            return Err(RpcError::permission_denied("browser child belongs to another parent run"));
        }
        if !available && !closing {
            return Err(conflict("browser parent run is unavailable"));
        }
        let transition = entry.child.apply(command, current.then_some(scope))
            .map_err(|e| conflict(&format!("browser lifecycle transition rejected: {e:?}")))?;
        if transition == Some(BrowserChildState::Closed) {
            st.ops.browser_children.remove(app_instance);
        }
        Ok(transition)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::host_service::tests::{CHILD, Fixture, PARENT, fixture_catalog};
    use crate::host_service::{Duration, ErrorKind, PtyEvent, TabRestartParams, json};
    use tokio::io::AsyncBufReadExt;

    fn assignment(open: BrowserCommand) -> (BrowserParent, String) {
        let BrowserCommand::Open { host_id, parent_id, generation, app_instance, .. } = open else {
            panic!("expected a host-assigned Open");
        };
        (BrowserParent { host_id, session_id: parent_id, run_generation: generation }, app_instance)
    }

    fn open(host: &HostService, id: &str, mode: BrowserMode) -> Result<BrowserCommand, RpcError> {
        let parent = {
            let st = host.lock();
            let (_, tab) = find_tab(&st.catalog, id)?;
            BrowserParent {
                host_id: st.catalog.host_id.clone(),
                session_id: id.into(),
                run_generation: tab.run_generation.try_into().map_err(internal)?,
            }
        };
        host.browser_child_open(&parent, mode).map(|(open, _)| open)
    }

    fn register(host: &HostService, parent: &str) -> (BrowserParent, String) {
        assignment(open(host, parent, BrowserMode::User).unwrap())
    }

    fn attach(app_instance: &str) -> BrowserCommand {
        BrowserCommand::Attach { version: BrowserV1, app_instance: app_instance.into() }
    }

    fn detach(app_instance: &str) -> BrowserCommand {
        BrowserCommand::Detach { version: BrowserV1, app_instance: app_instance.into() }
    }

    fn close(app_instance: &str) -> BrowserCommand {
        BrowserCommand::Close { version: BrowserV1, app_instance: app_instance.into() }
    }

    fn exit(id: &str, pty_id: u32, run_generation: u64) -> PtyEvent {
        PtyEvent::Exited { pty_id, session_id: id.into(), run_generation, exit_code: Some(0), signal: None }
    }

    #[tokio::test]
    async fn browser_registration_is_scoped_and_does_not_spawn() {
        let mut catalog = fixture_catalog();
        catalog.host_id = "catalog-host".into();
        catalog.rooms[0].tabs[0].run_generation = 9;
        let mut f = Fixture::new(catalog.clone()).await;
        let host = &f.host;
        assert!(open(host, "", BrowserMode::User).is_err());
        let assigned = open(host, PARENT, BrowserMode::Agent).unwrap();
        assert!(matches!(assigned, BrowserCommand::Open { mode: BrowserMode::Agent, .. }));
        let (scope, id) = assignment(assigned);
        assert_eq!((&*scope.host_id, &*scope.session_id, scope.run_generation.get()), ("catalog-host", PARENT, 9));
        let (other, other_id) = register(host, CHILD);
        assert_ne!(id, other_id);
        for wrong in [
            other,
            BrowserParent { host_id: "foreign".into(), session_id: PARENT.into(), run_generation: scope.run_generation },
            BrowserParent { host_id: scope.host_id.clone(), session_id: PARENT.into(), run_generation: 8.try_into().unwrap() },
        ] {
            assert_eq!(host.browser_child_apply(&wrong, &close(&id)).unwrap_err().data.kind, ErrorKind::PermissionDenied);
        }
        assert!(host.browser_child_apply(&scope, &attach(&id)).is_err());
        assert_eq!(host.browser_child_apply(&scope, &detach(&id)).unwrap(), Some(BrowserChildState::Detached));
        assert_eq!(host.browser_child_apply(&scope, &attach(&id)).unwrap(), Some(BrowserChildState::Attached));
        assert_eq!(host.browser_child_apply(&scope, &close(&id)).unwrap(), Some(BrowserChildState::Closed));
        assert_eq!(host.browser_child_apply(&scope, &close(&id)).unwrap(), None);
        assert!(host.browser_child_apply(&scope, &attach(&id)).is_err());
        assert_eq!(host.lock().catalog, catalog);
        assert!(tokio::time::timeout(Duration::from_millis(25), f.peer.fill_buf()).await.is_err());
    }

    #[tokio::test]
    async fn browser_registration_bound_and_parent_stop_reclaim_slots() {
        let f = Fixture::new(fixture_catalog()).await;
        let host = &f.host;
        let (scope, id) = register(host, PARENT);
        host.browser_child_apply(&scope, &detach(&id)).unwrap();
        for _ in 1..MAX_BROWSER_CHILDREN {
            register(host, PARENT);
        }
        assert!(open(host, CHILD, BrowserMode::Agent).is_err());
        host.browser_child_apply(&scope, &close(&id)).unwrap();
        register(host, CHILD);
        assert_eq!(host.lock().ops.browser_children.len(), MAX_BROWSER_CHILDREN);
        host.reconcile(&mut host.lock(), &[]);
        assert!(host.lock().ops.browser_children.is_empty());
        assert!(open(host, PARENT, BrowserMode::User).is_err());
        assert!(open(host, CHILD, BrowserMode::User).is_err());
    }

    #[tokio::test]
    async fn browser_hidden_exit_revokes_its_registration() {
        let f = Fixture::new(fixture_catalog()).await;
        let host = f.host.clone();
        let (_, visible_id) = register(&host, PARENT);
        let (scope, id) = register(&host, CHILD);
        host.browser_child_apply(&scope, &detach(&id)).unwrap();
        f.event(exit(CHILD, 11, 1)).await;
        assert!(!host.lock().ops.browser_children.contains_key(&id));
        assert!(host.lock().ops.browser_children.contains_key(&visible_id));
        assert!(host.browser_child_apply(&scope, &attach(&id)).is_err());
        assert!(open(&host, CHILD, BrowserMode::User).is_err());
        assert!(host.lookup_tab_any(CHILD).is_err());
        f.event(exit(PARENT, 10, 1)).await;
        assert!(host.lock().ops.browser_children.is_empty());
    }

    #[tokio::test]
    async fn browser_restart_and_parent_close_revoke_only_the_matching_run() {
        let mut f = Fixture::new(fixture_catalog()).await;
        let host = f.host.clone();
        let (_, visible_id) = register(&host, PARENT);
        let (old_scope, old_id) = register(&host, CHILD);
        host.browser_child_apply(&old_scope, &detach(&old_id)).unwrap();
        let restarting = tokio::spawn({
            let host = host.clone();
            async move {
                host.tab_restart_with_visibility(TabRestartParams {
                    tab_id: CHILD.into(), cols: 80, rows: 24, default_size: false,
                }, false).await.unwrap()
            }
        });
        let kill = f.expect("pty.kill").await;
        assert!(open(&host, CHILD, BrowserMode::User).is_err());
        f.reply(kill, json!({"exit_code":0,"signal":null})).await;
        let spawn = f.expect("pty.spawn").await;
        assert!(!host.lock().ops.browser_children.contains_key(&old_id));
        assert!(host.browser_child_apply(&old_scope, &attach(&old_id)).is_err());
        f.reply(spawn, json!({"pty_id":13,"pid":113})).await;
        assert_eq!(restarting.await.unwrap().tab.run_generation, 2);
        let (scope, id) = register(&host, CHILD);
        assert_eq!(scope.run_generation.get(), 2);
        f.event(exit(CHILD, 11, 1)).await;
        assert!(host.lock().ops.browser_children.contains_key(&id));
        assert!(host.browser_child_apply(&old_scope, &close(&id)).is_err());
        let closing = tokio::spawn({
            let host = host.clone();
            async move { host.close(CHILD, false).await.unwrap() }
        });
        let kill = f.expect("pty.kill").await;
        f.reply(kill, json!({"exit_code":0,"signal":null})).await;
        closing.await.unwrap();
        assert!(!host.lock().ops.browser_children.contains_key(&id));
        assert!(host.lookup_tab_any(CHILD).is_err());
        assert!(host.lock().ops.browser_children.contains_key(&visible_id));
    }
}
