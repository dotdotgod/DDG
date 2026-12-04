use super::*;
use crate::git_worktrees as git;

pub(crate) fn operator_method(method: &str) -> bool {
    matches!(
        method,
        "host.room_attach_repo"
            | "host.room_detach_repo"
            | "host.worktree_list"
            | "host.worktree_create"
            | "host.worktree_remove"
    )
}

pub(crate) fn bridge_method(method: &str) -> Option<&'static str> {
    Some(match method {
        "host.session_room_attach_repo" => "host.room_attach_repo",
        "host.session_room_detach_repo" => "host.room_detach_repo",
        "host.session_worktree_list" => "host.worktree_list",
        "host.session_worktree_create" => "host.worktree_create",
        "host.session_worktree_remove" => "host.worktree_remove",
        _ => return None,
    })
}

fn visible_room(catalog: &Catalog, id: &str) -> Result<usize, RpcError> {
    let position = catalog
        .rooms
        .iter()
        .position(|r| r.id == id)
        .ok_or_else(room_not_found)?;
    let room = &catalog.rooms[position];
    ensure_visible(room)?;
    if room.kind != RoomKind::Standard {
        return Err(RpcError::permission_denied(
            "worktrees require a standard room",
        ));
    }
    Ok(position)
}

fn attached_repo(room: &RoomRecord, id: &str) -> Result<AttachedRepoRecord, RpcError> {
    room.repos
        .iter()
        .find(|r| r.id == id)
        .cloned()
        .ok_or_else(|| RpcError::not_found("repository is not attached to this room"))
}

fn reclassify<'a>(
    rooms: impl IntoIterator<Item = &'a mut RoomRecord>,
    predicate: impl Fn(&WorktreeScope) -> bool,
) -> Vec<TabId> {
    let mut changed = Vec::new();
    for room in rooms {
        for tab in &mut room.tabs {
            if tab.worktree_scope.as_ref().is_some_and(&predicate) {
                tab.worktree_scope = None;
                changed.push(tab.id.clone());
            }
        }
    }
    changed
}

fn registered<'a>(items: &'a [WorktreeInfo], path: &str) -> Result<&'a WorktreeInfo, RpcError> {
    items.iter().find(|item| item.path == path).ok_or_else(|| {
        RpcError::invalid_params("path is not a registered worktree of this repository")
    })
}

fn first_tab(room: &RoomRecord) -> Option<&TabRecord> {
    room.tabs.first()
}

fn first_tab_path(tab: &TabRecord) -> Option<&str> {
    if tab.plugin_origin.is_some() {
        tab.space_cwd.as_deref()
    } else {
        tab.last_cwd.as_deref().or(tab.space_cwd.as_deref())
    }
}

pub(super) fn first_tabs(catalog: &Catalog) -> HashMap<RoomId, Option<TabId>> {
    catalog.rooms.iter().filter(|room| resume::visible_standard(room))
        .map(|room| (room.id.clone(), first_tab(room).map(|tab| tab.id.clone())))
        .collect()
}

fn enqueue_auto_repo(st: &mut HostState, room_id: RoomId) -> bool {
    if !st.auto_repo_dirty_set.insert(room_id.clone()) {
        return false;
    }
    st.auto_repo_dirty.push_back(room_id);
    true
}

struct AutoRepoJob<'a>(&'a HostService);

impl Drop for AutoRepoJob<'_> {
    fn drop(&mut self) {
        self.0.lock().auto_repo_in_flight -= 1;
        self.0.auto_repo_idle.notify_waiters();
    }
}

