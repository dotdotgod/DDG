use crate::host_bridge::RecoveryReply as Reply;
use crate::{
    MachineView, RoomView, TabId, TabRuntimeState, TabView, host_bridge::RecoveryConnection,
};
use ddg_agents_proto::host::{
    RecoveryCandidate, RecoverySnapshotResult, RecoveryTarget, ResumeAvailability,
    ResumeHookProviderStatus, ResumeHookState, ResumeHooksStatusResult, ResumePolicy,
    ResumePolicyGetResult, ResumePolicySetParams,
};
use ddg_agents_proto::id::sanitize_display_text;
use ddg_agents_transport::presets::BUILTIN_AGENT_PRESETS;
use std::{collections::HashSet, time::Instant};

pub(super) struct HostRecovery {
    pub(super) conn: RecoveryConnection,
    pub(super) snapshot: Option<RecoverySnapshotResult>,
    pub(super) policy: Option<ResumePolicyGetResult>,
    pub(super) hooks: Option<ResumeHooksStatusResult>,
    pub(super) snapshot_req: Option<u64>,
    pub(super) snapshot_dirty: bool,
    pub(super) policy_req: Option<u64>,
    pub(super) hooks_req: Option<u64>,
    pub(super) mutation: Option<(u64, Mutation)>,
    pub(super) cancel_req: Option<u64>,
    pub(super) error: Option<String>,
    pub(super) batch: Batch,
    pub(super) lazy: HashSet<(TabId, u64, u64)>,
    pub(super) detected: Vec<String>,
    pub(super) jit_attempted: HashSet<(TabId, u64, String)>,
    pub(super) dismissed: HashSet<(TabId, u64, String)>,
}

#[derive(Clone, Copy)]
pub(super) enum Mutation {
    Start,
    Resume,
    Exclude,
    Policy,
    Hooks,
}

#[derive(Default)]
pub(super) struct Batch {
    pub(super) skipped: HashSet<TabId>,
    pub(super) displayed: bool,
    pub(super) presented_any: bool,
    pub(super) paused: bool,
    pub(super) submitted: bool,
    pub(super) cancelled: bool,
}

impl Batch {
    pub(super) fn displayed_for_review(&self) -> bool {
        self.displayed && !self.cancelled && !self.submitted
    }
}

pub(super) struct Presentation {
    pub(super) host: String,
    pub(super) conn: RecoveryConnection,
    pub(super) epoch: String,
    pub(super) targets: Vec<RecoveryTarget>,
    pub(super) deadline: Option<Instant>,
}

impl HostRecovery {
    pub(super) fn new(conn: RecoveryConnection) -> Self {
        Self {
            conn,
            snapshot: None,
            policy: None,
            hooks: None,
            snapshot_req: None,
            snapshot_dirty: false,
            policy_req: None,
            hooks_req: None,
            mutation: None,
            cancel_req: None,
            error: None,
            batch: Batch::default(),
            lazy: HashSet::new(),
            detected: vec![],
            jit_attempted: HashSet::new(),
            dismissed: HashSet::new(),
        }
    }

    pub(super) fn epoch(&self) -> Option<&str> {
        self.snapshot.as_ref()?.recovery_epoch.as_deref()
    }

    pub(super) fn active_epoch(&self, policy: ResumePolicy) -> Option<&str> {
        let snapshot = self.snapshot.as_ref()?;
        if snapshot.cancelled
            || self.batch.cancelled
            || snapshot.policy != policy
            || self.policy.as_ref()?.policy != policy
        {
            return None;
        }
        self.epoch()
    }

    pub(super) fn hook(&self, provider: &str) -> Option<&ResumeHookProviderStatus> {
        self.hooks
            .as_ref()?
            .providers
            .iter()
            .find(|p| p.provider == provider)
    }
}

pub(super) fn target(candidate: &RecoveryCandidate) -> Option<RecoveryTarget> {
    let summary = candidate.resume.as_ref()?;
    (summary.availability == ResumeAvailability::Ready && !summary.auto_resume_excluded).then(
        || RecoveryTarget {
            tab_id: candidate.tab_id.clone(),
            expected_run_generation: candidate.run_generation,
            expected_binding_rev: summary.binding_rev,
        },
    )
}

pub(super) fn automatic_allowed(remote: bool, approved: bool) -> bool {
    !remote || approved
}

pub(super) fn provider_label(id: &str) -> &str {
    BUILTIN_AGENT_PRESETS
        .iter()
        .find(|preset| preset.id == id)
        .map_or(id, |preset| preset.label)
}

pub(super) fn hook_state(status: ResumeHookState) -> &'static str {
    match status {
        ResumeHookState::Installed => "Installed",
        ResumeHookState::NotInstalled => "Not installed",
        ResumeHookState::Conflict => "Conflict or unsupported version",
        ResumeHookState::BinaryNotFound => "Binary not found",
        ResumeHookState::ManualPickerOnly => "Manual picker only",
    }
}

pub(super) fn can_link(status: &ResumeHookProviderStatus) -> bool {
    status.state == ResumeHookState::NotInstalled
}

pub(super) fn policy_patch() -> ResumePolicySetParams {
    ResumePolicySetParams {
        policy: None,
        hook_consent: None,
        remote_auto_resume_approved: None,
    }
}

pub(super) fn recovery_tab<'a>(
    machine: Option<&'a MachineView>,
    id: &str,
) -> Option<(&'a RoomView, &'a TabView)> {
    machine?.rooms.iter().filter(|r| r.standard).find_map(|r| {
        let tab = r
            .tabs
            .iter()
            .find(|t| t.id == id && !t.plugin_owned && !t.closing)?;
        Some((r, tab))
    })
}

