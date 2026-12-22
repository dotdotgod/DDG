use super::*;
use ddg_agents_proto::{
    host::view_control::*,
    id::{BROWSER_PREFIX, generate_browser_id},
    rpc::ErrorKind,
};

pub(super) struct BrowserIdentity {
    id: String,
    pub(super) connection: ddg_agents_transport::NativeConnection,
}

impl BrowserIdentity {
    fn new(connection: ddg_agents_transport::NativeConnection) -> Result<Self, RpcError> {
        if !connection.is_current() {
            return Err(unavailable("Browser parent connection changed"));
        }
        Ok(Self {
            id: generate_browser_id().map_err(|_| unavailable("could not allocate browser ID"))?,
            connection,
        })
    }
}

fn unavailable(message: &str) -> RpcError {
    RpcError::new(ErrorKind::Unavailable, message, None)
}

fn unsupported(message: &str) -> RpcError {
    RpcError::with_code(ErrorKind::Conflict, "layout_unavailable", message, None)
}

impl Desktop {
    pub(super) fn cli_browser_identity(
        &self,
        parent: &BrowserParent,
    ) -> Result<BrowserIdentity, RpcError> {
        let (machine, _) = running_parent(&self.machines, parent)
            .filter(|(m, _)| {
                matches!(m.profile.transport, HostTransport::Local { .. }) && m.has_live_catalog()
            })
            .ok_or_else(|| unavailable("Browser parent has no live local connection"))?;
        let ConnectionState::Connected {
            host_id, conn_id, ..
        } = &machine.conn_state
        else {
            unreachable!()
        };
        let connection = self
            .bridge
            .client(&parent.host)
            .and_then(|client| client.pin_native_connection(host_id, *conn_id))
            .ok_or_else(|| unavailable("Browser parent connection changed"))?;
        BrowserIdentity::new(connection)
    }

