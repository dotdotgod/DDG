use super::*;
use crate::resume_store::{
    Binding, ResumeStore, canonical_dir, field_valid, provider_valid, valid_consent,
};

fn state_error(_: io::Error) -> RpcError {
    internal("could not persist private resume state")
}

fn unavailable(code: &'static str, message: &'static str) -> RpcError {
    RpcError::with_code(ErrorKind::Unavailable, code, message, None)
}

fn validate_hook_providers(providers: &[String]) -> Result<(), RpcError> {
    if providers.len() > 5 || providers.iter().enumerate().any(|(i, p)| {
        !provider_valid(p) || providers[..i].contains(p)
    }) {
        return Err(RpcError::invalid_params("invalid hook providers"));
    }
    Ok(())
}

pub(super) fn visible_standard(room: &RoomRecord) -> bool {
    room.kind == RoomKind::Standard && room.visibility == RoomVisibility::Visible
}

pub(super) fn stopped(tab: &TabRecord) -> bool {
    tab.plugin_origin.is_none()
        && tab.pty_id.is_none()
        && matches!(tab.runtime, TabRuntimeState::StoppedAfterReboot)
}

fn binding_for<'a>(
    st: &'a HostState,
    tab: &TabRecord,
    generation: u64,
    rev: u64,
) -> Result<&'a Binding, RpcError> {
    if tab.run_generation != generation {
        return Err(conflict("run generation changed"));
    }
    st.resume
        .bindings
        .get(&tab.id)
        .filter(|b| b.generation == generation && b.rev == rev)
        .ok_or_else(|| conflict("resume binding changed or absent"))
}

fn active_caller(st: &HostState, token: &str) -> Result<AuthenticatedCaller, RpcError> {
    let caller = st.tokens.verify(token)?;
    let (_, tab) = find_tab(&st.catalog, &caller.session_id)
        .map_err(|_| RpcError::token_invalid("session token is not active"))?;
    if tab.run_generation != caller.run_generation
        || tab.pty_id.is_none()
        || !matches!(tab.runtime, TabRuntimeState::Running { .. })
        || !st.term.is_alive()
    {
        return Err(RpcError::token_invalid("session token is not active"));
    }
    if tab.plugin_origin.is_some() {
        return Err(RpcError::permission_denied(
            "plugin tabs cannot bind an agent",
        ));
    }
    if busy(&st.ops, &tab.id) {
        return Err(conflict("session lifecycle operation in flight"));
    }
    Ok(caller)
}

impl HostService {
    fn save_resume(&self, st: &mut HostState, next: ResumeStore) -> Result<(), RpcError> {
        next.save(&self.paths.resume_file()).map_err(state_error)?;
        st.resume = next;
        Ok(())
    }

    fn publish_resume(&self, st: &mut HostState) -> Result<(), RpcError> {
        st.resume.project(&mut st.catalog, &self.resume_adapters);
        self.publish_observed(st)
    }

    pub(super) fn prune_resume(
        &self,
        st: &mut HostState,
        catalog: &mut Catalog,
    ) -> Result<(), RpcError> {
        // A terminal exit/removal can't be rolled back if disk fails. Retry the private
        // write at the next reconcile, but never project a binding for an exited run.
        let mut next = st.resume.clone();
        let saved = if next.prune(catalog) {
            self.save_resume(st, next.clone())
        } else {
            Ok(())
        };
        next.project(catalog, &self.resume_adapters);
        saved
    }

    pub(super) fn invalidate_binding(&self, id: &str) -> Result<(), RpcError> {
        let mut st = self.lock();
        if st.resume.bindings.contains_key(id) {
            let mut next = st.resume.clone();
            next.bindings.remove(id);
            self.save_resume(&mut st, next)?;
            self.publish_resume(&mut st)?;
        }
        Ok(())
    }

