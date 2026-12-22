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
    pub runtime_agent: Option<&'static str>,
    pub legacy_activity: bool,
    pub profile_label: Option<&'a str>,
    pub alias: Option<&'a str>,
    pub host_label: &'a str,
    pub room_label: Option<&'a str>,
    pub background: bool,
}

pub(crate) struct NotificationCandidate<'a> {
    pub(super) host_id: &'a str,
    pub(super) host_identity: &'a str,
    pub(super) tab: NotificationTab<'a>,
    pub(super) activity: &'a TabActivity,
    pub(super) status: &'a AgentStatus,
}

#[derive(Default)]
pub(crate) struct NotificationTracker {
    hosts: HashMap<String, TrackedHost>,
    pub(super) evidence: VecDeque<(String, String, u64)>,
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
            if activity.foreground.is_none() && has_signal(activity) {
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
        let legacy = tab.legacy_activity && activity.foreground.is_none();
        if legacy && has_signal(activity) {
            tracked.observed_agent_signal = true;
            remember_signal(&mut self.evidence, identity, activity);
        }
        if activity.activity_seq <= tracked.last_activity_seq {
            return None;
        }
        let eligible = tab.runtime_agent.is_some() || legacy && (tab.has_agent_profile || tracked.observed_agent_signal);
        let status = activity.agent_status.as_ref();
        let next = effective_state(status.filter(|_| legacy || eligible));
        let previous = std::mem::replace(&mut tracked.last_state, next);
        tracked.last_activity_seq = activity.activity_seq;
        tracked.highest_seen_seq = tracked
            .highest_seen_seq
            .max(activity.seen_seq.min(activity.activity_seq));
        if eligible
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
        .or_else(|| tab.runtime_agent.map(|key| safe_app_label(key).unwrap_or(key)))
        .or_else(|| status.app.as_deref().and_then(safe_app_label))
        .or_else(|| {
            if window_active {
                tab.alias.and_then(safe_label)
            } else {
                None
            }
        })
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