impl HostService {
    pub(super) fn observe_first_tab_changes(&self, st: &mut HostState) {
        let mut current = first_tabs(&st.catalog);
        st.auto_repo_first_tabs.retain(|id, _| current.contains_key(id));
        st.auto_repo_dirty.retain(|id| current.contains_key(id));
        st.auto_repo_dirty_set.retain(|id| current.contains_key(id));
        for i in 0..st.catalog.rooms.len() {
            let id = &st.catalog.rooms[i].id;
            let Some(tab) = current.remove(id) else { continue };
            let id = id.clone();
            if st.ops.in_flight_room_deletes.contains(&id) {
                continue;
            }
            let prev = st.auto_repo_first_tabs.insert(id.clone(), tab.clone());
            if prev.unwrap_or(None) != tab && enqueue_auto_repo(st, id) {
                self.auto_repo_notify.notify_one();
            }
        }
        self.auto_repo_idle.notify_waiters();
    }

    pub(super) fn watch_auto_repos(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let wake = self.auto_repo_notify.clone();
        let mut stop = Box::pin(self.stop.clone().notified_owned());
        stop.as_mut().enable();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = &mut stop => {},
                _ = async {
                    loop {
                        wake.notified().await;
                        while let Some(host) = weak.upgrade() {
                            let room_id = {
                                let mut st = host.lock();
                                let Some(i) = st.auto_repo_dirty.iter().position(|id| {
                                    !st.ops.in_flight_room_deletes.contains(id)
                                }) else { break };
                                let id = st.auto_repo_dirty.remove(i).unwrap();
                                st.auto_repo_dirty_set.remove(&id);
                                st.auto_repo_in_flight += 1;
                                id
                            };
                            let _job = AutoRepoJob(&host);
                            host.reconcile_auto_repo_room(&room_id).await;
                        }
                        if weak.strong_count() == 0 {
                            break;
                        }
                    }
                } => {},
            }
            if let Some(host) = weak.upgrade() {
                let mut st = host.lock();
                st.auto_repo_dirty.clear();
                st.auto_repo_dirty_set.clear();
                host.auto_repo_idle.notify_waiters();
            }
        })
    }

    pub(super) async fn reconcile_auto_repo_room(&self, room_id: &str) {
        let snapshot = |room: &RoomRecord| {
            first_tab(room).map(|tab| (tab.id.clone(), first_tab_path(tab).map(str::to_owned)))
        };
        let expected = {
            let mut st = self.lock();
            let Ok(r) = visible_room(&st.catalog, room_id) else { return };
            if st.ops.in_flight_room_deletes.contains(room_id) {
                enqueue_auto_repo(&mut st, room_id.to_owned());
                return;
            }
            snapshot(&st.catalog.rooms[r])
        };
        let target = match &expected {
            None => None,
            Some((_, None)) => {
                self.audit("auto_repo_probe_failed", &format!("{room_id} missing_cwd"));
                return;
            }
            Some((_, Some(path))) => match git::probe_auto_attach(path).await {
                git::AutoProbeOutcome::Repo(repo) => Some(repo),
                git::AutoProbeOutcome::NotGitRepo => None,
                git::AutoProbeOutcome::TransientError(code, message) => {
                    self.audit("auto_repo_probe_failed", &format!("{room_id} {code:?}: {message}"));
                    return;
                }
            },
        };

        // Do not write a catalog after daemon handoff has drained host operations.
        let _reload = self.reload_gate.read().await;
        let _gate = self.worktrees.lock().await;
        let mut st = self.lock();
        let Ok(r) = visible_room(&st.catalog, room_id) else { return };
        if st.ops.in_flight_room_deletes.contains(room_id) {
            enqueue_auto_repo(&mut st, room_id.to_owned());
            return;
        }
        let room = &st.catalog.rooms[r];
        if st.auto_repo_dirty_set.contains(room_id) || snapshot(room) != expected {
            return;
        }
        let repos: Vec<_> = target.into_iter().map(|target| {
            room.repos.iter().find(|repo| repo.common_dir == target.common_dir)
                .cloned().unwrap_or(target)
        }).collect();
        if room.repos == repos {
            return;
        }
        let removed: HashSet<_> = room.repos.iter()
            .filter(|old| !repos.iter().any(|repo| repo.id == old.id))
            .map(|repo| repo.id.clone()).collect();
        let mut catalog = st.catalog.clone();
        let room = &mut catalog.rooms[r];
        room.repos = repos;
        reclassify([room], |scope| removed.contains(&scope.repo_id));
        match self.commit(&mut st, catalog) {
            Ok(()) => self.audit("auto_repo_sync", room_id),
            Err(_) => self.audit("auto_repo_save_failed", room_id),
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn wait_auto_repo_idle(&self) {
        loop {
            let mut ready = std::pin::pin!(self.auto_repo_idle.notified());
            ready.as_mut().enable();
            {
                let st = self.lock();
                if st.auto_repo_dirty.is_empty() && st.auto_repo_in_flight == 0 {
                    return;
                }
            }
            ready.await;
        }
    }

    /// Hold the worktree gate through creation so detach, remove and list reconciliation
    /// cannot invalidate this scope while its PTY is being spawned.
    pub(super) async fn validate_scope(
        &self,
        target: &CreateTarget,
        scope: &mut WorktreeScope,
    ) -> Result<(), RpcError> {
        let repo = self.worktree_repo(target.id(), &scope.repo_id)?;
        let path = git::worktree_path(&scope.worktree_path)?;
        let items = git::inventory(&repo.common_dir).await?;
        let item = registered(&items, &path)?;
        if item.prunable.is_some() || !git::live_worktree(&item.path) {
            return Err(RpcError::invalid_params(
                "worktree must be a live directory on this host",
            ));
        }
        scope.worktree_path.clone_from(&item.path);
        Ok(())
    }

    fn worktree_repo(&self, room_id: &str, repo_id: &str) -> Result<AttachedRepoRecord, RpcError> {
        let st = self.lock();
        let position = visible_room(&st.catalog, room_id)?;
        attached_repo(&st.catalog.rooms[position], repo_id)
    }

    pub(crate) async fn worktree_rpc(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match method {
            "host.room_attach_repo" => self
                .room_attach_repo(parse(params)?)
                .await
                .map(|r| json!(r)),
            "host.room_detach_repo" => self
                .room_detach_repo(parse(params)?)
                .await
                .map(|r| json!(r)),
            "host.worktree_list" => self.worktree_list(parse(params)?).await.map(|r| json!(r)),
            "host.worktree_create" => self.worktree_create(parse(params)?).await.map(|r| json!(r)),
            "host.worktree_remove" => self.worktree_remove(parse(params)?).await.map(|r| json!(r)),
            _ => Err(RpcError::not_found("unknown worktree method")),
        }
    }

    async fn room_attach_repo(
        &self,
        p: RoomAttachRepoParams,
    ) -> Result<RoomAttachRepoResult, RpcError> {
        let _gate = self.worktrees.lock().await;
        {
            let st = self.lock();
            st.ops.check_room_delete(&p.room_id)?;
            visible_room(&st.catalog, &p.room_id)?;
        }
        let repo = git::attach(&p.path, p.label.as_deref()).await?;
        let mut st = self.lock();
        st.ops.check_room_delete(&p.room_id)?;
        let mut catalog = st.catalog.clone();
        let position = visible_room(&catalog, &p.room_id)?;
        let room = &mut catalog.rooms[position];
        if let Some(existing) = room.repos.iter().find(|r| r.common_dir == repo.common_dir) {
            return Ok(RoomAttachRepoResult {
                repo: existing.clone(),
                room: room.clone(),
            });
        }
        if room.repos.len() >= MAX_REPOS_PER_ROOM {
            return Err(RpcError::invalid_params("room repository limit reached"));
        }
        room.repos.push(repo.clone());
        let room = room.clone();
        self.commit(&mut st, catalog)?;
        self.audit("room_attach_repo", &room.id);
        Ok(RoomAttachRepoResult { repo, room })
    }

    async fn room_detach_repo(
        &self,
        p: RoomDetachRepoParams,
    ) -> Result<RoomDetachRepoResult, RpcError> {
        let _gate = self.worktrees.lock().await;
        let mut st = self.lock();
        st.ops.check_room_delete(&p.room_id)?;
        let mut catalog = st.catalog.clone();
        let position = visible_room(&catalog, &p.room_id)?;
        let room = &mut catalog.rooms[position];
        attached_repo(room, &p.repo_id)?;
        room.repos.retain(|repo| repo.id != p.repo_id);
        let reclassified_tabs = reclassify([&mut *room], |scope| scope.repo_id == p.repo_id);
        let room = room.clone();
        self.commit(&mut st, catalog)?;
        self.audit("room_detach_repo", &room.id);
        Ok(RoomDetachRepoResult {
            room,
            reclassified_tabs,
        })
    }

    async fn worktree_list(&self, p: WorktreeListParams) -> Result<WorktreeListResult, RpcError> {
        let _gate = self.worktrees.lock().await;
        let attached = {
            let st = self.lock();
            let room = &st.catalog.rooms[visible_room(&st.catalog, &p.room_id)?];
            match p.repo_id {
                Some(id) => vec![attached_repo(room, &id)?],
                None => room.repos.clone(),
            }
        };
        let mut repos = Vec::with_capacity(attached.len());
        for repo in &attached {
            repos.push(git::status(repo).await);
        }
        let mut st = self.lock();
        let mut catalog = st.catalog.clone();
        let changed = reclassify(&mut catalog.rooms, |scope| {
            repos.iter().any(|repo| repo.repo_id == scope.repo_id && matches!(&repo.status,
                RepoWorktreesStatus::Ok { items } if !items.iter().any(|item| item.path == scope.worktree_path)))
        });
        if !changed.is_empty() {
            self.commit(&mut st, catalog)?;
        }
        Ok(WorktreeListResult { repos })
    }

    async fn worktree_create(
        &self,
        p: WorktreeCreateParams,
    ) -> Result<WorktreeCreateResult, RpcError> {
        let _gate = self.worktrees.lock().await;
        let repo = self.worktree_repo(&p.room_id, &p.repo_id)?;
        let path = git::mutation_path(&repo.common_dir, &p.path)?;
        git::add(&repo.common_dir, &path, &p.branch_mode).await?;
        self.audit("worktree_create", &p.room_id);
        let repo_worktrees = git::status(&repo).await;
        let worktree = match &repo_worktrees.status {
            RepoWorktreesStatus::Ok { items } => {
                items.iter().find(|item| item.path == path).cloned()
            }
            RepoWorktreesStatus::Error { .. } => None,
        }
        .ok_or_else(|| {
            RpcError::with_code(
                ErrorKind::Unavailable,
                "git_command_failed",
                "Git created the worktree but inventory could not confirm it; list before retrying",
                None,
            )
        })?;
        Ok(WorktreeCreateResult {
            worktree,
            repo_worktrees,
        })
    }

    async fn worktree_remove(
        &self,
        p: WorktreeRemoveParams,
    ) -> Result<WorktreeRemoveResult, RpcError> {
        let _gate = self.worktrees.lock().await;
        let repo = self.worktree_repo(&p.room_id, &p.repo_id)?;
        let path = git::worktree_path(&p.worktree_path)?;
        let items = git::inventory(&repo.common_dir).await?;
        registered(&items, &path)?;
        git::remove(&repo.common_dir, &path, p.force_level).await?;
        self.audit("worktree_remove", &p.room_id);
        let (reclassified_tabs, catalog_save_error) = {
            let mut st = self.lock();
            let mut catalog = st.catalog.clone();
            let changed = reclassify(&mut catalog.rooms, |scope| {
                scope.repo_id == repo.id && scope.worktree_path == path
            });
            match self.commit(&mut st, catalog) {
                Ok(()) => (changed, None),
                Err(_) => (
                    Vec::new(),
                    Some("could not save catalog; run worktree list to reconcile".into()),
                ),
            }
        };
        Ok(WorktreeRemoveResult {
            removed_path: path,
            git_removed: true,
            catalog_saved: catalog_save_error.is_none(),
            catalog_save_error,
            reclassified_tabs,
            repo_worktrees: git::status(&repo).await,
        })
    }
}
