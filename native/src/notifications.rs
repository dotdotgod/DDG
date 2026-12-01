use crate::ui_scale::NotificationPrefs;
use ddg_agents_proto::{
    host::{Catalog, TabActivity},
    id::{parse_session_id, sanitize_display_text},
    terminal::{AgentState, AgentStatus},
};
use ddg_agents_transport::presets::BUILTIN_AGENT_PRESETS;
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NotificationTarget {
    pub host_id: String,
    pub host_identity: String,
    pub tab_id: String,
    pub run_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OsNotificationPayload {
    pub identifier: String,
    pub title: String,
    pub body: String,
    pub sound: bool,
    pub target: NotificationTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InAppToastPayload {
    pub state: AgentState,
    pub agent_label: String,
    pub location: String,
    pub preview: Option<String>,
    pub target: NotificationTarget,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotificationEffect {
    None,
    Os(OsNotificationPayload),
    InApp {
        toast: InAppToastPayload,
        play_sound: bool,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct NotificationTab<'a> {
    pub has_agent_profile: bool,
    pub profile_label: Option<&'a str>,
    pub alias: Option<&'a str>,
    pub host_label: &'a str,
    pub room_label: Option<&'a str>,
    pub background: bool,
}

pub(crate) struct NotificationCandidate<'a> {
    host_id: &'a str,
    host_identity: &'a str,
    tab: NotificationTab<'a>,
    activity: &'a TabActivity,
    status: &'a AgentStatus,
}

#[derive(Default)]
pub(crate) struct NotificationTracker {
    hosts: HashMap<String, TrackedHost>,
    evidence: VecDeque<(String, String, u64)>,
}

#[derive(Default)]
struct TrackedHost {
    identity: String,
    subscribed: bool,
    tabs: HashMap<String, TrackedTab>,
}

struct TrackedTab {
    run_generation: u64,
    last_state: AgentState,
    last_activity_seq: u64,
    highest_seen_seq: u64,
    observed_agent_signal: bool,
}

impl TrackedTab {
    fn new(run_generation: u64, observed_agent_signal: bool) -> Self {
        Self {
            run_generation,
            last_state: AgentState::Idle,
            last_activity_seq: 0,
            highest_seen_seq: 0,
            observed_agent_signal,
        }
    }
}

const MAX_RECONNECT_EVIDENCE: usize = 256;

fn remember_signal(
    evidence: &mut VecDeque<(String, String, u64)>,
    identity: &str,
    activity: &TabActivity,
) {
    if let Some(index) = evidence.iter().position(|(id, tab, run)| {
        id == identity && tab == &activity.tab_id && *run == activity.run_generation
    }) {
        evidence.remove(index);
    } else if evidence.len() == MAX_RECONNECT_EVIDENCE {
        evidence.pop_front();
    }
    evidence.push_back((
        identity.to_owned(),
        activity.tab_id.clone(),
        activity.run_generation,
    ));
}

fn has_signal(activity: &TabActivity) -> bool {
    activity
        .agent_status
        .as_ref()
        .is_some_and(|status| !status.records.is_empty())
}

fn effective_state(status: Option<&AgentStatus>) -> AgentState {
    status.map_or(AgentState::Idle, |s| s.state)
}

impl NotificationTracker {
    pub fn seed_subscription(
        &mut self,
        host: &str,
        identity: &str,
        catalog: &Catalog,
        activities: &[TabActivity],
    ) {
        self.sync_catalog(host, identity, catalog);
        let tracked_host = self.hosts.get_mut(host).unwrap();
        tracked_host.subscribed = true;
        let tabs = &mut tracked_host.tabs;
        for (id, tracked) in tabs.iter_mut() {
            let generation = tracked.run_generation;
            let retained = self
                .evidence
                .iter()
                .any(|(host, tab, run)| host == identity && tab == id && *run == generation);
            *tracked = TrackedTab::new(generation, retained);
        }
        for activity in activities {
            let Some(tracked) = tabs
                .get_mut(&activity.tab_id)
                .filter(|t| t.run_generation == activity.run_generation)
            else {
                continue;
            };
            tracked.last_state = effective_state(activity.agent_status.as_ref());
            tracked.last_activity_seq = activity.activity_seq;
            tracked.highest_seen_seq = activity.seen_seq.min(activity.activity_seq);
            if has_signal(activity) {
                tracked.observed_agent_signal = true;
                remember_signal(&mut self.evidence, identity, activity);
            }
        }
    }

    pub fn is_subscribed(&self, host: &str, identity: &str) -> bool {
        self.hosts
            .get(host)
            .is_some_and(|h| h.subscribed && h.identity == identity)
    }

    pub fn contains_target(&self, target: &NotificationTarget) -> bool {
        self.hosts
            .get(&target.host_id)
            .filter(|h| h.subscribed && h.identity == target.host_identity)
            .and_then(|h| h.tabs.get(&target.tab_id))
            .is_some_and(|tab| tab.run_generation == target.run_generation)
    }

    pub fn suspend_host(&mut self, host: &str) {
        if let Some(tracked) = self.hosts.get_mut(host) {
            tracked.subscribed = false;
            tracked.tabs.clear();
        }
    }

    pub fn forget_host(&mut self, host: &str) {
        if let Some(tracked) = self.hosts.remove(host) {
            self.evidence
                .retain(|(identity, _, _)| *identity != tracked.identity);
        }
    }

    // An update cannot admit events until the subscription snapshot is in place.
    pub fn reconcile_catalog(&mut self, host: &str, identity: &str, catalog: &Catalog) {
        if self.is_subscribed(host, identity) {
            self.sync_catalog(host, identity, catalog);
        }
    }

    fn sync_catalog(&mut self, host: &str, identity: &str, catalog: &Catalog) {
        let tracked = self.hosts.entry(host.to_owned()).or_default();
        if tracked.identity != identity {
            self.evidence.retain(|(id, _, _)| *id != tracked.identity);
            tracked.identity = identity.to_owned();
            tracked.tabs.clear();
        }
        let mut previous = std::mem::take(&mut tracked.tabs);
        tracked.tabs = catalog
            .rooms
            .iter()
            .flat_map(|room| &room.tabs)
            .filter(|tab| tab.run_generation != 0 && parse_session_id(&tab.id).is_ok())
            .map(|tab| {
                let state = previous
                    .remove(&tab.id)
                    .filter(|old| old.run_generation == tab.run_generation)
                    .unwrap_or_else(|| TrackedTab::new(tab.run_generation, false));
                (tab.id.clone(), state)
            })
            .collect();
        self.evidence.retain(|(id, tab, generation)| {
            id != identity
                || tracked
                    .tabs
                    .get(tab)
                    .is_some_and(|t| t.run_generation == *generation)
        });
    }

    pub fn on_seen_changed(&mut self, host: &str, tab: &str, generation: u64, seen: u64) {
        if let Some(tracked) = self
            .hosts
            .get_mut(host)
            .and_then(|h| h.tabs.get_mut(tab))
            .filter(|t| t.run_generation == generation)
        {
            tracked.highest_seen_seq = tracked.highest_seen_seq.max(seen);
        }
    }

    pub fn on_activity_changed<'a>(
        &mut self,
        host: &'a str,
        identity: &'a str,
        tab: NotificationTab<'a>,
        activity: &'a TabActivity,
    ) -> Option<NotificationCandidate<'a>> {
        let tracked = self
            .hosts
            .get_mut(host)
            .filter(|h| h.identity == identity)?
            .tabs
            .get_mut(&activity.tab_id)
            .filter(|t| t.run_generation == activity.run_generation)?;
        if has_signal(activity) {
            tracked.observed_agent_signal = true;
            remember_signal(&mut self.evidence, identity, activity);
        }
        if activity.activity_seq <= tracked.last_activity_seq {
            return None;
        }
        let status = activity.agent_status.as_ref();
        let next = effective_state(status);
        let previous = std::mem::replace(&mut tracked.last_state, next);
        tracked.last_activity_seq = activity.activity_seq;
        tracked.highest_seen_seq = tracked
            .highest_seen_seq
            .max(activity.seen_seq.min(activity.activity_seq));
        if (tab.has_agent_profile || tracked.observed_agent_signal)
            && next != previous
            && matches!(
                next,
                AgentState::Done | AgentState::Blocked | AgentState::Error
            )
            && activity.activity_seq > tracked.highest_seen_seq
        {
            return Some(NotificationCandidate {
                host_id: host,
                host_identity: identity,
                tab,
                activity,
                status: status?,
            });
        }
        None
    }
}

pub(crate) fn catalog_is_newer(current: Option<u64>, incoming: u64) -> bool {
    current.is_none_or(|seq| incoming > seq)
}

pub(crate) fn status_label(state: AgentState) -> &'static str {
    match state {
        AgentState::Done => "Done",
        AgentState::Blocked => "Blocked",
        AgentState::Error => "Error",
        AgentState::Idle => "Idle",
        AgentState::Working => "Working",
    }
}

