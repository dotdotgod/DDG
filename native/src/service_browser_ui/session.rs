use super::*;
use ddg_agents_proto::host::browser_tabs::{
    BrowserTab as SavedTab, BrowserTabLocation as Location, BrowserTabsState as Snapshot,
    FEATURE_BROWSER_TABS_V1, MAX_BROWSER_HISTORY as MAX_HISTORY, MAX_BROWSER_TAB_ID_BYTES,
    MAX_BROWSER_TABS as MAX_TABS, MAX_BROWSER_TABS_BYTES as MAX_BYTES, MAX_BROWSER_URL_BYTES,
};
use ddg_agents_transport::NativeConnection;
use serde_json::json;

pub(super) fn new_tab(profile: Option<&str>) -> Option<SavedTab> {
    Some(SavedTab {
        profile: profile?.to_owned(),
        id: ddg_agents_proto::id::generate_browser_id().ok()?,
        location: Location::ThisDevice,
        history: vec![],
        index: 0,
    })
}

pub(crate) fn session_url(raw: &str) -> Option<String> {
    let (_, rest) = raw.split_once("://")?;
    if raw.len() > MAX_BROWSER_URL_BYTES
        || raw.chars().any(char::is_control)
        || rest.split(['/', '?', '#', '\\']).next()?.contains('@')
    {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.as_str().len() <= MAX_BROWSER_URL_BYTES
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.into())
}

fn history_url(raw: &str) -> Option<String> {
    let value = session_url(raw)?;
    let url = url::Url::parse(&value).ok()?;
    let sensitive = |key: &str| {
        matches!(
            key.to_ascii_lowercase().as_str(),
            "code"
                | "access_token"
                | "id_token"
                | "refresh_token"
                | "oauth_token"
                | "oauth_verifier"
                | "client_secret"
                | "code_verifier"
                | "assertion"
                | "token"
                | "password"
                | "samlresponse"
                | "response_type"
                | "code_challenge"
                | "redirect_uri"
        )
    };
    let private = url.query_pairs().any(|(key, _)| sensitive(&key))
        || url.fragment().is_some_and(|fragment| {
            url::form_urlencoded::parse(fragment.as_bytes()).any(|(key, _)| sensitive(&key))
        })
        || url.path_segments().into_iter().flatten().any(|segment| {
            matches!(
                segment.to_ascii_lowercase().as_str(),
                "oauth" | "oauth2" | "oauth2.0"
            )
        });
    (!private).then_some(value)
}

fn check_tabs(revision: u64, tabs: &[SavedTab]) -> bool {
    tabs.len() <= MAX_TABS
        && serde_json::to_vec(&json!({"revision":revision,"tabs":tabs}))
            .is_ok_and(|wire| wire.len() <= MAX_BYTES)
}