    pub(crate) fn bind_agent(
        &self,
        p: SessionBindAgentParams,
    ) -> Result<SessionBindAgentResult, RpcError> {
        let mut st = self.lock();
        let caller = active_caller(&st, &p.session_token)?;
        if !provider_valid(&p.provider)
            || !field_valid(&p.conversation_id)
            || !field_valid(&p.invocation_nonce)
            || !p.store_scope.as_deref().is_none_or(field_valid)
            || !canonical_dir(&p.canonical_cwd)
        {
            return Err(RpcError::invalid_params("invalid agent binding"));
        }
        if st
            .ops
            .resuming
            .values()
            .any(|(provider, id)| *provider == p.provider && *id == p.conversation_id)
        {
            return Err(conflict("conversation resume in flight"));
        }
        let mut next = st.resume.clone();
        next.put(
            caller.session_id.clone(),
            Binding {
                provider: p.provider,
                conversation_id: p.conversation_id,
                canonical_cwd: p.canonical_cwd,
                store_scope: p.store_scope,
                launch_mode: p.launch_mode,
                invocation_nonce: p.invocation_nonce,
                generation: caller.run_generation,
                rev: 0,
            },
        )
        .map_err(state_error)?;
        self.save_resume(&mut st, next)?;
        self.publish_resume(&mut st)?;
        let (_, tab) = find_tab(&st.catalog, &caller.session_id)?;
        Ok(SessionBindAgentResult {
            resume: tab.resume.clone().expect("bound active run"),
        })
    }

    pub(crate) fn unbind_agent(
        &self,
        p: SessionUnbindAgentParams,
    ) -> Result<SessionUnbindAgentResult, RpcError> {
        let mut st = self.lock();
        let caller = active_caller(&st, &p.session_token)?;
        if !p.invocation_nonce.as_deref().is_none_or(field_valid) {
            return Err(RpcError::invalid_params("invalid invocation nonce"));
        }
        let matched = st.resume.bindings.get(&caller.session_id).is_some_and(|b| {
            b.generation == caller.run_generation
                && p.invocation_nonce
                    .as_ref()
                    .is_none_or(|nonce| *nonce == b.invocation_nonce)
        });
        if matched {
            let mut next = st.resume.clone();
            next.bindings.remove(&caller.session_id);
            self.save_resume(&mut st, next)?;
            self.publish_resume(&mut st)?;
        }
        Ok(SessionUnbindAgentResult { unbound: matched })
    }

    #[cfg(all(test, unix))]
    pub(super) async fn tab_resume(
        &self, p: TabResumeParams, operator: impl Fn() -> bool + Sync,
    ) -> Result<TabResumeResult, RpcError> {
        self.resume_one(p, false, &operator, None).await
    }

    pub(crate) async fn resume_one(
        &self,
        p: TabResumeParams,
        remote: bool,
        operator: &(impl Fn() -> bool + Sync),
        batch: Option<(&Arc<TermConn>, RecoveryStartIntent)>,
    ) -> Result<TabResumeResult, RpcError> {
        let automatic = p.trigger != ResumeTrigger::Manual;
        let intent = batch.map(|(_, intent)| intent);
        if automatic {
            check_automatic(&self.lock(), &p, remote, intent)?;
        }
        // Capture Core before waiting: a queued request cannot migrate to a
        // replacement connection if its original Core disconnects.
        let term = match batch.map(|(term, _)| term.clone()).map_or_else(|| self.term(), Ok) {
            Ok(term) => term,
            Err(error) => {
                if automatic { self.break_recovery(&p); }
                return Err(error);
            }
        };
        let _slot = if automatic {
            Some(self.recovery_slots.acquire().await.expect("host recovery slots"))
        } else { None };
        let result = self.resume_checked(&p, remote, intent, operator, &term).await;
        if automatic && let Err(e) = &result
            && matches!(e.data.kind, ErrorKind::Unavailable | ErrorKind::Internal | ErrorKind::PermissionDenied)
        {
            self.break_recovery(&p);
        }
        result
    }