fn safe_label(label: &str) -> Option<&str> {
    (label.chars().next().is_some_and(char::is_alphanumeric)
        && !label.contains("..")
        && label
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.')))
    .then_some(label)
}

fn safe_app_label(app: &str) -> Option<&'static str> {
    // OSC can select a known label, but must not supply arbitrary lock-screen text.
    BUILTIN_AGENT_PRESETS
        .iter()
        .find(|preset| {
            [preset.id, preset.detect_bin, preset.label]
                .iter()
                .any(|name| name.eq_ignore_ascii_case(app))
        })
        .map(|preset| preset.label)
}

pub(crate) fn route_notification(
    candidate: NotificationCandidate<'_>,
    window_active: bool,
    visible: bool,
    prefs: NotificationPrefs,
) -> NotificationEffect {
    if (window_active && (visible || !prefs.foreground_in_app))
        || (!window_active && !prefs.background_os)
    {
        return NotificationEffect::None;
    }
    let NotificationCandidate {
        host_id,
        host_identity,
        tab,
        activity,
        status,
    } = candidate;
    let agent = tab
        .profile_label
        .and_then(safe_label)
        .or_else(|| status.app.as_deref().and_then(safe_app_label))
        .or_else(|| if window_active { tab.alias.and_then(safe_label) } else { None })
        .unwrap_or("Agent");
    let host = safe_label(tab.host_label).unwrap_or("Host");
    let room = if tab.background {
        "Background"
    } else {
        tab.room_label.and_then(safe_label).unwrap_or("Room")
    };
    let location = format!(
        "{} · {}",
        host.chars().take(58).collect::<String>(),
        room.chars().take(59).collect::<String>()
    );
    let target = NotificationTarget {
        host_id: host_id.to_owned(),
        host_identity: host_identity.to_owned(),
        tab_id: activity.tab_id.clone(),
        run_generation: activity.run_generation,
    };
    let label = status_label(status.state);
    let agent_label = agent.chars().take(80 - label.len() - 2).collect::<String>();
    if window_active {
        let preview = status
            .msg
            .as_deref()
            .map(|text| sanitize_display_text(text, 96))
            .filter(|text| !text.trim().is_empty());
        NotificationEffect::InApp {
            toast: InAppToastPayload {
                state: status.state,
                agent_label,
                location,
                preview,
                target,
            },
            play_sound: prefs.sound_enabled,
        }
    } else {
        NotificationEffect::Os(OsNotificationPayload {
            identifier: format!("ddg-agent:{host_id}:{}", activity.tab_id),
            title: format!("{label}: {agent_label}"),
            body: location,
            sound: prefs.sound_enabled,
            target,
        })
    }
}

