use super::{
    FocusHost,
    model::{FocusEffect, FocusTarget, FocusTargetKind, peek_release_allowed},
};
use crate::{
    Desktop, MachineView, PeekState, RoomView, StreamPhase, TabView,
    layout::{pane_body_rect, pane_header_height, scaled_pane_grid},
};
use ddg_agents_proto::terminal::ControlMode;
use gpui::Window;

pub(crate) fn record_focus_control<H: FocusHost>(app: &mut H) {
    app.cancel_stale_file_drop();
    app.focus_state_mut().begin_intent();
    app.cancel_attachment();
    app.focus_state_mut().focus_control = None;
    if !app.focus_state().window_active || app.focus_intent_blocked() {
        return;
    }
    if let Some((host, tab)) = app
        .active_terminal_target()
        .filter(|(_, tab)| tab.is_running() && !tab.closing)
    {
        let target = FocusTarget {
            host_id: host.to_owned(),
            tab_id: tab.id.clone(),
            run_generation: tab.run_generation,
            kind: app.focus_kind(),
            conn_id: app.connection_id(host),
        };
        app.focus_state_mut().record_target(target);
    }
}

pub(crate) fn advance_focus_control<H: FocusHost>(app: &mut H) {
    if !app.terminal_has_keyboard() || app.has_pending_paste() {
        return;
    }
    let Some((host, tab)) = app.active_terminal_target() else {
        return;
    };
    if is_releasing(app, host, &tab.id)
        || tab.channel.is_none()
        || tab.vt.is_none()
        || tab.closing
        || !tab.is_running()
        || tab.control.pending.is_some()
    {
        return;
    }
    let Some(conn_id) = app.connection_id(host) else {
        return;
    };
    if tab.control.conn_id != Some(conn_id) {
        return;
    }
    let target = FocusTarget {
        host_id: host.to_owned(),
        tab_id: tab.id.clone(),
        run_generation: tab.run_generation,
        kind: app.focus_kind(),
        conn_id: Some(conn_id),
    };
    let mode = tab.mode;
    let Some(FocusEffect::Claim {
        kind,
        host,
        tab,
        connection,
    }) = app.focus_state_mut().advance(target, mode)
    else {
        return;
    };
    let request = match kind {
        FocusTargetKind::Normal => app.bridge().claim_control(&host, tab.clone(), connection),
        FocusTargetKind::BackgroundPeek => claim_background_peek(app, &host, &tab, connection),
        FocusTargetKind::PluginOverlay => app.claim_plugin_focus(&host, &tab),
    };
    if let Some(request) = request
        && let Some(tab) = app.find_tab_mut(&host, &tab)
    {
        tab.begin_control_claim(request, connection);
    }
}

pub(crate) fn is_releasing<H: FocusHost>(app: &H, host: &str, tab: &str) -> bool {
    let key = (host.to_owned(), tab.to_owned());
    app.focus_state().peek_releasing.contains_key(&key) || app.plugin_releasing(host, tab)
}

pub(crate) fn terminal_channel_allowed<H: FocusHost>(app: &H, host: &str, tab: &TabView) -> bool {
    app.focus_state().window_active
        && app.machine(host).is_some_and(MachineView::has_live_catalog)
        && (tab.control.conn_id == app.connection_id(host)
            || cfg!(test) && tab.control.conn_id.is_none())
        && tab.is_running()
        && !tab.closing
        && tab.mode == ControlMode::Control
        && !is_releasing(app, host, &tab.id)
        && app
            .active_terminal_target()
            .is_some_and(|(h, target)| h == host && std::ptr::eq(target, tab))
}

pub(crate) trait AttachHost: FocusHost {
    fn note_attach_request(&mut self, host: &str, request: u64);
}

impl AttachHost for Desktop {
    fn note_attach_request(&mut self, host: &str, request: u64) {
        if let Some(machine) = self.machine_mut(host) {
            machine.latest_attach_request = Some(request);
        }
    }
}

pub(crate) fn ensure_selected_attached(app: &mut impl AttachHost) {
    app.observe_plugin_view();
    if app.has_plugin_overlay() {
        return;
    }
    if let Some(peek) = app.peek() {
        let host = peek.host.clone();
        if app
            .machine(&host)
            .is_some_and(|m| m.is_connected() && m.catalog_seq.is_some())
        {
            let conn_id = app.connection_id(&host);
            let peek = app.peek_mut().unwrap();
            if peek.tab.stream_phase() == StreamPhase::Detached && peek.tab.begin_attach() {
                peek.tab.control.conn_id = conn_id;
                let (room, tab, generation) = (
                    peek.room.clone(),
                    peek.tab.id.clone(),
                    peek.tab.run_generation,
                );
                let request = app.bridge().attach_tab(
                    &host,
                    conn_id,
                    room,
                    tab,
                    generation,
                    app.viewport_grid(),
                    false,
                    false,
                );
                app.note_attach_request(&host, request);
                app.peek_mut().unwrap().tab.attach_request = Some(request);
            }
        }
        app.mark_active_seen();
        return;
    }
    app.mark_active_seen();
    if !app.is_active_connected() {
        return;
    }
    let hid = app.active_host_id().to_owned();
    let (_, font_w, font_h) = app.font_grid();
    let panes = app.panes_for_focus();
    let scale = app.ui_scale();
    let header_h = pane_header_height(scale, panes.len() > 1);
    let conn_id = app.connection_id(&hid);
    let focused = app
        .room()
        .and_then(RoomView::focused_tab_id)
        .map(str::to_owned);
    let can_attach_control = app.terminal_has_keyboard();
    let Some(room) = app.room_mut() else {
        return;
    };
    let room_id = room.id.clone();
    let mut attach = Vec::new();
    for (id, rect) in panes {
        if let Some(tab) = room.tabs.iter_mut().find(|tab| tab.id == id)
            && tab.begin_attach()
        {
            tab.control.conn_id = conn_id;
            attach.push((
                id,
                tab.run_generation,
                scaled_pane_grid(pane_body_rect(rect, header_h), font_w, font_h, scale),
            ));
        }
    }
    for (tab_id, generation, size) in attach {
        app.note_pane_attach(&hid, &room_id, &tab_id);
        let want_control = can_attach_control
            && focused.as_ref() == Some(&tab_id)
            && (app.focus_state().startup_focus
                || app
                    .focus_state()
                    .focus_control
                    .as_ref()
                    .is_some_and(|intent| {
                        !intent.consumed
                            && intent.host_id == hid
                            && intent.tab_id == tab_id
                            && intent.run_generation == generation
                            && intent.conn_id == conn_id
                    }))
            && !is_releasing(app, &hid, &tab_id);
        let request = app.bridge().attach_tab(
            &hid,
            conn_id,
            room_id.clone(),
            tab_id.clone(),
            generation,
            size,
            want_control,
            false,
        );
        app.note_attach_request(&hid, request);
        if let Some(tab) = app.find_tab_mut(&hid, &tab_id) {
            tab.attach_request = Some(request);
        }
    }
}