    async fn resume_checked(
        &self, p: &TabResumeParams, remote: bool, intent: Option<RecoveryStartIntent>,
        operator: &(impl Fn() -> bool + Sync), term: &Arc<TermConn>,
    ) -> Result<TabResumeResult, RpcError> {
        let automatic = p.trigger != ResumeTrigger::Manual;
        if automatic {
            let st = self.lock();
            check_automatic(&st, p, remote, intent)?;
            ensure_current_term(&st, term)?;
            if !operator() { return Err(operator_denied()); }
            recovery_target(&st, p)?;
        }
        let live: PtyListResult = term.call("pty.list", json!({})).await
            .map_err(|_| terminal_unavailable())?;
        let (reserve, _spawning, room_id, mut tab, binding, reply) = {
            let mut st = self.lock();
            ensure_current_term(&st, term)?;
            if term.hello.server_id != self.host_id || !operator() {
                return Err(operator_denied());
            }
            if automatic {
                check_automatic(&st, p, remote, intent)?;
                recovery_target(&st, p)?;
            }
            let (room, tab) = find_tab(&st.catalog, &p.tab_id)?;
            if !visible_standard(room) || !stopped(tab) || busy(&st.ops, &tab.id)
                || live.ptys.iter().any(|live| live.session_id == tab.id)
            {
                return Err(conflict("tab is not a stopped visible session"));
            }
            let binding = binding_for(&st, tab, p.expected_run_generation, p.expected_binding_rev)?;
            let same = |provider: &str, id: &str| {
                binding.provider == provider && binding.conversation_id == id
            };
            if st.ops.resuming.values().any(|(provider, id)| same(provider, id))
                || st.resume.bindings.iter().any(|(id, other)| {
                    id != &tab.id && same(&other.provider, &other.conversation_id)
                        && (find_tab(&st.catalog, id).is_ok_and(|(_, t)| {
                            t.run_generation == other.generation && t.pty_id.is_some()
                        }) || live.ptys.iter().any(|p| p.session_id == *id
                            && p.run_generation == other.generation))
                })
            {
                return Err(conflict("conversation already has a live session"));
            }
            let (room_id, old_tab, binding) = (room.id.clone(), tab.clone(), binding.clone());
            let mut tab = old_tab.clone();
            tab.run_generation = tab.run_generation.checked_add(1)
                .ok_or_else(|| internal("run generation exhausted"))?;
            // Persist the one-shot before dispatch. Cancellation and submission
            // share this lock through the synchronous Core enqueue below.
            if automatic {
                let mut next = st.recovery.clone();
                next.begin(&old_tab, &binding);
                next.save(&self.paths.resume_policy_file()).map_err(state_error)?;
                st.recovery = next;
            }
            let launch = (|| {
                let argv = self.strict_resume_argv(&binding, &old_tab)?;
                ensure_current_term(&st, term)?;
                if !operator() { return Err(operator_denied()); }
                let env = self.spawn_session_env(&mut st, &tab, &room_id)?;
                term.begin_call::<PtySpawnResult>("pty.spawn", json!(PtySpawnParams {
                    session_id: tab.id.clone(), run_generation: tab.run_generation,
                    cols: p.cols, rows: p.rows,
                    default_size: p.default_size && term.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1),
                    cwd: Some(binding.canonical_cwd.clone()), argv: Some(argv), env: Some(env),
                    auth_policy: SpawnAuthPolicy::default(),
                })).map_err(|_| resume_spawn_failed())
            })();
            let reply = match launch {
                Ok(reply) => reply,
                Err(e) => {
                    st.tokens.revoke(&tab.id, tab.run_generation);
                    if automatic { self.finish_attempt(&mut st, false)?; }
                    return Err(e);
                }
            };
            st.ops.in_flight_restarts.insert(tab.id.clone());
            st.ops.resuming.insert(tab.id.clone(), (binding.provider.clone(), binding.conversation_id.clone()));
            let (tx, _) = watch::channel(());
            st.ops.spawning.insert((tab.id.clone(), tab.run_generation), tx);
            (
                Guard(self, Reservation::Restart(tab.id.clone())),
                Guard(self, Reservation::Spawn(tab.id.clone(), tab.run_generation)),
                room_id, tab, binding, reply,
            )
        };
        let old_generation = p.expected_run_generation;
        match reply.await {
            Ok(spawned) => {
                tab.pty_id = Some(spawned.pty_id);
                tab.runtime = TabRuntimeState::Running { pty_id: spawned.pty_id, pid: spawned.pid };
            }
            Err(_) => {
                if automatic { let _ = self.finish_attempt(&mut self.lock(), false); }
                self.compensate_spawn(term, &tab).await;
                return Err(resume_spawn_failed());
            }
        }
        let result = (|| {
            let mut st = self.lock();
            ensure_current_term(&st, term)?;
            let mut catalog = st.catalog.clone();
            let (r, t) = tab_position(&catalog, &tab.id)?;
            let current = &catalog.rooms[r].tabs[t];
            binding_for(&st, current, old_generation, binding.rev)?;
            tab.name.clone_from(&current.name);
            tab.title.clone_from(&current.title);
            let mut next = st.resume.clone();
            next.put(
                tab.id.clone(),
                Binding {
                    generation: tab.run_generation,
                    ..binding
                },
            )
            .map_err(state_error)?;
            self.save_resume(&mut st, next)?;
            st.tokens.revoke(&tab.id, old_generation);
            tab.resume = st.resume.summary(&tab, &self.resume_adapters);
            catalog.rooms[r].tabs[t] = tab.clone();
            // Private state committed first. On public-write failure the old tab has
            // no matching-generation binding; never present its earlier projection.
            if let Err(e) = self.commit(&mut st, catalog) {
                let _ = self.publish_resume(&mut st);
                return Err(e);
            }
            st.activities.insert(tab.id.clone(), blank_activity(&tab));
            Self::activity_changed(&mut st, &room_id, &tab.id);
            Ok(TabResumeResult { tab: tab.clone() })
        })();
        let persisted = if automatic {
            self.finish_attempt(&mut self.lock(), result.is_ok())
        } else { Ok(()) };
        if result.is_err() {
            self.compensate_spawn(term, &tab).await;
        } else {
            self.audit("session_resume", &tab.id);
        }
        // Let early exit events observe the committed generation, not an in-flight restart.
        drop(reserve);
        persisted.and(result)
    }

    pub(crate) fn set_resume_excluded(
        &self,
        p: TabSetResumeExcludedParams,
    ) -> Result<TabSetResumeExcludedResult, RpcError> {
        let mut st = self.lock();
        let (room, tab) = find_tab(&st.catalog, &p.tab_id)?;
        if !visible_standard(room) || tab.plugin_origin.is_some() || busy(&st.ops, &tab.id) {
            return Err(conflict("tab cannot change resume exclusion"));
        }
        binding_for(&st, tab, p.expected_run_generation, p.expected_binding_rev)?;
        let mut next = st.resume.clone();
        if p.auto_resume_excluded {
            next.excluded.insert(p.tab_id.clone());
        } else {
            next.excluded.remove(&p.tab_id);
        }
        self.save_resume(&mut st, next)?;
        self.publish_resume(&mut st)?;
        let (_, tab) = find_tab(&st.catalog, &p.tab_id)?;
        Ok(TabSetResumeExcludedResult {
            resume: tab.resume.clone().expect("revision checked"),
        })
    }

    pub(crate) fn resume_hooks_status(&self) -> ResumeHooksStatusResult {
        crate::resume_hooks::Hooks::current(&self.paths).status(&self.resume_policy().hook_consent)
    }

    pub(crate) fn resume_hooks_install(
        &self, p: ResumeHooksInstallParams,
    ) -> Result<ResumeHooksInstallResult, RpcError> {
        validate_hook_providers(&p.providers)?;
        let hooks = crate::resume_hooks::Hooks::current(&self.paths);
        let providers = hooks.select(&p.providers, false);
        let before = self.resume_policy().hook_consent;
        let mut after = before.clone();
        if p.grant_consent {
            for &(id, _) in &providers {
                if !after.approved_providers.iter().any(|p| p == id) {
                    after.approved_providers.push(id.into());
                }
            }
            if let Some(auto) = p.auto_link_future_detected {
                after.auto_link_future_detected = auto;
            }
        } else if p.auto_link_future_detected == Some(false) {
            after.auto_link_future_detected = false;
        }
        self.persist_hook_consent(&before, &after)?;
        Ok(hooks.install(&providers, &before, &after, p.grant_consent))
    }

    pub(crate) fn resume_hooks_uninstall(
        &self, p: ResumeHooksUninstallParams,
    ) -> Result<ResumeHooksUninstallResult, RpcError> {
        validate_hook_providers(&p.providers)?;
        let hooks = crate::resume_hooks::Hooks::current(&self.paths);
        let providers = hooks.select(&p.providers, true);
        let before = self.resume_policy().hook_consent;
        let mut after = before.clone();
        if p.revoke_consent {
            after.approved_providers.retain(|id| {
                if p.providers.is_empty() { !providers.iter().any(|(p, _)| p == id) }
                else { !p.providers.contains(id) }
            });
        }
        self.persist_hook_consent(&before, &after)?;
        Ok(hooks.uninstall(&providers, &after, p.providers.is_empty()))
    }

    fn persist_hook_consent(&self, before: &ResumeHookConsent, after: &ResumeHookConsent) -> Result<(), RpcError> {
        if before != after {
            let mut st = self.lock();
            let mut next = st.recovery.clone();
            next.settings.hook_consent = after.clone();
            next.save(&self.paths.resume_policy_file()).map_err(state_error)?;
            st.recovery = next;
        }
        Ok(())
    }

    pub(crate) fn resume_policy(&self) -> ResumePolicyGetResult {
        self.lock().recovery.settings.clone()
    }

    pub(crate) fn set_resume_policy(
        &self,
        p: ResumePolicySetParams,
    ) -> Result<ResumePolicySetResult, RpcError> {
        let mut st = self.lock();
        let mut next = st.recovery.clone();
        if let Some(policy) = p.policy {
            next.settings.policy = policy;
        }
        if let Some(consent) = p.hook_consent {
            if !valid_consent(&consent) {
                return Err(RpcError::invalid_params("invalid hook consent"));
            }
            next.settings.hook_consent = consent;
        }
        if let Some(approved) = p.remote_auto_resume_approved {
            next.settings.remote_auto_resume_approved = approved;
        }
        next.save(&self.paths.resume_policy_file())
            .map_err(state_error)?;
        st.recovery = next;
        Ok(st.recovery.settings.clone())
    }

    pub(crate) fn recovery_snapshot(&self) -> RecoverySnapshotResult {
        let st = self.lock();
        RecoverySnapshotResult {
            host_id: self.host_id.clone(),
            recovery_epoch: st.recovery.epoch().map(str::to_owned),
            cancelled: st.recovery.cancelled || st.recovery.broken,
            policy: st.recovery.settings.policy,
            candidates: st
                .catalog
                .rooms
                .iter()
                .filter(|r| visible_standard(r))
                .flat_map(|r| {
                    r.tabs
                        .iter()
                        .filter(|t| stopped(t))
                        .map(|t| RecoveryCandidate {
                            tab_id: t.id.clone(),
                            room_id: r.id.clone(),
                            run_generation: t.run_generation,
                            resume: st.resume.summary(t, &self.resume_adapters),
                        })
                })
                .collect(),
        }
    }

    pub(crate) fn recovery_start(
        self: &Arc<Self>, p: RecoveryStartParams, remote: bool,
        operator: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> Result<RecoveryStartResult, RpcError> {
        if p.targets.is_empty() {
            return Err(RpcError::invalid_params("recovery needs selected targets"));
        }
        let batch = Arc::new(self.recovery_batch.clone().try_acquire_owned()
            .map_err(|_| conflict("recovery batch already active"))?);
        let intent = p.intent;
        let (term, queue) = {
            let st = self.lock();
            check_epoch(&st, &p.recovery_epoch)?;
            if !operator() { return Err(operator_denied()); }
            let mut tabs = HashSet::new();
            let mut conversations = HashSet::new();
            let mut queue = std::collections::VecDeque::new();
            for target in p.targets {
                let params = TabResumeParams {
                    tab_id: target.tab_id,
                    expected_run_generation: target.expected_run_generation,
                    expected_binding_rev: target.expected_binding_rev,
                    cols: p.cols, rows: p.rows, default_size: p.default_size,
                    trigger: ResumeTrigger::NativeBatch,
                    recovery_epoch: Some(p.recovery_epoch.clone()),
                };
                check_automatic(&st, &params, remote, Some(intent))?;
                // The displayed selection is advisory. Filter no-longer eligible
                // targets and de-duplicate before returning the accepted subset.
                if let Ok((tab, binding)) = recovery_target(&st, &params)
                    && self.strict_resume_argv(binding, tab).is_ok()
                    && tabs.insert(tab.id.clone())
                    && conversations.insert((&binding.provider, &binding.conversation_id))
                { queue.push_back(params); }
            }
            ensure_current_term(&st, &st.term)?;
            (st.term.clone(), queue)
        };
        let queued_tab_ids = queue.iter().map(|p| p.tab_id.clone()).collect();
        let queue = Arc::new(Mutex::new(queue));
        for _ in 0..2 {
            let (host, queue, term, operator) = (self.clone(), queue.clone(), term.clone(), operator.clone());
            let batch = batch.clone();
            tokio::spawn(async move {
                let _batch = batch;
                loop {
                    let Some(p) = queue.lock().unwrap().pop_front() else { break };
                    let Ok(_op) = host.reload_gate.try_read() else { host.break_recovery(&p); break };
                    let stop = p.clone();
                    if let Err(e) = host.resume_one(p, remote, &operator, Some((&term, intent))).await {
                        if e.data.code.as_deref() == Some("recovery_skipped") { continue; }
                        if check_automatic(&host.lock(), &stop, remote, Some(intent)).is_ok() {
                            host.break_recovery(&stop);
                        }
                        break;
                    }
                }
            });
        }
        Ok(RecoveryStartResult { queued_tab_ids })
    }

    fn strict_resume_argv(&self, binding: &Binding, tab: &TabRecord) -> Result<Vec<String>, RpcError> {
        let adapter = self.resume_adapters.adapter(binding).ok_or_else(|| unavailable(
            "manual_picker_only", "provider requires manual session selection",
        ))?;
        if !canonical_dir(&binding.canonical_cwd) {
            return Err(unavailable("resume_cwd_unavailable", "saved working directory is unavailable"));
        }
        adapter.strict_open_argv(binding, tab).filter(|argv| {
            argv.first().is_some_and(|bin| !bin.is_empty()) && argv.iter().all(|arg| !arg.contains('\0'))
        }).ok_or_else(|| unavailable("resume_unverified", "saved conversation could not be verified for resume"))
    }

    fn finish_attempt(&self, st: &mut HostState, success: bool) -> Result<(), RpcError> {
        st.recovery.finish(success);
        st.recovery.save(&self.paths.resume_policy_file()).map_err(|e| {
            st.recovery.broken = true;
            state_error(e)
        })
    }

    fn break_recovery(&self, p: &TabResumeParams) {
        let mut st = self.lock();
        if st.recovery.epoch() == p.recovery_epoch.as_deref() && !st.recovery.broken {
            st.recovery.broken = true;
            let _ = st.recovery.save(&self.paths.resume_policy_file());
        }
    }

    pub(crate) fn recovery_cancel(
        &self,
        p: RecoveryCancelParams,
    ) -> Result<RecoveryCancelResult, RpcError> {
        let mut st = self.lock();
        check_epoch(&st, &p.recovery_epoch)?;
        if !st.recovery.cancelled {
            let mut next = st.recovery.clone();
            next.cancelled = true;
            next.save(&self.paths.resume_policy_file())
                .map_err(state_error)?;
            st.recovery = next;
        }
        Ok(RecoveryCancelResult { cancelled: true })
    }
}