fn valid_snapshot(snapshot: &Snapshot) -> bool {
    let mut ids = HashSet::new();
    check_tabs(snapshot.revision, &snapshot.tabs)
        && snapshot.tabs.iter().all(|tab| {
            !tab.id.is_empty()
                && tab.id.len() <= MAX_BROWSER_TAB_ID_BYTES
                && ids.insert(&tab.id)
                && !tab.profile.is_empty()
                && tab.profile.len() <= MAX_BROWSER_TAB_ID_BYTES
                && tab.history.len() <= MAX_HISTORY
                && tab.index < tab.history.len().max(1)
                && tab.history.iter().all(|url| session_url(url).is_some())
        })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct SessionRoom(pub(super) RoomKey, pub(super) String);

#[derive(Default)]
pub(super) struct BrowserSession {
    pub(super) revision: Option<u64>,
    // Ordered wire records, independent of any attached view.
    pub(super) tabs: Vec<(Option<u64>, SavedTab)>,
    pub(super) saved: Vec<SavedTab>,
    pub(super) connection: Option<NativeConnection>,
    pub(super) pending: Option<(NativeConnection, u64)>,
    sequence: u64,
    pub(super) failed: Option<NativeConnection>,
    uncertain: Option<(u64, Vec<SavedTab>)>,
    pub(super) stale: bool,
}

impl BrowserSession {
    fn records(&self) -> Vec<SavedTab> {
        self.tabs.iter().map(|(_, tab)| tab.clone()).collect()
    }

    fn install(&mut self, snapshot: Snapshot, next_ticket: &mut u64) -> Vec<u64> {
        self.revision = Some(snapshot.revision);
        self.saved = snapshot.tabs.clone();
        let mut prior = std::mem::take(&mut self.tabs);
        self.tabs = snapshot
            .tabs
            .into_iter()
            .map(|tab| {
                let ticket = if let Some(at) = prior.iter().position(|(_, old)| *old == tab) {
                    prior.swap_remove(at).0.unwrap()
                } else {
                    *next_ticket += 1;
                    *next_ticket
                };
                (Some(ticket), tab)
            })
            .collect();
        prior.into_iter().filter_map(|(ticket, _)| ticket).collect()
    }

    fn accept_list(&mut self, snapshot: Snapshot, next_ticket: &mut u64) -> Vec<u64> {
        let current = self.records();
        if self.revision.is_none() {
            // Only tabs opened before the initial list are local drafts.
            let drafts = std::mem::take(&mut self.tabs);
            self.install(snapshot, next_ticket);
            self.tabs.extend(drafts);
        } else if self.revision == Some(snapshot.revision) && self.saved == snapshot.tabs
            || self
                .uncertain
                .as_ref()
                .is_some_and(|(rev, tabs)| *rev == snapshot.revision && *tabs == snapshot.tabs)
        {
            self.revision = Some(snapshot.revision);
            self.saved = snapshot.tabs;
        } else if current == self.saved {
            return self.install(snapshot, next_ticket);
        } else {
            self.stale = true;
        }
        vec![]
    }

    fn changes(&self) -> Option<Vec<SavedTab>> {
        (!self.stale && self.tabs.iter().map(|(_, tab)| tab).ne(&self.saved)).then(|| self.records())
    }

    fn accept_save(&mut self, snapshot: Snapshot, revision: u64, sent: Vec<SavedTab>) -> bool {
        if sent != snapshot.tabs || revision != snapshot.revision {
            self.stale = true;
            return false;
        }
        self.revision = Some(snapshot.revision);
        self.saved = snapshot.tabs;
        self.uncertain = None;
        true
    }

    pub(super) fn close(&mut self, ticket: u64) -> bool {
        let count = self.tabs.len();
        self.tabs.retain(|(id, _)| *id != Some(ticket));
        self.tabs.len() != count
    }

    pub(super) fn remote_draft(&self, ticket: u64) -> bool {
        self.tabs.iter().any(|(id, tab)| {
            *id == Some(ticket) && tab.location == Location::Host
                && !self.saved.iter().any(|saved| saved.id == tab.id)
        })
    }

    fn close_with_remote_draft(&mut self, ticket: u64, paired: Option<u64>) -> (bool, Option<u64>) {
        let cancelled = paired.filter(|&remote| self.remote_draft(remote) && self.close(remote));
        (self.close(ticket), cancelled)
    }

    fn can_request(&self, connection: &NativeConnection) -> bool {
        self.pending
            .as_ref()
            .is_none_or(|(prior, _)| !prior.same_connection(connection))
            && self
                .failed
                .as_ref()
                .is_none_or(|prior| !prior.same_connection(connection))
    }
}

impl Desktop {
    pub(super) fn browser_session_room(&self) -> Option<SessionRoom> {
        if !self.show_tab_controls() {
            return None;
        }
        let machine = self.active_machine()?;
        let ConnectionState::Connected { host_id, .. } = &machine.conn_state else {
            return None;
        };
        Some(SessionRoom(
            RoomKey {
                room_id: self.room()?.id.clone(),
                host_id: machine.profile.id.clone(),
            },
            host_id.clone(),
        ))
    }

    pub(crate) fn sync_browser_session(&mut self, cx: &mut Context<Self>) {
        self.sync_live_browsers(cx);
        if let Some(key) = self.browser_session_room() {
            self.request_browser_session(key, cx);
        }
    }

    pub(super) fn request_browser_session(&mut self, key: SessionRoom, cx: &mut Context<Self>) {
        let Some(machine) = self.machine(&key.0.host_id) else {
            return;
        };
        let ConnectionState::Connected {
            host_id, conn_id, ..
        } = &machine.conn_state
        else {
            return;
        };
        if *host_id != key.1 || !machine.rooms.iter().any(|room| room.id == key.0.room_id) {
            return;
        }
        let Some(client) = self.bridge.client(&key.0.host_id) else {
            return;
        };
        if !client.supports_feature(FEATURE_BROWSER_TABS_V1) {
            return;
        }
        let Some(connection) = client.pin_native_connection(host_id, *conn_id) else {
            return;
        };
        let room = self
            .service_browsers
            .sessions
            .entry(key.clone())
            .or_default();
        if !room.can_request(&connection) {
            return;
        }
        let current = room
            .connection
            .as_ref()
            .is_some_and(|prior| prior.same_connection(&connection));
        let (sent, params) = if current {
            let Some(revision) = room.revision else {
                return;
            };
            let Some(records) = room.changes() else {
                return;
            };
            let Some(next) = revision.checked_add(1) else {
                self.cancel_browser_open(&key, &connection, cx);
                return;
            };
            if !check_tabs(next, &records) {
                self.notice = Some(
                    "Browser tabs exceed the room storage limit; close a tab to save changes."
                        .into(),
                );
                self.cancel_browser_open(&key, &connection, cx);
                return;
            }
            let params = json!({"room_id": key.0.room_id, "revision": revision, "tabs": records});
            room.uncertain = Some((next, records.clone()));
            (Some((next, records)), params)
        } else {
            (None, json!({"room_id": key.0.room_id}))
        };
        let request = room.sequence;
        room.sequence += 1;
        room.pending = Some((connection.clone(), request));
        let pinned = connection.clone();
        let save = sent.is_some();
        let task = self
            .bridge
            .cloud_runtime()
            .spawn(async move { pinned.browser_tabs_rpc::<Snapshot>(save, params).await });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                let browsers = &mut d.service_browsers;
                let Some(room) = browsers.sessions.get_mut(&key) else { return };
                if !room.pending.as_ref().is_some_and(|(pin, seq)| *seq == request && pin.same_connection(&connection)) {
                    return;
                }
                room.pending = None;
                if !connection.is_current() {
                    d.cancel_browser_open(&key, &connection, cx);
                    cx.notify();
                    return;
                }
                let prior_revision = room.revision;
                let mut dropped = Vec::new();
                match result {
                    Ok(Ok(snapshot)) if valid_snapshot(&snapshot) => {
                        if let Some((revision, sent)) = sent {
                            if !room.accept_save(snapshot, revision, sent) {
                                d.notice = Some("Browser tab save returned an unexpected revision or records; changes were not retried.".into());
                            }
                        } else {
                            room.connection = Some(connection);
                            dropped = room.accept_list(snapshot, &mut browsers.ticket);
                            room.uncertain = None;
                            for handles in browsers.active.values_mut() {
                                for ticket in &dropped { handles.remove(ticket); }
                            }
                            browsers.active.retain(|_, handles| !handles.is_empty());
                            if !dropped.is_empty() { d.agent_ui.invalidate(); }
                            if room.stale {
                                d.notice = Some("Browser tabs changed on another client. This window will not overwrite them. Reopen DDG to reload the saved tabs.".into());
                            }
                        }
                    }
                    Ok(Err(error)) if error.code == -32601 => {
                        room.failed = Some(connection);
                        d.notice = Some("The host does not support browser tab storage.".into());
                    }
                    Ok(Err(error)) if error.code == -32003 && save => {
                        room.uncertain = None;
                        room.connection = None;
                        room.stale = true;
                        d.notice = Some("Browser tabs changed on another client. This window will not overwrite them. Reopen DDG to reload the saved tabs.".into());
                    }
                    _ => {
                        room.failed = Some(connection);
                        d.notice = Some("Could not sync browser tabs with the room host.".into());
                    }
                }
                let changed = room.revision != prior_revision;
                for ticket in dropped { d.unpair_closed_browser(ticket, cx); }
                if changed { d.live_browser_revision_changed(&key, cx); }
                d.maybe_attach_new_host_browser(&key, cx);
                d.request_browser_session(key, cx);
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn track_browser_session(
        &mut self,
        ticket: u64,
        profile: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.browser_session_room() else {
            return;
        };
        if !self
            .bridge
            .client(&key.0.host_id)
            .is_some_and(|client| client.supports_feature(FEATURE_BROWSER_TABS_V1))
        {
            return;
        }
        let Some(tab) = new_tab(profile) else { return };
        let room = self
            .service_browsers
            .sessions
            .entry(key.clone())
            .or_default();
        if room.tabs.len() == MAX_TABS {
            self.notice =
                Some("The room has 64 saved browser tabs. This new tab is temporary.".into());
            return;
        }
        room.tabs.push((Some(ticket), tab));
        self.request_browser_session(key, cx);
    }

    pub(super) fn close_browser_session(&mut self, ticket: u64, cx: &mut Context<Self>) -> bool {
        let paired = self.paired_remote(ticket);
        let closed = self.service_browsers.sessions.iter_mut().find_map(|(key, room)| {
            let (local, draft) = room.close_with_remote_draft(ticket, paired);
            (local || draft.is_some()).then(|| (key.clone(), draft))
        });
        self.unpair_closed_browser(ticket, cx);
        if let Some((key, draft)) = closed {
            if let Some(draft) = draft {
                self.unpair_closed_browser(draft, cx);
            }
            self.request_browser_session(key, cx);
            return true;
        }
        false
    }

    pub(crate) fn update_browser_history(
        &mut self,
        ticket: u64,
        history: Vec<String>,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some((key, tab)) = self
            .service_browsers
            .sessions
            .iter_mut()
            .find_map(|(key, room)| {
                room.tabs
                    .iter_mut()
                    .find(|(id, _)| *id == Some(ticket))
                    .map(|(_, tab)| (key.clone(), tab))
            })
        else {
            return;
        };
        tab.history = history;
        tab.index = index;
        self.request_browser_session(key, cx);
    }

    pub(crate) fn saved_browser(&self, ticket: u64) -> Option<&SavedTab> {
        let key = self.browser_session_room()?;
        self.service_browsers
            .sessions
            .get(&key)?
            .tabs
            .iter()
            .find_map(|(id, tab)| (*id == Some(ticket)).then_some(tab))
    }

    pub(crate) fn saved_browser_rows(&self) -> Vec<(u64, String)> {
        let Some(key) = self.browser_session_room() else {
            return vec![];
        };
        let mut rows: Vec<_> = self
            .service_browsers
            .sessions
            .get(&key)
            .into_iter()
            .flat_map(|room| &room.tabs)
            .filter_map(|(ticket, tab)| {
                let ticket = (*ticket)?;
                if tab.location == Location::Host {
                    if live::is_split_host_record(tab) {
                        return (!self.is_remote_browser_child(ticket)).then(|| (ticket, format!("Unlinked {}", self.saved_host_browser_label(&key))));
                    }
                    return Some((ticket, self.saved_host_browser_label(&key)));
                }
                let active = self.browser_handle(ticket);
                if active.is_some_and(|handle| {
                    !handle.top_tab
                        || (handle.standalone.is_none()
                            && self.top_browser_parent(&key.0, ticket).is_none())
                }) {
                    return None;
                }
                let label = active
                    .map(|handle| handle.title.as_str())
                    .filter(|title| !title.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        tab.history.get(tab.index).and_then(|url| {
                            url::Url::parse(url).ok()?.host_str().map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "Browser".into());
                Some((ticket, label))
            })
            .collect();
        let mut temporary: Vec<_> = self
            .service_browsers
            .active
            .get(&(String::new(), 0))
            .into_iter()
            .flatten()
            .filter(|(ticket, handle)| {
                handle.standalone.as_ref() == Some(&key) && self.saved_browser(**ticket).is_none()
            })
            .map(|(&ticket, handle)| {
                (
                    ticket,
                    if handle.title.is_empty() {
                        "Browser".into()
                    } else {
                        handle.title.clone()
                    },
                )
            })
            .collect();
        temporary.sort_unstable_by_key(|(ticket, _)| *ticket);
        rows.extend(temporary);
        self.project_browser_modes(&key, &mut rows);
        rows
    }

    pub(crate) fn room_browser_available(&self, ticket: u64) -> bool {
        self.saved_browser(ticket).is_some_and(|tab| !live::is_split_host_record(tab) || !self.is_remote_browser_child(ticket))
            || self.browser_handle(ticket).is_some_and(|handle| {
                handle
                    .standalone
                    .as_ref()
                    .is_some_and(|key| self.browser_session_room().as_ref() == Some(key))
            })
    }

    pub(super) fn standalone_tools_parent(&self, key: &SessionRoom) -> Option<BrowserActionParent> {
        if self.browser_session_room().as_ref() != Some(key) { return None; }
        let (machine, tab) = self.service_browser_parent()?;
        if !matches!(machine.profile.transport, HostTransport::Local { .. }) || tab.plugin_owned {
            return None;
        }
        // Never search the room for a different agent to associate with this tab.
        super::annotation::agent_for(tab, tab.activity.as_ref())?;
        BrowserActionParent::capture(machine, tab)
    }

    pub(crate) fn open_room_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_room_browser_with_default(true, window, cx);
    }

    pub(super) fn open_room_browser_with_default(&mut self, arm: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_room_browser() {
            return;
        }
        let Some(key) = self.browser_session_room() else {
            return;
        };
        let launch = crate::browser_settings::launch(Some(&key.0.room_id));
        let machine = self.active_machine().unwrap();
        let parent = BrowserParent {
            host: machine.profile.id.clone(),
            run: (String::new(), 0),
            transport: machine.profile.transport.clone(),
            pin: machine.profile.expected_host_id.clone(),
        };
        self.service_browsers.ticket += 1;
        let ticket = self.service_browsers.ticket;
        let handle =
            ServiceBridgeHandle::start_standalone(parent, self, ticket, key, launch, None, cx);
        if arm { self.arm_new_local_browser(&handle.view, cx); }
        let profile = handle.view.read(cx).profile_key().map(str::to_owned);
        self.service_browsers
            .active
            .entry((String::new(), 0))
            .or_default()
            .insert(ticket, handle);
        self.track_browser_session(ticket, profile.as_deref(), cx);
        self.select_browser_child(ticket, window, cx);
    }

    pub(crate) fn select_saved_browser(
        &mut self,
        ticket: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.saved_browser(ticket).is_some_and(|tab| tab.location == Location::Host) {
            if self.saved_browser(ticket).is_some_and(live::is_split_host_record) {
                self.notice = Some("This Remote browser is not linked to a split here. Use × to close it.".into());
                cx.notify();
                return;
            }
            if self.attach_live_browser(ticket, cx) {
                self.select_browser_child(ticket, window, cx);
            }
            return;
        }
        if self.browser_handle(ticket).is_none() {
            let Some(tab) = self.saved_browser(ticket).cloned() else {
                return;
            };
            let Some(key) = self.browser_session_room() else {
                return;
            };
            let machine = self.active_machine().unwrap();
            let room = self.room().unwrap().id.clone();
            let parent = BrowserParent {
                host: machine.profile.id.clone(),
                run: (String::new(), 0),
                transport: machine.profile.transport.clone(),
                pin: machine.profile.expected_host_id.clone(),
            };
            let launch = crate::browser_settings::restore(&room, &tab.profile);
            let handle = ServiceBridgeHandle::start_standalone(
                parent,
                self,
                ticket,
                key,
                launch,
                Some(tab),
                cx,
            );
            self.service_browsers
                .active
                .entry((String::new(), 0))
                .or_default()
                .insert(ticket, handle);
        }
        self.select_browser_child(ticket, window, cx);
    }

    pub(crate) fn replace_saved_browser_profile(
        &mut self,
        ticket: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.browser_session_room() else {
            return;
        };
        let Some(tab) = self.saved_browser(ticket) else {
            return;
        };
        if crate::browser_settings::restore(&key.0.room_id, &tab.profile).is_ok() {
            return;
        }
        let launch = crate::browser_settings::launch(Some(&key.0.room_id));
        let Some(profile) = launch.as_ref().ok().and_then(|launch| launch.key.clone()) else {
            self.notice = Some(
                "Select a non-Incognito profile in Browser settings to restore this tab.".into(),
            );
            cx.notify();
            return;
        };
        let room = self.service_browsers.sessions.get_mut(&key).unwrap();
        let (_, tab) = room
            .tabs
            .iter_mut()
            .find(|(id, _)| *id == Some(ticket))
            .unwrap();
        tab.profile = profile;
        if let Some(handles) = self.service_browsers.active.get_mut(&(String::new(), 0)) {
            handles.remove(&ticket);
        }
        self.request_browser_session(key, cx);
        self.select_saved_browser(ticket, window, cx);
    }
}

// Observed engine URLs are written only after commit. Replay is explicit, including after restore.
#[derive(Default)]
pub(crate) struct BrowserHistory {
    pub(crate) urls: Vec<String>,
    pub(crate) index: usize,
    pub(crate) paused: bool,
    pub(crate) last_url: Option<String>,
    pub(crate) replay: Option<(usize, Instant)>,
}

impl BrowserHistory {
    pub(crate) fn restore(tab: SavedTab) -> Self {
        Self {
            paused: true,
            urls: tab.history,
            index: tab.index,
            ..Default::default()
        }
    }

    pub(crate) fn current_url(&self) -> Option<&str> {
        self.urls
            .get(self.index)
            .filter(|raw| history_url(raw).is_some())
            .map(String::as_str)
    }

    pub(crate) fn step(&self, forward: bool) -> Option<usize> {
        let safe = |index: &usize| history_url(&self.urls[*index]).is_some();
        if forward {
            (self.index + 1..self.urls.len()).find(safe)
        } else {
            (0..self.index).rev().find(safe)
        }
    }

    pub(crate) fn begin(&mut self, replay: Option<usize>) {
        self.paused = false;
        self.replay = replay.map(|index| (index, Instant::now() + Duration::from_secs(10)));
    }

    pub(crate) fn cancel(&mut self) {
        self.replay = None;
    }

    pub(crate) fn observe(&mut self, raw: &str) -> bool {
        let url = history_url(raw);
        if self
            .replay
            .is_some_and(|(_, deadline)| Instant::now() >= deadline)
        {
            self.cancel();
        }
        if self.paused || self.last_url == url {
            return false;
        }
        self.last_url = url.clone();
        let replay = self.replay.take();
        let Some(url) = url else { return false };
        if let Some((index, _)) = replay {
            if history_url(&self.urls[index]).as_ref() != Some(&url) {
                return false;
            }
            let changed = self.index != index;
            self.index = index;
            return changed;
        }
        if self.current_url().and_then(history_url).as_ref() == Some(&url) {
            return false;
        }
        self.urls.truncate(self.index + 1);
        if self.urls.len() == MAX_HISTORY {
            self.urls.remove(0);
        }
        self.index = self.urls.len();
        self.urls.push(url);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::core::prelude::v1::test;

    #[test]
    fn browser_session_restore_order_and_close_preserve_host_record() {
        let a = new_tab(Some("a")).unwrap();
        let mut host = new_tab(Some("host")).unwrap();
        host.location = Location::Host;
        let b = new_tab(Some("b")).unwrap();
        let mut room = BrowserSession::default();
        room.install(
            Snapshot {
                revision: 7,
                tabs: vec![a, host.clone(), b.clone()],
            },
            &mut 0,
        );
        assert_eq!(
            room.tabs
                .iter()
                .map(|(ticket, _)| *ticket)
                .collect::<Vec<_>>(),
            [Some(1), Some(2), Some(3)]
        );
        assert!(room.close(1));
        assert_eq!(room.records(), [host, b]);
        assert_eq!(room.revision, Some(7));
    }

    #[test]
    fn closing_local_cancels_an_unacknowledged_remote_but_never_closes_a_saved_remote() {
        let local = new_tab(Some("local")).unwrap();
        let mut remote = new_tab(Some("host")).unwrap();
        remote.location = Location::Host;
        let mut session = BrowserSession::default();
        session.install(Snapshot { revision: 4, tabs: vec![local.clone()] }, &mut 0);
        session.tabs.push((Some(2), remote.clone()));
        let sent = session.records();
        assert_eq!(session.close_with_remote_draft(1, Some(2)), (true, Some(2)));
        assert!(session.tabs.is_empty());
        // A save already on the wire may land after Close; the next save must remove the draft.
        assert!(session.accept_save(Snapshot { revision: 5, tabs: sent.clone() }, 5, sent));
        assert_eq!(session.changes(), Some(vec![]));
        assert!(!session.remote_draft(2));

        session.install(Snapshot { revision: 6, tabs: vec![local, remote.clone()] }, &mut 0);
        assert_eq!(session.close_with_remote_draft(1, Some(2)), (true, None));
        assert_eq!(session.changes(), Some(vec![remote]));
    }

    #[test]
    fn browser_session_retry_reconciles_the_same_remote_ticket() {
        let mut session = BrowserSession::default();
        session.install(Snapshot { revision: 3, tabs: vec![] }, &mut 0);
        let mut remote = new_tab(Some("host")).unwrap();
        remote.location = Location::Host;
        session.tabs.push((Some(7), remote.clone()));
        session.uncertain = Some((4, vec![remote.clone()]));
        assert!(session.remote_draft(7));
        // A lost acknowledgement must not create a second remote record on explicit retry.
        let mut next_ticket = 7;
        assert!(session.accept_list(Snapshot { revision: 4, tabs: vec![remote] }, &mut next_ticket).is_empty());
        assert!(!session.remote_draft(7));
        assert!(session.changes().is_none());
        assert_eq!(session.tabs[0].0, Some(7));
        assert_eq!(session.accept_list(Snapshot { revision: 5, tabs: vec![] }, &mut next_ticket), [7]);
    }

    #[gpui::test]
    fn browser_session_restore_survives_parent_prune_room_switch_and_disconnect(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = crate::tests::headless::desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                let key = d.browser_session_room().unwrap();
                let mut record = new_tab(Some("missing-test-profile")).unwrap();
                record.history.push("https://untrusted.test/".into());
                d.service_browsers
                    .sessions
                    .entry(key.clone())
                    .or_default()
                    .install(
                        Snapshot {
                            revision: 1,
                            tabs: vec![record],
                        },
                        &mut d.service_browsers.ticket,
                    );
                let ticket = d.saved_browser_rows()[0].0;
                assert!(d.browser_handle(ticket).is_none(), "restore must be lazy");
                d.select_saved_browser(ticket, window, cx);
                let handle = d.browser_handle(ticket).unwrap();
                assert!(
                    handle.cli.is_none()
                        && handle.pointer_connection.is_none()
                        && handle.scope.is_none()
                );
                assert!(handle.view.read(cx).needs_profile());
                d.room_mut()
                    .unwrap()
                    .focused_tab_mut()
                    .unwrap()
                    .run_generation += 1;
                d.prune_service_browsers();
                assert!(d.browser_handle(ticket).is_some());
                let original = d.active_room_id.clone();
                let other = crate::tests::room_rec(17, vec![crate::tests::tab_rec(17, true)]);
                d.machines[0].rooms.push(RoomView::from_record(
                    &other,
                    vec![TabView::from_record(&other.tabs[0], (80, 24))],
                ));
                d.active_room_id = Some(other.id);
                assert!(d.saved_browser_rows().is_empty() && d.selected_browser_ticket().is_none());
                d.active_room_id = original.clone();
                assert_eq!(d.saved_browser_rows()[0].0, ticket);
                d.machines[0].conn_state = ConnectionState::Connecting;
                d.prune_service_browsers();
                assert!(d.browser_handle(ticket).is_none());
                assert_eq!(d.service_browsers.sessions[&key].records().len(), 1);
                d.active_room_id = None;
                assert!(
                    d.close_browser_session(ticket, cx),
                    "close is scoped to ticket, not focus"
                );
                assert!(d.service_browsers.sessions[&key].records().is_empty());
            })
        });
    }

    #[test]
    fn browser_session_create_save_reconnect_keeps_authoritative_history_and_does_not_resave() {
        let mut room = BrowserSession::default();
        let mut ticket = 0;
        let mut existing = new_tab(Some("default")).unwrap();
        existing.history = vec![
            "https://example.test/oauth-docs".into(),
            "https://example.test/?code=product".into(),
        ];
        existing.index = 1;
        let restored_history = BrowserHistory::restore(existing.clone());
        assert!(restored_history.current_url().is_none());
        assert_eq!(restored_history.step(false), Some(0));
        room.accept_list(
            Snapshot {
                revision: 1,
                tabs: vec![existing.clone()],
            },
            &mut ticket,
        );
        assert!(room.changes().is_none(), "list must not produce a save");
        let new = new_tab(Some("default")).unwrap();
        room.tabs.push((Some(2), new.clone()));
        ticket = 2;
        let sent = room.changes().unwrap();
        assert_eq!(sent, [existing, new]);
        assert!(room.accept_save(
            Snapshot {
                revision: 2,
                tabs: sent.clone()
            },
            2,
            sent.clone()
        ));
        room.accept_list(
            Snapshot {
                revision: 2,
                tabs: sent.clone(),
            },
            &mut ticket,
        );
        assert_eq!(room.records(), sent);
        assert_eq!(ticket, 2);
        assert!(room.changes().is_none());
    }

    #[test]
    fn browser_session_reconnect_does_not_overwrite_a_stale_revision() {
        let mut room = BrowserSession::default();
        let mut ticket = 0;
        let original = new_tab(Some("a")).unwrap();
        room.accept_list(
            Snapshot {
                revision: 1,
                tabs: vec![original.clone()],
            },
            &mut ticket,
        );
        assert!(room.close(1));
        room.accept_list(
            Snapshot {
                revision: 1,
                tabs: vec![original.clone()],
            },
            &mut ticket,
        );
        assert!(!room.stale);
        assert!(room.records().is_empty());
        room.accept_list(
            Snapshot {
                revision: 2,
                tabs: vec![original],
            },
            &mut ticket,
        );
        assert!(room.stale);
        assert_eq!(room.revision, Some(1));
    }

    #[test]
    fn browser_session_replay_requires_matching_commit_and_ignores_oauth() {
        let mut history = BrowserHistory::default();
        assert!(history.observe("https://example.test/a"));
        assert!(history.observe("https://example.test/b"));
        history.begin(Some(0));
        assert!(!history.observe("https://example.test/callback?code=private"));
        assert_eq!(history.index, 1);
        history.begin(Some(0));
        assert!(!history.observe("https://example.test/unexpected"));
        assert_eq!(history.index, 1);
        history.begin(Some(0));
        assert!(history.observe("https://example.test/a"));
        assert_eq!(history.index, 0);
    }

    #[test]
    fn browser_session_incognito_and_paused_history_do_not_persist_navigation() {
        assert!(new_tab(None).is_none());
        let mut history = BrowserHistory {
            paused: true,
            urls: vec!["https://saved.test/".into()],
            ..Default::default()
        };
        assert!(!history.observe("https://remote.test/"));
        history.paused = false;
        assert!(!history.observe("https://a:b@remote.test/"));
        assert!(history.observe("https://example.test/"));
        history.begin(Some(0));
        assert!(history.observe("https://saved.test/"));
        assert_eq!((history.index, history.urls.len()), (0, 2));
        assert!(history.observe("https://new.test/"));
        assert_eq!(history.urls, ["https://saved.test/", "https://new.test/"]);
    }
}