pub(crate) struct InAppNotification {
    pub payload: InAppToastPayload,
    pub token: u64,
}

#[derive(Default)]
pub(crate) struct InAppNotifications {
    pub cards: Vec<InAppNotification>,
    next_token: u64,
}

impl InAppNotifications {
    pub fn insert(&mut self, payload: InAppToastPayload) -> u64 {
        self.next_token += 1;
        let token = self.next_token;
        let matching = self.cards.iter().position(|card| {
            let old = &card.payload.target;
            old.host_id == payload.target.host_id && old.tab_id == payload.target.tab_id
        });
        let card = InAppNotification { payload, token };
        if let Some(index) = matching {
            self.cards[index] = card;
        } else {
            if self.cards.len() == 3 {
                let oldest_done = self
                    .cards
                    .iter()
                    .position(|c| c.payload.state == AgentState::Done);
                self.cards.remove(oldest_done.unwrap_or(0));
            }
            self.cards.push(card);
        }
        token
    }

    pub fn dismiss(&mut self, target: &NotificationTarget, token: u64) -> bool {
        let len = self.cards.len();
        self.cards
            .retain(|card| card.token != token || &card.payload.target != target);
        self.cards.len() != len
    }
}

pub(crate) fn toast_duration(state: AgentState) -> Duration {
    Duration::from_secs(if state == AgentState::Done { 6 } else { 10 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgentState::*;
    use ddg_agents_proto::{
        host::{RoomKind, RoomRecord, RoomVisibility, TabRecord, TabRuntimeState},
        terminal::{AgentStatusRecord, BlockedKind, ForegroundHint},
    };

    const HOST: &str = "local";
    const IDENTITY: &str = "host1";
    const TAB: &str = "ses_00000000000000000000000001";
    const META: NotificationTab<'_> = NotificationTab {
        has_agent_profile: false,
        profile_label: None,
        alias: Some("Build"),
        host_label: "Local",
        room_label: Some("Work"),
        background: false,
    };

    fn catalog(generation: u64, hidden: bool) -> Catalog {
        let mut catalog = Catalog::empty(IDENTITY);
        catalog.rooms.push(RoomRecord {
            id: if hidden {
                "rm_bg_host1"
            } else {
                "rm_00000000000000000000000001"
            }
            .into(),
            kind: if hidden {
                RoomKind::Background
            } else {
                RoomKind::Standard
            },
            visibility: if hidden {
                RoomVisibility::Hidden
            } else {
                RoomVisibility::Visible
            },
            name: None,
            icon: None,
            repos: Vec::new(),
            auto_name: String::new(),
            layout: None,
            tabs: vec![TabRecord {
                id: TAB.into(),
                run_generation: generation,
                parent_session_id: None,
                parent_host_id: None,
                agent_profile: None,
                space_cwd: None,
                last_cwd: None,
                name: None,
                title: String::new(),
                resume: None,
                executor: Default::default(),
                plugin_origin: None,
                worktree_scope: None,
                pty_id: Some(1),
                runtime: TabRuntimeState::Running { pty_id: 1, pid: 2 },
            }],
        });
        catalog
    }

    fn activity(seq: u64, state: Option<AgentState>, evidence: bool) -> TabActivity {
        TabActivity {
            tab_id: TAB.into(),
            run_generation: 1,
            agent_status: state.map(|state| AgentStatus {
                state,
                kind: None,
                progress: None,
                app: None,
                title: None,
                msg: None,
                records: if evidence {
                    vec![AgentStatusRecord {
                        id: None,
                        state,
                        kind: None,
                        progress: None,
                        app: None,
                        title: None,
                        msg: None,
                        updated_ms: 0,
                    }]
                } else {
                    Vec::new()
                },
                status_ms: 0,
            }),
            foreground: None,
            activity_seq: seq,
            seen_seq: 0,
        }
    }

    fn seeded() -> NotificationTracker {
        let mut tracker = NotificationTracker::default();
        tracker.seed_subscription(HOST, IDENTITY, &catalog(1, false), &[]);
        tracker
    }

    #[test]
    fn u01_notification_transitions_are_new_states_only() {
        let mut tracker = seeded();
        let meta = NotificationTab {
            has_agent_profile: true,
            ..META
        };
        for (seq, state, expected) in [
            (0, Some(Idle), false),
            (1, Some(Working), false),
            (2, Some(Done), true),
            (2, Some(Blocked), false),
            (1, Some(Error), false),
            (3, Some(Done), false),
            (4, None, false),
            (5, Some(Error), true),
        ] {
            assert_eq!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, meta, &activity(seq, state, false))
                    .is_some(),
                expected,
                "{seq} {state:?}"
            );
        }
        let mut hint = activity(6, Some(Error), false);
        hint.foreground = Some(ForegroundHint {
            pid: 42,
            comm: "sh".into(),
            script_hint: None,
        });
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, meta, &hint)
                .is_none()
        );
        for (index, kind) in [
            BlockedKind::Permission,
            BlockedKind::Question,
            BlockedKind::Auth,
        ]
        .into_iter()
        .enumerate()
        {
            let seq = 7 + 2 * index as u64;
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, meta, &activity(seq, Some(Working), false))
                    .is_none()
            );
            let mut blocked = activity(seq + 1, Some(Blocked), false);
            blocked.agent_status.as_mut().unwrap().kind = Some(kind);
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, meta, &blocked)
                    .is_some(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn u02_notification_evidence_is_learned_at_seq_zero_and_scoped_to_run() {
        let mut tracker = seeded();
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_none()
        );
        tracker = seeded();
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(0, Some(Idle), true))
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_some()
        );
        tracker.seed_subscription(
            HOST,
            IDENTITY,
            &catalog(1, false),
            &[activity(2, None, false)],
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(2, Some(Error), false))
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(3, Some(Error), false))
                .is_some()
        );
        tracker.reconcile_catalog(HOST, IDENTITY, &catalog(2, false));
        let mut done = activity(1, Some(Done), false);
        done.run_generation = 2;
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &done)
                .is_none()
        );
        tracker.seed_subscription(HOST, "replacement", &catalog(1, false), &[]);
        assert!(
            tracker
                .on_activity_changed(HOST, "replacement", META, &activity(1, Some(Done), false))
                .is_none()
        );
    }

    #[test]
    fn u02_notification_reconnect_evidence_is_bounded_and_pruned() {
        let mut tracker = NotificationTracker::default();
        let mut catalog = catalog(1, false);
        let template = catalog.rooms[0].tabs[0].clone();
        catalog.rooms = (1..=257)
            .map(|id| RoomRecord {
                id: format!("rm_{id:026}"),
                tabs: vec![TabRecord {
                    id: format!("ses_{id:026}"),
                    ..template.clone()
                }],
                ..catalog.rooms[0].clone()
            })
            .collect();
        tracker.seed_subscription(HOST, IDENTITY, &catalog, &[]);
        for tab in catalog.rooms.iter().flat_map(|room| &room.tabs) {
            let mut idle = activity(0, Some(Idle), true);
            idle.tab_id.clone_from(&tab.id);
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, META, &idle)
                    .is_none()
            );
        }
        assert_eq!(tracker.evidence.len(), 256);
        // The active tracker still knows about evicted evidence until the next subscription.
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_some()
        );
        tracker.seed_subscription(HOST, IDENTITY, &catalog, &[]);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_none()
        );
        let mut retained = activity(1, Some(Done), false);
        retained.tab_id = format!("ses_{:026}", 257);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &retained)
                .is_some()
        );
        tracker.reconcile_catalog(HOST, IDENTITY, &Catalog::empty(IDENTITY));
        assert!(tracker.evidence.is_empty());
    }

    #[test]
    fn u03_notification_baseline_seen_and_catalog_are_independent() {
        let mut tracker = NotificationTracker::default();
        let mut snapshot = activity(3, Some(Blocked), true);
        snapshot.seen_seq = 1000;
        tracker.seed_subscription(HOST, IDENTITY, &catalog(1, true), &[snapshot.clone()]);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &snapshot)
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(4, Some(Done), false))
                .is_some()
        );
        if catalog_is_newer(Some(2), 1) {
            tracker.reconcile_catalog(HOST, IDENTITY, &Catalog::empty(IDENTITY));
        }
        assert!(catalog_is_newer(Some(2), 3));
        tracker.reconcile_catalog(HOST, IDENTITY, &catalog(1, false));
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(5, Some(Done), false))
                .is_none()
        );
        tracker.on_seen_changed(HOST, TAB, 1, 8);
        tracker.on_seen_changed(HOST, TAB, 1, 6);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(7, Some(Blocked), false))
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(9, Some(Error), false))
                .is_some()
        );
        let mut shell = seeded();
        shell.on_seen_changed(HOST, TAB, 1, 1);
        assert!(
            shell
                .on_activity_changed(HOST, IDENTITY, META, &activity(2, Some(Done), false))
                .is_none()
        );
    }

    fn candidate<'a>(
        tab: NotificationTab<'a>,
        activity: &'a TabActivity,
    ) -> NotificationCandidate<'a> {
        NotificationCandidate {
            host_id: HOST,
            host_identity: IDENTITY,
            tab,
            activity,
            status: activity.agent_status.as_ref().unwrap(),
        }
    }

    #[test]
    fn u04_notification_routing_truth_table_and_consumed_suppression() {
        let activity = activity(1, Some(Done), true);
        for mask in 0..32 {
            let [
                active,
                visible,
                background_os,
                foreground_in_app,
                sound_enabled,
            ] = [1, 2, 4, 8, 16].map(|bit| mask & bit != 0);
            let prefs = NotificationPrefs {
                background_os,
                foreground_in_app,
                sound_enabled,
            };
            let effect = route_notification(candidate(META, &activity), active, visible, prefs);
            let counts = match effect {
                NotificationEffect::None => (0, 0, 0, 0),
                NotificationEffect::Os(payload) => (1, 0, u8::from(payload.sound), 0),
                NotificationEffect::InApp { play_sound, .. } => (0, 1, 0, u8::from(play_sound)),
            };
            let os = !active && background_os;
            let toast = active && !visible && foreground_in_app;
            assert_eq!(
                counts,
                (
                    os.into(),
                    toast.into(),
                    (os && sound_enabled).into(),
                    (toast && sound_enabled).into()
                ),
                "{mask:05b}"
            );
            let mut tracker = seeded();
            let candidate = tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity)
                .unwrap();
            assert_eq!(
                route_notification(candidate, true, true, prefs),
                NotificationEffect::None
            );
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, META, &activity)
                    .is_none()
            );
        }
    }

    #[test]
    fn u05_notification_os_excludes_untrusted_text_and_preview() {
        let mut activity = activity(1, Some(Blocked), true);
        let status = activity.agent_status.as_mut().unwrap();
        status.app = Some("sh -c token".into());
        status.title = Some("hidden-title\u{202e}".into());
        status.msg = Some(format!("private\n\u{202e}\u{0007}{}", "가".repeat(110)));
        let unsafe_meta = NotificationTab {
            profile_label: Some("/Users/dotdot/secret"),
            alias: Some("foo\\bar"),
            host_label: "~private",
            room_label: Some("../vault\u{2066}"),
            ..META
        };
        let prefs = NotificationPrefs::default();
        let NotificationEffect::Os(os) =
            route_notification(candidate(unsafe_meta, &activity), false, false, prefs)
        else {
            panic!("OS effect")
        };
        assert_eq!(os.title, "Blocked: Agent");
        assert_eq!(os.body, "Host · Room");
        assert_eq!(os.identifier, format!("ddg-agent:{HOST}:{TAB}"));
        let NotificationEffect::InApp { toast, .. } =
            route_notification(candidate(unsafe_meta, &activity), true, false, prefs)
        else {
            panic!("toast effect")
        };
        let preview = toast.preview.unwrap();
        assert_eq!(preview, format!("private{}", "가".repeat(89)));
        let long = "가".repeat(150);
        let safe = NotificationTab {
            profile_label: Some(&long),
            background: true,
            ..META
        };
        let NotificationEffect::Os(os) =
            route_notification(candidate(safe, &activity), false, false, prefs)
        else {
            panic!("OS effect")
        };
        assert_eq!(os.title, format!("Blocked: {}", "가".repeat(71)));
        assert_eq!(os.body, "Local · Background");
    }

    #[test]
    fn notifications_keep_safe_alias_in_toast_only() {
        let mut activity = activity(1, Some(Blocked), true);
        activity.run_generation = 7;
        let prefs = NotificationPrefs::default();
        let NotificationEffect::InApp { toast, .. } =
            route_notification(candidate(META, &activity), true, false, prefs)
        else {
            panic!("toast effect")
        };
        let NotificationEffect::Os(os) =
            route_notification(candidate(META, &activity), false, false, prefs)
        else {
            panic!("OS effect")
        };
        assert_eq!(toast.agent_label, "Build");
        assert_eq!(os.title, "Blocked: Agent");
        assert_eq!(os.body, "Local · Work");
        assert_eq!(os.target, toast.target);
        assert_eq!(
            os.target,
            NotificationTarget {
                host_id: HOST.into(),
                host_identity: IDENTITY.into(),
                tab_id: TAB.into(),
                run_generation: 7,
            },
        );
    }

    #[test]
    fn u06_notification_toasts_expire_and_replace_by_token() {
        let mut stack = InAppNotifications::default();
        let toast = |id: &str, state| InAppToastPayload {
            state,
            agent_label: "Agent".into(),
            location: "Local".into(),
            preview: None,
            target: NotificationTarget {
                host_id: HOST.into(),
                host_identity: IDENTITY.into(),
                tab_id: id.into(),
                run_generation: 1,
            },
        };
        let blocked = toast("blocked", Blocked);
        let old = stack.insert(blocked.clone());
        stack.insert(toast("done", Done));
        stack.insert(toast("done-new", Done));
        let current = stack.insert(blocked.clone());
        assert!(old < current);
        assert!(!stack.dismiss(&blocked.target, old));
        stack.insert(toast("error", Error));
        let ids = |stack: &InAppNotifications| {
            stack
                .cards
                .iter()
                .map(|item| item.payload.target.tab_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&stack), ["blocked", "done-new", "error"]);
        stack.insert(toast("error-new", Error));
        stack.insert(toast("blocked-new", Blocked));
        assert_eq!(ids(&stack), ["error", "error-new", "blocked-new"]);
        let replacement = stack.insert(blocked.clone());
        assert!(replacement > current);
        assert!(!stack.dismiss(&blocked.target, current));
        assert!(stack.dismiss(&blocked.target, replacement));
        assert_eq!(
            [Done, Blocked, Error].map(toast_duration),
            [6, 10, 10].map(Duration::from_secs)
        );
    }
}