fn operator_denied() -> RpcError {
    RpcError::permission_denied("resume requires an operator connection")
}

fn resume_spawn_failed() -> RpcError {
    unavailable("resume_spawn_failed", "could not start resumed session")
}

fn check_automatic(
    st: &HostState, p: &TabResumeParams, remote: bool, intent: Option<RecoveryStartIntent>,
) -> Result<(), RpcError> {
    check_epoch(st, p.recovery_epoch.as_deref().unwrap_or_default())?;
    if st.recovery.cancelled || st.recovery.broken {
        return Err(conflict("recovery epoch is halted"));
    }
    if !st.recovery.allows(p.trigger, remote, intent) {
        return Err(conflict("automatic recovery is not allowed by host policy"));
    }
    Ok(())
}

fn recovery_target<'a>(st: &'a HostState, p: &TabResumeParams) -> Result<(&'a TabRecord, &'a Binding), RpcError> {
    let (room, tab) = find_tab(&st.catalog, &p.tab_id)?;
    if st.resume.excluded.contains(&tab.id) || st.recovery.attempted_target(p) {
        return Err(RpcError::with_code(ErrorKind::Conflict, "recovery_skipped",
            "tab is excluded or the conversation was already attempted this epoch", None));
    }
    if !visible_standard(room) || !stopped(tab) || busy(&st.ops, &tab.id)
        || !st.recovery.stopped_at_boot(tab)
    {
        return Err(conflict("tab is not eligible for automatic recovery"));
    }
    let binding = binding_for(st, tab, p.expected_run_generation, p.expected_binding_rev)?;
    if st.recovery.attempted_conversation(binding) {
        return Err(RpcError::with_code(ErrorKind::Conflict, "recovery_skipped",
            "conversation was already attempted this epoch", None));
    }
    Ok((tab, binding))
}

fn check_epoch(st: &HostState, proposed: &str) -> Result<(), RpcError> {
    if st.recovery.epoch() == Some(proposed) {
        Ok(())
    } else {
        Err(conflict("no matching verified recovery epoch"))
    }
}