pub(super) fn candidate_tab<'a>(
    machine: Option<&'a MachineView>,
    c: &RecoveryCandidate,
) -> Option<(&'a RoomView, &'a TabView)> {
    let (room, tab) = recovery_tab(machine, &c.tab_id)?;
    (room.id == c.room_id
        && tab.run_generation == c.run_generation
        && tab.runtime == TabRuntimeState::StoppedAfterReboot
        && c.resume.as_ref().map(|r| r.binding_rev) == tab.resume.as_ref().map(|r| r.binding_rev))
    .then_some((room, tab))
}

pub(super) fn recovery_targets(
    machine: Option<&MachineView>,
    s: &HostRecovery,
) -> Vec<RecoveryTarget> {
    s.snapshot
        .iter()
        .flat_map(|s| &s.candidates)
        .filter_map(|c| {
            let (_, tab) = candidate_tab(machine, c)?;
            if s.batch.skipped.contains(&c.tab_id)
                || tab.resume.as_ref().is_some_and(|r| r.auto_resume_excluded)
            {
                return None;
            }
            if tab
                .resume
                .as_ref()
                .is_none_or(|r| r.availability != ResumeAvailability::Ready)
            {
                return None;
            }
            target(c)
        })
        .collect()
}

pub(super) fn shell_candidate(
    machine: Option<&MachineView>,
    id: &str,
) -> Option<(TabId, u64, String)> {
    let (_, tab) = recovery_tab(machine, id)?;
    if !tab.is_running() || tab.resume.is_some() || tab.argv0.is_some() {
        return None;
    }
    let fg = tab.activity.as_ref()?.foreground.as_ref()?;
    let preset = BUILTIN_AGENT_PRESETS.iter().find(|p| {
        p.detect_bin == fg.comm
            || fg
                .script_hint
                .as_deref()
                .and_then(|x| std::path::Path::new(x).file_name())
                .is_some_and(|name| name == p.detect_bin)
    })?;
    Some((tab.id.clone(), tab.run_generation, preset.id.into()))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReplyEffect {
    Notice(String),
    FetchPolicy,
    FetchHooks,
    FillMissingReads,
    RefreshSnapshot,
}

impl super::RecoveryState {
    pub(super) fn accept_reply(
        &mut self,
        host: &str,
        conn: &RecoveryConnection,
        id: u64,
        reply: Result<Reply, String>,
    ) -> Vec<ReplyEffect> {
        let Some(s) = self.hosts.get_mut(host).filter(|s| s.conn == *conn) else {
            return vec![];
        };
        if s.snapshot_req == Some(id) {
            s.snapshot_req = None;
            if std::mem::take(&mut s.snapshot_dirty) {
                return vec![ReplyEffect::RefreshSnapshot];
            }
            if let Ok(Reply::Snapshot(next)) = reply
                && next.host_id == conn.host_id()
            {
                if s.epoch() != next.recovery_epoch.as_deref() {
                    s.batch = Batch::default();
                    s.lazy.clear();
                }
                s.batch.cancelled |= next.cancelled;
                s.snapshot = Some(next);
            } else {
                s.snapshot = None;
            }
            return vec![];
        }
        if s.policy_req == Some(id) {
            s.policy_req = None;
            s.policy = match reply {
                Ok(Reply::Policy(p)) => Some(p),
                _ => None,
            };
            return vec![];
        }
        if s.hooks_req == Some(id) {
            s.hooks_req = None;
            s.hooks = match reply {
                Ok(Reply::Hooks(h)) => Some(h),
                _ => None,
            };
            return vec![];
        }
        if s.cancel_req == Some(id) {
            s.cancel_req = None;
            let mut effects = Vec::new();
            if !matches!(reply, Ok(Reply::Cancel(r)) if r.cancelled) {
                self.close = None;
                let message =
                    "The host did not confirm cancellation. Retry Cancel Recovery before closing.";
                s.error = Some(message.into());
                effects.push(ReplyEffect::Notice(message.into()));
                s.batch.cancelled = s.snapshot.as_ref().is_some_and(|snap| snap.cancelled);
            } else if let Some(snapshot) = &mut s.snapshot {
                snapshot.cancelled = true;
            }
            effects.push(ReplyEffect::RefreshSnapshot);
            return effects;
        }
        let Some((_, kind)) = s.mutation.take_if(|(request, _)| *request == id) else {
            return vec![];
        };
        let mut effects = Vec::new();
        match reply {
            Ok(Reply::Start(result)) => {
                effects.push(ReplyEffect::Notice(format!(
                "Queued {} saved conversations. Unstarted conversations can still be cancelled.",
                result.queued_tab_ids.len()
            )));
            }
            Ok(Reply::Resume(result)) => {
                let _ = result.tab;
            }
            Ok(Reply::Exclude(result)) => {
                let _ = result.resume;
            }
            Ok(Reply::SetPolicy(policy)) => s.policy = Some(policy),
            Ok(Reply::Install(hooks) | Reply::Uninstall(hooks)) => {
                s.hooks = Some(hooks);
                effects.push(ReplyEffect::FetchPolicy);
            }
            Err(err) => {
                let message = format!(
                    "Recovery on this host: {}",
                    sanitize_display_text(&err, 180)
                );
                s.error = Some(message.clone());
                effects.push(ReplyEffect::Notice(message));
            }
            _ => unreachable!("matched recovery command and reply"),
        }
        if matches!(kind, Mutation::Policy) {
            effects.push(ReplyEffect::FetchHooks);
        }
        effects.extend([ReplyEffect::FillMissingReads, ReplyEffect::RefreshSnapshot]);
        effects
    }
}