pub(crate) fn focus_pane(app: &mut impl AttachHost, tab_id: &str, window: &mut Window) -> bool {
    if app.peek().is_some_and(|peek| peek.tab.id == tab_id) {
        app.invalidate_find_if_stale(window);
        record_focus_control(app);
        if window.is_window_active() || cfg!(test) {
            advance_focus_control(app);
        }
        app.focus_terminal_or_find(window);
        app.mark_active_seen();
        return true;
    }
    if !app
        .room_mut()
        .is_some_and(|room| room.select_tab_by_id(tab_id))
    {
        return false;
    }
    app.invalidate_find_if_stale(window);
    record_focus_control(app);
    ensure_selected_attached(app);
    if window.is_window_active() || cfg!(test) {
        advance_focus_control(app);
    }
    app.focus_terminal_or_find(window);
    true
}

pub(crate) fn open_background_peek(
    app: &mut impl AttachHost,
    host: &str,
    room: &str,
    tab_id: &str,
    window: &Window,
) -> bool {
    if app.peek().is_some_and(|peek| {
        peek.host == host
            && peek.tab.id == tab_id
            && !peek.tab.can_retry_peek(std::time::Instant::now())
    }) {
        return false;
    }
    let Some(mut tab) = app
        .machine(host)
        .filter(|m| m.has_live_catalog())
        .and_then(|m| {
            m.background.iter().find(|(room_id, tab)| room_id == room && tab.id == tab_id)
        })
        .map(|(_, tab)| tab.metadata_copy())
    else {
        return false;
    };
    if !tab.begin_attach() {
        return false;
    }
    close_peek(app, false);
    tab.control.conn_id = app.connection_id(host);
    let (grid, measured) = app.measure_peek_viewport(host, window);
    let request = app.bridge().attach_tab(
        host,
        tab.control.conn_id,
        room.to_owned(),
        tab.id.clone(),
        tab.run_generation,
        grid,
        false,
        measured && app.focus_state().window_active && !is_releasing(app, host, tab_id),
    );
    app.note_attach_request(host, request);
    tab.attach_request = Some(request);
    app.invalidate_tab_drag();
    app.cancel_attachment();
    app.cancel_pending_file_drop();
    app.set_peek(PeekState {
        host: host.to_owned(),
        room: room.to_owned(),
        tab,
        claim: None,
    });
    app.observe_plugin_view();
    record_focus_control(app);
    true
}

pub(crate) fn close_peek<H: FocusHost>(app: &mut H, promoted: bool) {
    let Some(peek) = app.take_peek() else {
        return;
    };
    app.observe_plugin_view();
    if app.has_plugin_overlay() {
        app.detach_plugin_peek(peek);
        return;
    }
    let Some(conn_id) = peek
        .tab
        .control
        .conn_id
        .or_else(|| app.connection_id(&peek.host))
    else {
        return;
    };
    let release = peek_release_allowed(promoted, peek.tab.is_running());
    let channel = peek.tab.channel;
    let closed = peek
        .claim
        .as_ref()
        .map_or(Some(false), |claim| claim.close(channel, release));
    let request = match closed {
        None => peek.tab.control.pending.map(|pending| pending.request),
        Some(release) => app
            .bridge()
            .close_peek(&peek.host, peek.tab.id.clone(), channel, release, conn_id)
            .filter(|_| release),
    };
    if let Some(request) = request {
        app.focus_state_mut()
            .peek_releasing
            .insert((peek.host, peek.tab.id), request);
    }
}

pub(crate) fn dismiss_background_peek(app: &mut impl AttachHost, window: &mut Window) {
    close_peek(app, false);
    app.root_focus().focus(window);
    record_focus_control(app);
    ensure_selected_attached(app);
    advance_focus_control(app);
}

pub(crate) fn claim_background_peek<H: FocusHost>(
    app: &mut H,
    host: &str,
    id: &str,
    conn_id: u64,
) -> Option<u64> {
    let (request, claim) = app.bridge().claim_peek(host, id.to_owned(), conn_id)?;
    app.peek_mut()?.claim = Some(claim);
    Some(request)
}