    pub(crate) fn apply_view_control(
        &mut self,
        profile: &str,
        connection: &ddg_agents_transport::NativeConnection,
        deadline: Instant,
        job: ViewControlJob,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ViewControlResult, RpcError> {
        let (host, conn) = connection
            .identity()
            .filter(|(identity, id)| {
                self.bridge
                    .client(profile)
                    .and_then(|client| client.pin_native_connection(identity, *id))
                    .is_some_and(|current| current.same_connection(connection))
            })
            .filter(|_| Instant::now() < deadline)
            .ok_or_else(|| {
                unavailable("local Native connection changed or view request expired")
            })?;
        let result =
            self.apply_live_view_control(profile, &host, conn, connection, job, window, cx);
        if result.is_ok() {
            cx.notify();
        }
        result
    }

    fn apply_live_view_control(
        &mut self,
        profile: &str,
        host: &str,
        conn: u64,
        connection: &ddg_agents_transport::NativeConnection,
        job: ViewControlJob,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ViewControlResult, RpcError> {
        let machine = self.machine(profile).filter(|m| {
            matches!(m.profile.transport, HostTransport::Local { .. }) && m.has_live_catalog()
                && job.min_catalog_seq.is_none_or(|minimum| m.catalog_seq.is_some_and(|seq| seq >= minimum))
                && matches!(&m.conn_state, ConnectionState::Connected { host_id, conn_id, .. } if host_id == host && *conn_id == conn)
        }).ok_or_else(|| unavailable("local Native connection or catalog changed"))?;
        let matches_run = |id: &str, generation: u64| {
            job.runs
                .iter()
                .any(|run| run.session_id == id && run.run_generation == generation)
        };
        let allowed_tab = |tab: &&TabView| {
            tab.is_running()
                && !tab.closing
                && !tab.plugin_owned
                && matches_run(&tab.id, tab.run_generation)
        };
        let find_parent = |id: &str| {
            machine
                .rooms
                .iter()
                .find_map(|room| {
                    room.tabs
                        .iter()
                        .find(|t| t.id == id)
                        .filter(allowed_tab)
                        .map(|tab| (&room.id, tab, false))
                })
                .or_else(|| {
                    machine
                        .background
                        .iter()
                        .find(|(_, t)| t.id == id && allowed_tab(&t))
                        .map(|(room, tab)| (room, tab, true))
                })
        };
        let eligible_browser = |handle: &&ServiceBridgeHandle| {
            handle.parent.host == profile
                && handle.parent.transport == machine.profile.transport
                && handle.parent.pin == machine.profile.expected_host_id
                && handle
                    .cli
                    .as_ref()
                    .is_some_and(|identity| identity.connection.same_connection(connection))
                && find_parent(&handle.parent.run.0)
                    .is_some_and(|(_, tab, _)| tab.run_generation == handle.parent.run.1)
        };
        let browsers = || {
            self.service_browsers
                .active
                .values()
                .flat_map(|handles| handles.iter())
                .filter(|(_, handle)| eligible_browser(handle))
        };
        if job.command == ViewCommand::List {
            let selected = self.selected_browser_ticket();
            let placement_v2 = self.bridge.client(profile)
                .is_some_and(|client| client.supports_feature(FEATURE_VIEW_PLACEMENT_V2));
            let mut browsers: Vec<_> = browsers()
                .map(|(&ticket, handle)| BrowserViewInfo {
                    id: handle.cli.as_ref().unwrap().id.clone(),
                    parent: ViewRun {
                        session_id: handle.parent.run.0.clone(),
                        run_generation: handle.parent.run.1,
                    },
                    layout: if placement_v2 && handle.top_tab {
                        ViewLayout::Tab
                    } else if selected != Some(ticket) {
                        ViewLayout::Background
                    } else if let Some(axis) = self.browser_split_axis() {
                        ViewLayout::Split {
                            axis,
                            ratio_bp: (self.service_browsers.terminal_ratio.unwrap_or(0.5)
                                * 10000.0)
                                .round() as u16,
                        }
                    } else if placement_v2 {
                        ViewLayout::Modal
                    } else {
                        ViewLayout::Single
                    },
                })
                .collect();
            browsers.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            return Ok(ViewControlResult::Browsers { browsers });
        }
        if self.active_overlay.is_some()
            || self.plugins.overlay.is_some()
            || self.recovery_review_has_input()
        {
            return Err(unavailable(
                "close the active Native dialog before changing a view",
            ));
        }
        let missing_parent = || {
            RpcError::session_not_running(
                "parent session is no longer active on this local Native connection",
            )
        };
        if let ViewCommand::Create {
            parent,
            url,
            layout,
        } = job.command
        {
            // A scoped caller has exactly its own run in the Host allowlist; an operator may use the current parent.
            let id = parent
                .as_deref()
                .or_else(|| {
                    self.service_browser_parent()
                        .filter(|(m, t)| {
                            m.profile.id == profile && matches_run(&t.id, t.run_generation)
                        })
                        .map(|(_, t)| t.id.as_str())
                })
                .or_else(|| (job.runs.len() == 1).then(|| job.runs[0].session_id.as_str()))
                .ok_or_else(missing_parent)?;
            let (room, tab, hidden) = find_parent(id).ok_or_else(missing_parent)?;
            if layout != ViewLayout::Background && hidden {
                return Err(unsupported(
                    "a visible Browser requires a visible parent session",
                ));
            }
            if self.browser_children_for(machine, tab).count() >= MAX_BROWSER_CHILDREN_PER_PARENT {
                return Err(unsupported("parent Browser limit reached"));
            }
            let url = url.as_deref().map(initial_browser_url).transpose()?;
            let parent = BrowserParent {
                host: profile.into(),
                run: (tab.id.clone(), tab.run_generation),
                transport: machine.profile.transport.clone(),
                pin: machine.profile.expected_host_id.clone(),
            };
            let info = ViewRun {
                session_id: tab.id.clone(),
                run_generation: tab.run_generation,
            };
            let room = room.clone();
            let identity = BrowserIdentity::new(connection.clone())?;
            let id = identity.id.clone();
            if layout != ViewLayout::Background {
                self.select_cli_tab(profile, &room, &info.session_id, window, cx)?;
            }
            let ticket = self.spawn_service_browser(parent, None, vec![], Some(identity), url, cx);
            if layout != ViewLayout::Background {
                self.show_cli_browser(ticket, layout, window, cx);
            } else if self
                .selected_browser_ticket()
                .and_then(|ticket| self.browser_child(ticket))
                .is_none_or(|handle| {
                    handle.parent.host != profile
                        || handle.parent.run != (info.session_id.clone(), info.run_generation)
                })
            {
                self.select_browser_pointer_target(
                    &(info.session_id.clone(), info.run_generation),
                    ticket,
                    cx,
                );
            }
            return Ok(ViewControlResult::Browser {
                browser: BrowserViewInfo {
                    id,
                    parent: info,
                    layout,
                },
            });
        }
        let (id, layout, close) = match job.command {
            ViewCommand::Focus { id } => (id, None, false),
            ViewCommand::Layout { id, layout } => (id, Some(layout), false),
            ViewCommand::Background { id } => (id, Some(ViewLayout::Background), false),
            ViewCommand::Close { id } => (id, None, true),
            _ => unreachable!(),
        };
        if id.starts_with(BROWSER_PREFIX) {
            let (&ticket, handle) = browsers()
                .find(|(_, handle)| handle.cli.as_ref().unwrap().id == id)
                .ok_or_else(|| {
                    RpcError::session_not_found(
                        "Browser ID is not active in this parent run and connection",
                    )
                })?;
            if close {
                self.close_browser_child(ticket, window, cx);
            } else if layout == Some(ViewLayout::Background) {
                self.background_browser(ticket, window, cx);
            } else if layout.is_none() && self.selected_browser_ticket() == Some(ticket) {
                self.focus_browser_panel(ticket, window, cx);
                self.service_browsers.focus_child = true;
            } else {
                let parent = handle.parent.run.0.clone();
                let (room, _, hidden) = find_parent(&parent).ok_or_else(missing_parent)?;
                if hidden {
                    return Err(unsupported(
                        "a visible Browser requires a visible parent session",
                    ));
                }
                let room = room.clone();
                self.select_cli_tab(profile, &room, &parent, window, cx)?;
                let layout = layout.unwrap_or(if self.browser_is_top_tab(ticket) {
                    ViewLayout::Tab
                } else {
                    ViewLayout::Single
                });
                self.show_cli_browser(ticket, layout, window, cx);
            }
        } else {
            if close {
                return Err(RpcError::invalid_params("PTY close uses host.tab_close"));
            }
            let (room, _, hidden) = find_parent(&id).ok_or_else(missing_parent)?;
            let room = room.clone();
            self.control_pty_view(profile, &room, &id, hidden, layout, window, cx)?;
        }
        Ok(ViewControlResult::Changed { id })
    }

    fn select_cli_tab(
        &mut self,
        profile: &str,
        room: &str,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), RpcError> {
        if self
            .service_browser_parent()
            .is_some_and(|(machine, tab)| machine.profile.id != profile || tab.id != id)
        {
            self.hide_browser(window, cx);
        }
        self.close_peek(false);
        let key = RoomKey {
            host_id: profile.into(),
            room_id: room.into(),
        };
        if !self.select_requested_tab(&key, id) {
            return Err(RpcError::session_not_running("session is not selectable"));
        }
        Ok(())
    }

    fn show_cli_browser(
        &mut self,
        ticket: u64,
        layout: ViewLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.assign_browser_tab(ticket, layout == ViewLayout::Tab);
        let axis = if let ViewLayout::Split { axis, ratio_bp } = layout {
            self.service_browsers.terminal_ratio = Some(f32::from(ratio_bp) / 10000.0);
            Some(axis)
        } else {
            None
        };
        self.show_browser_child(ticket, axis, window, cx);
    }

    fn control_pty_view(
        &mut self,
        profile: &str,
        room: &str,
        id: &str,
        hidden: bool,
        layout: Option<ViewLayout>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), RpcError> {
        if hidden {
            match layout {
                Some(ViewLayout::Background) => {
                    if self
                        .peek
                        .as_ref()
                        .is_some_and(|peek| peek.host == profile && peek.tab.id == id)
                    {
                        self.dismiss_background_peek(window);
                    }
                }
                None | Some(ViewLayout::Single | ViewLayout::Modal) => {
                    if !self
                        .peek
                        .as_ref()
                        .is_some_and(|peek| peek.host == profile && peek.tab.id == id)
                    {
                        self.close_peek(false);
                        if !self.open_background_peek(profile, room, id, window) {
                            return Err(unsupported("background session is not selectable"));
                        }
                    }
                    self.focus_pane(id, window);
                }
                _ => return Err(unsupported("split requires an existing visible PTY split")),
            }
            return Ok(());
        }
        if layout == Some(ViewLayout::Background) {
            let view = self
                .machine(profile)
                .and_then(|m| m.rooms.iter().find(|r| r.id == room))
                .unwrap();
            let index = view.tabs.iter().position(|t| t.id == id).unwrap();
            let focused = view.focused_tab_id() == Some(id);
            if view.tabs[index].parked && !focused {
                return Ok(());
            }
            let next = pty_background_sibling(view, id)?;
            let active = focused
                && self.active_host_id == profile
                && self.active_room_id.as_deref() == Some(room)
                && self.peek.is_none();
            if active && self.selected_browser_ticket().is_some() {
                // Browser is a child of the focused PTY; unrelated pages stay selected.
                self.hide_browser(window, cx);
            }
            let view = self
                .machine_mut(profile)
                .and_then(|m| m.rooms.iter_mut().find(|r| r.id == room))
                .unwrap();
            view.tabs[index].parked = true;
            if focused {
                view.zoomed_tab_id = None;
                view.select_tab_by_id(&next);
            }
            self.agent_ui.invalidate();
            if active {
                self.focus.focus(window);
                self.record_focus_control();
                self.ensure_selected_attached();
                self.advance_focus_control();
            }
            return Ok(());
        }
        if matches!(layout, Some(ViewLayout::Modal | ViewLayout::Tab)) {
            let view = self.machine(profile)
                .and_then(|m| m.rooms.iter().find(|r| r.id == room)).unwrap();
            if layout == Some(ViewLayout::Modal)
                && view.local_child_parent(id).is_none() && child_tree::split_anchor(view, id).is_none() {
                return Err(unsupported("only a child session can open as a modal"));
            }
            if layout == Some(ViewLayout::Tab) && !view.layout.groups.iter().any(|g| {
                matches!(g, PaneNode::Leaf { tab_id } if tab_id == id)
            }) {
                return Err(unsupported("workspace tab requires a standalone PTY; detach it from the split first"));
            }
        }
        let split = if let Some(ViewLayout::Split { axis, ratio_bp }) = layout {
            let view = self
                .machine(profile)
                .and_then(|m| m.rooms.iter().find(|r| r.id == room))
                .unwrap();
            let mut updated = view.layout.clone();
            if !updated
                .groups
                .iter_mut()
                .any(|group| reshape_split(group, id, axis, ratio_bp))
            {
                return Err(unsupported(
                    "session is not in an existing PTY split; use session split to create one",
                ));
            }
            Some(updated)
        } else {
            None
        };
        self.select_cli_tab(profile, room, id, window, cx)?;
        if layout.is_some() || self.browser_modal_ticket().is_some() || self.browser_workspace_ticket().is_some() {
            self.hide_browser(window, cx);
        } else if self.browser_split_axis().is_some() {
            self.focus_split_terminal(window, cx);
        }
        let view = self.room_mut().unwrap();
        if matches!(layout, Some(ViewLayout::Modal | ViewLayout::Tab)) {
            if let Some(tab) = view.tabs.iter_mut().find(|tab| tab.id == id) {
                tab.parked = layout == Some(ViewLayout::Modal);
            }
            view.zoomed_tab_id = None;
        }
        if layout == Some(ViewLayout::Single) && view.is_active_group_split() {
            view.zoomed_tab_id = Some(id.into());
        }
        if let Some(split) = split {
            view.layout = split;
            view.zoomed_tab_id = None;
            if view.tabs.iter().any(|tab| tab.id == id && tab.parked) {
                view.place_child(id, false);
            }
        }
        self.focus_pane(id, window);
        Ok(())
    }
}

fn initial_browser_url(raw: &str) -> Result<String, RpcError> {
    url::Url::parse(raw).ok()
        .filter(|url| !raw.chars().any(char::is_control)
            && matches!(url.scheme(), "http" | "https") && url.has_host()
            && url.username().is_empty() && url.password().is_none() && url.as_str().len() <= 2048)
        .map(Into::into)
        .ok_or_else(|| RpcError::invalid_params("initial Browser URL must be HTTP(S), at most 2048 bytes, without credentials or control characters"))
}

fn pty_background_sibling(room: &RoomView, id: &str) -> Result<TabId, RpcError> {
    let group = room.layout.groups.iter().find(|g| g.contains(id))
        .ok_or_else(|| unsupported("session has no layout group"))?;
    if matches!(group, PaneNode::Leaf { .. }) {
        return room.local_child_parent(id).map(|parent| parent.id.clone())
            .ok_or_else(|| unsupported("only a child with a visible local parent can move to Background"));
    }
    let anchor = child_tree::split_anchor(room, id).ok_or_else(|| {
        unsupported("only a visible child with a split anchor can move to Background")
    })?;
    room.tabs
        .iter()
        .filter(|t| !t.closing && !t.parked && t.id != id && group.contains(&t.id))
        .min_by_key(|t| t.id != anchor)
        .map(|t| t.id.clone())
        .ok_or_else(|| unsupported("split has no visible sibling"))
}

fn reshape_split(node: &mut PaneNode, id: &str, axis: SplitAxis, ratio: u16) -> bool {
    let PaneNode::Split {
        axis: current,
        ratio_bp,
        first,
        second,
    } = node
    else {
        return false;
    };
    let side = if first.contains(id) {
        first
    } else if second.contains(id) {
        second
    } else {
        return false;
    };
    if !reshape_split(side, id, axis, ratio) {
        *current = axis;
        *ratio_bp = ratio;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::core::prelude::v1::test;

    #[test]
    fn browser_cli_url_validation_matches_native_navigation() {
        assert_eq!(
            initial_browser_url("HTTPS://EXAMPLE.TEST").unwrap(),
            "https://example.test/"
        );
        for url in [
            "about:blank",
            "file:///tmp/a",
            "https://user:pw@example.test/",
            "https://example.test/\nx",
        ] {
            assert!(initial_browser_url(url).is_err());
        }
        assert!(initial_browser_url(&format!("https://example.test/{}", "é".repeat(400))).is_err());
    }

    #[gpui::test]
    fn browser_cli_pty_background_preserves_unrelated_browser_and_placement_on_error(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = crate::tests::headless::desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.service_browsers.launches = Some(Vec::new());
                d.open_service_browser(window, cx);
                let browser = d.selected_browser_ticket().unwrap();
                let room = d.room().unwrap().id.clone();
                let left = d.room().unwrap().tabs[1].id.clone();
                let right = d.room().unwrap().tabs[2].id.clone();
                d.room_mut().unwrap().tabs[1].parked = true;
                assert!(
                    d.control_pty_view(
                        "local",
                        &room,
                        &right,
                        false,
                        Some(ViewLayout::Background),
                        window,
                        cx
                    )
                    .is_err()
                );
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
                assert_eq!(d.selected_browser_ticket(), Some(browser));
                assert!(!d.room().unwrap().tabs[2].parked);
                d.room_mut().unwrap().tabs[1].parked = false;
                d.control_pty_view(
                    "local",
                    &room,
                    &right,
                    false,
                    Some(ViewLayout::Background),
                    window,
                    cx,
                )
                .unwrap();
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
                assert_eq!(d.selected_browser_ticket(), Some(browser));
                assert!(d.room().unwrap().tabs[2].parked);
                d.control_pty_view(
                    "local",
                    &room,
                    &right,
                    false,
                    Some(ViewLayout::Split {
                        axis: SplitAxis::Vertical,
                        ratio_bp: 6500,
                    }),
                    window,
                    cx,
                )
                .unwrap();
                assert!(!d.room().unwrap().tabs[2].parked);
                assert!(matches!(
                    d.room().unwrap().active_group(),
                    Some(PaneNode::Split {
                        axis: SplitAxis::Vertical,
                        ratio_bp: 6500,
                        ..
                    })
                ));
                assert_eq!(d.room().unwrap().tabs.len(), 3);
                assert!(d.control_pty_view("local", &room, &right, false, Some(ViewLayout::Tab), window, cx).is_err());
                d.control_pty_view(
                    "local",
                    &room,
                    &right,
                    false,
                    Some(ViewLayout::Single),
                    window,
                    cx,
                )
                .unwrap();
                assert_eq!(d.room().unwrap().visible_tab_ids(), [right]);
            })
        });
    }
}
