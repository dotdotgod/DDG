use super::{
    PluginOverlayHost,
    model::{
        ActionRow, ActionTarget, PaletteDraft, PendingAction, PendingPluginTab, PluginCall,
        PluginOverlayState, PluginReply, PluginTuiOverlay, Shortcut, ViewTarget, action_fields,
    },
};
use crate::{
    ConnectionState, ControlMode, MAX_PENDING, PeekState, RoomId, RoomKey, RoomView, TabId,
    TabView, accept_tab_attach, agent_nav_action,
    host_bridge::{self, BridgeInbox, PluginConnection},
    nav_modifiers, room_nav_action, settings_key, tab_action,
    terminal_interaction::{self, TerminalShortcut},
    zoom_action,
};
use ddg_agents_proto::{
    host::{
        Catalog, FEATURE_PLUGINS_V1, PluginActionRunResult, PluginOverlayCloseParams,
        PluginOverlayPromoteParams, PluginStreamEvent, RoomVisibility,
    },
    id::sanitize_display_text,
    plugin::{PluginActionScope, PluginInfo, PluginStatus, PluginTuiMode},
};
use gpui::{prelude::*, *};
use std::sync::Arc;

pub(crate) struct PluginPalette<H: PluginOverlayHost> {
    pub(super) input: Entity<PaletteInput<H>>,
    pub(super) selected: usize,
    pub(super) return_focus_zone: Option<FocusHandle>,
    pub(super) rows: Vec<ActionRow>,
    pub(super) scroll: ScrollHandle,
}

// PaletteDraft's platform owner is the rename modal. Share its editor
// state, but validate the palette entity before committing any platform edit.
pub(super) struct PaletteInput<H: PluginOverlayHost> {
    pub(super) owner: WeakEntity<H>,
    pub(super) draft: PaletteDraft,
}

impl<H: PluginOverlayHost> PaletteInput<H> {
    fn edit(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut PaletteDraft)) {
        let id = cx.entity_id();
        let _ = self.owner.clone().update(cx, |owner, cx| {
            if let Some(state) = owner.active_palette_mut()
                && state.input.entity_id() == id
            {
                let before = self.draft.value().len();
                edit(&mut self.draft);
                if before != self.draft.value().len() {
                    state.selected = 0;
                }
                cx.notify();
            }
        });
    }
}

impl<H: PluginOverlayHost> EntityInputHandler for PaletteInput<H> {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let _ = (adjusted, window);
        let text: Vec<_> = self
            .draft
            .value()
            .encode_utf16()
            .chain(self.draft.marked.encode_utf16())
            .collect();
        String::from_utf16(text.get(range)?).ok()
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end =
            self.draft.value().encode_utf16().count() + self.draft.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        let start = self.draft.value().encode_utf16().count();
        self.draft
            .has_marked()
            .then(|| start..start + self.draft.marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |d| {
            let marked = std::mem::take(&mut d.marked);
            d.paste(&marked);
        });
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |d| {
            d.marked.clear();
            d.paste(text);
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        text: &str,
        _: Option<std::ops::Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |d| {
            d.marked =
                sanitize_display_text(text, 80usize.saturating_sub(d.value().chars().count()))
        });
    }

    fn bounds_for_range(
        &mut self,
        _: std::ops::Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.draft.value().encode_utf16().count() + self.draft.marked.encode_utf16().count())
    }
}

pub(crate) fn restore_plugin_focus(focus: Option<FocusHandle>, window: &mut Window) {
    if let Some(focus) = focus {
        focus.focus(window);
    } else {
        window.blur();
    }
}

fn primary_shift(key: &Keystroke, mac: bool) -> bool {
    nav_modifiers(key.modifiers, mac)
}

pub(crate) fn palette_chord(key: &Keystroke, mac: bool) -> bool {
    primary_shift(key, mac) && key.key == "k"
}

pub(super) fn parse_shortcut(raw: &str, mac: bool) -> Shortcut {
    let normalized = raw
        .to_ascii_lowercase()
        .replace("cmdorctrl", if mac { "cmd" } else { "ctrl" })
        .replace("command", "cmd")
        .replace("super", "cmd")
        .replace("option", "alt")
        .replace("⌘", "cmd-")
        .replace("⇧", "shift-")
        .replace('+', "-");
    let Ok(key) = Keystroke::parse(&normalized) else {
        return Shortcut::Conflict;
    };
    let m = key.modifiers;
    let k = key.key.as_str();
    // Bare, secondary-modifier and function chords belong to the PTY / local inputs.
    let primary = m.platform == mac && m.control != mac && !m.function;
    let reserved = !primary
        || (!mac && !m.shift)
        || (m.shift && !m.alt && matches!(k, "p" | "l" | "a" | "t" | "n" | "w" | "k"))
        || (mac && !m.shift && !m.alt && matches!(k, "q" | "m" | "h"))
        || matches!(k, "escape" | "enter" | "tab" | "backspace" | "space")
        || settings_key(k, m, mac)
        || zoom_action(k, m, mac).is_some()
        || tab_action(k, m, mac).is_some()
        || room_nav_action(k, m, mac).is_some()
        || agent_nav_action(k, m, mac).is_some()
        || TerminalShortcut::from_keystroke(&key, mac).is_some()
        || terminal_interaction::is_find_shortcut(&key, mac);
    if reserved {
        Shortcut::Conflict
    } else {
        Shortcut::Bound(sanitize_display_text(raw, 45), key)
    }
}

fn same_chord(a: &Keystroke, b: &Keystroke) -> bool {
    a.key.eq_ignore_ascii_case(&b.key) && a.modifiers == b.modifiers
}

pub(crate) fn load() -> PluginOverlayState {
    let path = ddg_agents_os::paths::config_dir().map(|dir| dir.join("plugin-keybindings.json"));
    let overrides = path
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    PluginOverlayState {
        overrides,
        ..PluginOverlayState::default()
    }
}
pub(crate) fn plugin_context<H: PluginOverlayHost>(app: &H) -> ViewTarget {
    let room = app.room();
    ViewTarget {
        host: app.active_host_id().to_owned(),
        room: room.map(|r| r.id.clone()),
        tab: room
            .and_then(RoomView::focused_tab)
            .filter(|t| !t.closing)
            .map(|tab| (tab.id.clone(), tab.run_generation)),
        peek: app.peek().map(|peek| {
            (
                peek.host.clone(),
                peek.tab.id.clone(),
                peek.tab.run_generation,
            )
        }),
    }
}

pub(crate) fn observe_plugin_view<H: PluginOverlayHost>(app: &mut H) {
    if app.plugin_state().request.is_some()
        || app.plugin_state().pending_tab.is_some()
        || app.active_palette().is_some()
    {
        let context = plugin_context(app);
        app.plugin_state_mut().observe(context);
    }
}

pub(crate) fn plugin_snapshot<'a, H: PluginOverlayHost>(
    app: &'a H,
    host: &str,
) -> Option<(&'a PluginConnection, &'a PluginStreamEvent)> {
    let state = app.plugin_state().hosts.get(host)?;
    if Some(&state.connection) != app.bridge().plugin_connection(host).as_ref() {
        return None;
    }
    Some((&state.connection, state.snapshot.as_ref().ok()?.as_ref()))
}

pub(crate) fn plugin_status<H: PluginOverlayHost>(app: &H, host: &str) -> String {
    match app.machine(host).map(|m| &m.conn_state) {
        Some(ConnectionState::Connected { features, .. })
            if !features.iter().any(|f| f == FEATURE_PLUGINS_V1) =>
        {
            format!("{host}: host does not support plugins_v1")
        }
        Some(ConnectionState::Connected { .. }) => app
            .plugin_state()
            .hosts
            .get(host)
            .filter(|state| {
                app.bridge().plugin_connection(host).as_ref() == Some(&state.connection)
            })
            .map(|state| &state.snapshot)
            .and_then(|snapshot| snapshot.as_ref().err())
            .cloned()
            .unwrap_or_else(|| "Loading plugins…".into()),
        _ => format!("{host}: host disconnected"),
    }
}

pub(crate) fn plugin_actions<H: PluginOverlayHost>(app: &H, filter: &str) -> Vec<ActionRow> {
    let context = plugin_context(app);
    let Some((connection, PluginStreamEvent::Snapshot { plugins, .. })) =
        plugin_snapshot(app, &context.host)
    else {
        return vec![];
    };
    let mut rows = Vec::new();
    let terminal_control = app.is_active_connected()
        && app
            .room()
            .and_then(RoomView::focused_tab)
            .is_some_and(|tab| {
                tab.channel.is_some() && tab.is_running() && tab.mode == ControlMode::Control
            });
    for plugin in plugins.iter().filter(|p| p.status == PluginStatus::Running) {
        let Some(rev) = plugin.action_rev else {
            continue;
        };
        for action in &plugin.actions {
            let (id, label, scope, default_shortcut, kind) = action_fields(action);
            let target = ActionTarget {
                plugin: plugin.name.clone(),
                id: id.to_owned(),
                scope,
                rev,
                context: context.clone(),
                connection: connection.clone(),
                view_gen: app.plugin_state().view_gen(),
            };
            if target.params(app.viewport_grid()).is_none() {
                continue;
            }
            let key = app
                .plugin_state()
                .overrides
                .get(&format!("{}.{}", plugin.name, id))
                .map_or(default_shortcut, |key| key.as_deref());
            let mut shortcut = key.map_or(Shortcut::None, |key| {
                parse_shortcut(key, cfg!(target_os = "macos"))
            });
            if terminal_control
                && matches!(&shortcut, Shortcut::Bound(_, key) if !key.modifiers.platform)
            {
                shortcut = Shortcut::Conflict;
            }
            let label = format!(
                "[{kind}] {} · {}",
                sanitize_display_text(&plugin.name, 80),
                sanitize_display_text(label, 120)
            );
            rows.push(ActionRow {
                target,
                label,
                shortcut,
            });
        }
    }
    let bindings: Vec<_> = rows
        .iter()
        .filter_map(|r| match &r.shortcut {
            Shortcut::Bound(_, key) => Some(key.clone()),
            _ => None,
        })
        .collect();
    let filter = filter.to_lowercase();
    rows.retain_mut(|row| {
        if let Shortcut::Bound(_, key) = &row.shortcut
            && bindings
                .iter()
                .filter(|other| same_chord(key, other))
                .count()
                > 1
        {
            row.shortcut = Shortcut::Conflict;
        }
        row.label.to_lowercase().contains(&filter) || row.target.id.contains(&filter)
    });
    rows
}

pub(crate) fn open_plugin_palette<H: PluginOverlayHost>(
    app: &mut H,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    if app.peek().is_some() || app.has_find() || app.has_paste() || app.is_pane_dragging() {
        return;
    }
    let focus = window.focused(cx);
    let owner = cx.weak_entity();
    let context = plugin_context(app);
    app.plugin_state_mut().observe(context);
    let rows = plugin_actions(app, "");
    app.set_palette(PluginPalette {
        input: cx.new(|_| PaletteInput {
            draft: PaletteDraft::default(),
            owner,
        }),
        selected: 0,
        return_focus_zone: focus,
        rows,
        scroll: ScrollHandle::new(),
    });
    app.root_focus().focus(window);
    cx.notify();
}

pub(crate) fn close_plugin_palette<H: PluginOverlayHost>(
    app: &mut H,
    window: &mut Window,
) -> Option<FocusHandle> {
    let Some(palette) = app.take_palette() else {
        return None;
    };
    restore_plugin_focus(palette.return_focus_zone.clone(), window);
    palette.return_focus_zone
}

pub(crate) fn plugin_palette_key<H: PluginOverlayHost>(
    app: &mut H,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    let Some(state) = app.active_palette_mut() else {
        return;
    };
    let key = &event.keystroke;
    let input = state.input.clone();
    if input.read(cx).draft.has_marked() {
        return;
    }
    let plain = key.modifiers == Modifiers::default();
    match key.key.as_str() {
        "escape" if plain && !event.is_held => {
            close_plugin_palette(app, window);
        }
        "enter" if plain && !event.is_held => {
            let target = state.rows.get(state.selected).map(|row| row.target.clone());
            if let Some(target) = target {
                let focus = close_plugin_palette(app, window);
                dispatch_plugin_action(app, target, focus);
            }
        }
        "up" | "down" if plain => {
            state.selected = if key.key == "up" {
                state.selected.saturating_sub(1)
            } else {
                (state.selected + 1).min(state.rows.len().saturating_sub(1))
            };
            state.scroll.scroll_to_item(state.selected);
        }
        "backspace" if plain => {
            input.update(cx, |input, _| input.draft.pop_char());
            state.selected = 0;
        }
        "v" if key.modifiers.platform || key.modifiers.control => {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                input.update(cx, |input, _| input.draft.paste(&text));
                state.selected = 0;
            }
        }
        _ if !key.modifiers.platform
            && !key.modifiers.control
            && !key.modifiers.alt
            && key
                .key_char
                .as_ref()
                .is_some_and(|s| !s.chars().any(char::is_control)) =>
        {
            return;
        }
        _ => {}
    }
    app.remember_plugin_key(key.key.clone());
    window.prevent_default();
    cx.stop_propagation();
    cx.notify();
}

pub(crate) fn plugin_shortcut<H: PluginOverlayHost>(
    app: &mut H,
    event: &KeyDownEvent,
    window: &Window,
    cx: &Context<H>,
) -> bool {
    let key = &event.keystroke;
    if !(key.modifiers.control || key.modifiers.platform)
        || event.is_held
        || app.has_overlay()
        || app.peek().is_some()
        || app.has_find()
        || app.has_paste()
        || app.is_pane_dragging()
        || !app.root_focus().is_focused(window)
        || app.terminal_has_marked_text(cx)
        || (!key.modifiers.platform && app.has_terminal_input_target(window))
    {
        return false;
    }
    let context = plugin_context(app);
    app.plugin_state_mut().observe(context);
    let Some(row) = plugin_actions(app, "").into_iter().find(
        |row| matches!(&row.shortcut, Shortcut::Bound(_, binding) if same_chord(key, binding)),
    ) else {
        return false;
    };
    dispatch_plugin_action(app, row.target, window.focused(cx));
    true
}

pub(crate) fn dispatch_plugin_action<H: PluginOverlayHost>(
    app: &mut H,
    target: ActionTarget,
    return_focus_zone: Option<FocusHandle>,
) {
    let context = plugin_context(app);
    app.plugin_state_mut().observe(context);
    if !plugin_action_is_current(app, &target) {
        return;
    }
    let Some(params) = target.params(app.viewport_grid()) else {
        return;
    };
    let call = PluginCall::Action {
        params,
        view: app.plugin_state().view_generation.clone(),
        expected_view: target.view_gen,
    };
    if let Some(req_id) =
        app.bridge()
            .plugin_call(&target.context.host, target.connection.clone(), call)
    {
        app.plugin_state_mut().request = Some(PendingAction {
            req_id,
            target,
            return_focus_zone,
        });
    }
}

pub(crate) fn plugin_action_is_current<H: PluginOverlayHost>(
    app: &H,
    target: &ActionTarget,
) -> bool {
    target.context == plugin_context(app)
        && target.view_gen == app.plugin_state().view_gen()
        && plugin_snapshot(app, &target.context.host).is_some_and(|(conn, snapshot)| {
            let PluginStreamEvent::Snapshot { plugins, .. } = snapshot;
            conn == &target.connection
                && plugins.iter().any(|p| {
                    p.name == target.plugin
                        && p.status == PluginStatus::Running
                        && p.action_rev == Some(target.rev)
                        && p.actions.iter().any(|a| action_fields(a).0 == target.id)
                })
        })
}

pub(crate) fn plugin_event<H: PluginOverlayHost>(
    app: &mut H,
    host: &str,
    connection: PluginConnection,
    req_id: u64,
    reply: Result<PluginReply, String>,
    bridge_generation: Option<u64>,
    inbox: &mut BridgeInbox,
) {
    observe_plugin_view(app);
    if app
        .plugin_state()
        .request
        .as_ref()
        .is_some_and(|req| req.req_id == req_id)
    {
        let request = app.plugin_state_mut().request.take().unwrap();
        if app.has_overlay()
            || app.has_find()
            || app.peek().is_some()
            || request.target.connection != connection
            || !plugin_action_is_current(app, &request.target)
        {
            return;
        }
        match reply {
            Ok(PluginReply::Action(PluginActionRunResult::Tui {
                room_id,
                tab,
                mode: PluginTuiMode::Overlay,
            })) => {
                let mut view = TabView::from_record(&tab, app.viewport_grid());
                if view.begin_attach() {
                    view.control.conn_id = app.connection_id(host);
                    view.attach_request = app.bridge().plugin_call(
                        host,
                        connection.clone(),
                        PluginCall::Attach {
                            tab: view.id.clone(),
                            grid: app.viewport_grid(),
                        },
                    );
                }
                app.set_peek(PeekState {
                    host: host.into(),
                    room: room_id,
                    tab: view,
                    claim: None,
                });
                app.plugin_state_mut().overlay = Some(PluginTuiOverlay {
                    connection,
                    action: request.target,
                    return_focus_zone: request.return_focus_zone,
                    confirm_terminate: false,
                    pending: None,
                    claim_req: None,
                });
                app.plugin_state_mut().return_focus = Some(Some(app.root_focus()));
            }
            Ok(PluginReply::Action(PluginActionRunResult::Tui {
                room_id,
                tab,
                mode: PluginTuiMode::Tab,
            })) => {
                select_plugin_tab(app, host, room_id, tab.id, connection, None);
            }
            Ok(PluginReply::Action(PluginActionRunResult::Rpc { result })) => {
                app.set_plugin_notice(sanitize_display_text(&result.to_string(), 240));
            }
            Err(err) => app.set_plugin_notice(sanitize_display_text(&err, 240)),
            _ => {}
        }
        return;
    }
    if matches!(reply, Ok(PluginReply::Detached)) {
        app.plugin_state_mut()
            .releasing
            .retain(|_, request| *request != req_id);
        if let Some(pending) = &mut app.plugin_state_mut().pending_tab
            && pending.detach_req == Some(req_id)
            && pending.connection == connection
        {
            pending.detach_req = None;
            resolve_plugin_tab(app);
            app.ensure_selected_attached();
        }
        return;
    }
    let current = app
        .plugin_state()
        .overlay
        .as_ref()
        .filter(|state| state.connection == connection)
        .zip(app.peek())
        .filter(|(_, peek)| peek.host == host);
    match reply {
        Ok(PluginReply::Attached(handle)) => {
            let accepted = current.is_some_and(|(_, peek)| {
                peek.tab.attach_request == Some(req_id)
                    && peek.tab.run_generation == handle.run_generation
                    && peek.tab.id == handle.tab_id
            });
            if accepted {
                let peek = app.peek_mut().unwrap();
                if peek.tab.early_bytes <= MAX_PENDING {
                    let stale = accept_tab_attach(Some(&mut peek.tab), &handle);
                    let mut early = std::mem::take(&mut peek.tab.early_frames);
                    peek.tab.reset_attach();
                    if stale.is_none() && peek.tab.vt.is_some() {
                        early.retain(|(channel, _)| *channel == handle.channel);
                        inbox.replay(host, bridge_generation, &handle.tab_id, early);
                        return;
                    }
                    peek.tab.channel = None;
                    peek.tab.attach_failed("Could not attach plugin TUI");
                } else {
                    peek.tab.attach_failed(
                        "Could not attach plugin TUI: initial terminal output is too large",
                    );
                }
            }
            app.bridge().plugin_call(
                host,
                connection,
                PluginCall::Detach {
                    tab: handle.tab_id,
                    channel: Some(handle.channel),
                    release: false,
                },
            );
        }
        result => {
            let Some((_, peek)) = current else { return };
            let attach = peek.tab.attach_request == Some(req_id);
            let state = app.plugin_state_mut().overlay.as_mut().unwrap();
            if attach {
                if let Err(err) = result {
                    app.peek_mut()
                        .unwrap()
                        .tab
                        .attach_failed(&sanitize_display_text(&err, 240));
                }
            } else if state.claim_req == Some(req_id) {
                let result = match result {
                    Ok(PluginReply::Claimed(epoch)) => Ok(epoch),
                    Err(error) => Err(error),
                    _ => return,
                };
                state.claim_req = None;
                if let Some(conn_id) = app.connection_id(host)
                    && let Some(error) = app
                        .peek_mut()
                        .unwrap()
                        .tab
                        .finish_control_claim(req_id, conn_id, result)
                {
                    app.set_plugin_notice(sanitize_display_text(&error, 240));
                }
            } else if state.pending == Some(req_id) {
                state.pending = None;
                match result {
                    Ok(PluginReply::Promoted(result)) => {
                        let detach = app
                            .take_peek()
                            .and_then(|peek| detach_plugin_peek(app, peek));
                        select_plugin_tab(
                            app,
                            host,
                            result.room_id,
                            result.tab.id,
                            connection,
                            detach,
                        );
                    }
                    Ok(PluginReply::Terminated) => {
                        app.close_peek(false);
                        app.plugin_state_mut().focus_after_termination = true;
                        app.ensure_selected_attached();
                    }
                    Err(err) => app.set_plugin_notice(sanitize_display_text(&err, 240)),
                    _ => {}
                }
            }
        }
    }
}

pub(crate) fn select_plugin_tab<H: PluginOverlayHost>(
    app: &mut H,
    host: &str,
    room_id: RoomId,
    tab: TabId,
    connection: PluginConnection,
    detach_req: Option<u64>,
) {
    let context = plugin_context(app);
    app.plugin_state_mut().observe(context);
    app.plugin_state_mut().pending_tab = Some(PendingPluginTab {
        key: RoomKey {
            host_id: host.into(),
            room_id,
        },
        tab,
        connection,
        detach_req,
    });
    resolve_plugin_tab(app);
    app.ensure_selected_attached();
}

pub(crate) fn hold_empty_view_for_plugin<H: PluginOverlayHost>(
    app: &H,
    host: &str,
    catalog: &Catalog,
) -> bool {
    if app.active_host_id() != host || app.active_room_id().is_some() {
        return false;
    }
    catalog.rooms.iter().filter(|room| room.visibility != RoomVisibility::Hidden)
        .flat_map(|room| &room.tabs).any(|tab| {
            app.plugin_state().pending_tab.as_ref().is_some_and(|p| p.key.host_id == host && p.tab == tab.id)
                || app.plugin_state().request.as_ref().is_some_and(|req| {
                    req.target.context.host == host
                        && req.target.scope == PluginActionScope::Host
                        && matches!(&tab.plugin_origin, Some(ddg_agents_proto::plugin::PluginTabOrigin::ActionTui {
                            plugin_name, action_id, mode: PluginTuiMode::Tab, ..
                        }) if plugin_name == &req.target.plugin && action_id == &req.target.id)
                })
        })
}

pub(crate) fn resolve_plugin_tab<H: PluginOverlayHost>(app: &mut H) {
    observe_plugin_view(app);
    let Some(pending) = app.plugin_state_mut().pending_tab.take() else {
        return;
    };
    if app
        .bridge()
        .plugin_connection(&pending.key.host_id)
        .as_ref()
        != Some(&pending.connection)
    {
        return;
    }
    if pending.detach_req.is_some() || !app.select_room_and_tab(&pending.key, &pending.tab) {
        app.plugin_state_mut().pending_tab = Some(pending);
    }
}

pub(crate) fn detach_plugin_peek<H: PluginOverlayHost>(
    app: &mut H,
    peek: PeekState,
) -> Option<u64> {
    let state = app.plugin_state_mut().overlay.take()?;
    app.plugin_state_mut().return_focus = Some(state.return_focus_zone);
    let channel = peek.tab.channel;
    let release = match peek.claim {
        None => Some(false),
        Some(claim) => claim.close(channel, true),
    };
    let (request, releasing) = if let Some(release) = release {
        (
            app.bridge().plugin_call(
                &peek.host,
                state.connection,
                PluginCall::Detach {
                    tab: peek.tab.id.clone(),
                    channel,
                    release,
                },
            ),
            release,
        )
    } else {
        (state.claim_req, true)
    };
    if releasing && let Some(request) = request {
        app.plugin_state_mut()
            .releasing
            .insert((peek.host, peek.tab.id), request);
    }
    request
}

pub(crate) fn restore_pending_plugin_focus<H: PluginOverlayHost>(app: &mut H, window: &mut Window) {
    if let Some(focus) = app.plugin_state_mut().return_focus.take() {
        restore_plugin_focus(focus, window);
        let terminated = std::mem::take(&mut app.plugin_state_mut().focus_after_termination);
        if (terminated || app.plugin_state().overlay.is_some())
            && app.root_focus().is_focused(window)
        {
            app.record_focus_control();
            app.advance_focus_control();
        }
    }
}

pub(crate) fn claim_plugin_focus<H: PluginOverlayHost>(
    app: &mut H,
    host: &str,
    id: &str,
) -> Option<u64> {
    let connection = app.plugin_state().overlay.as_ref()?.connection.clone();
    let claim = Arc::new(host_bridge::PeekClaim::default());
    let req = app.bridge().plugin_call(
        host,
        connection,
        PluginCall::Claim {
            tab: id.to_owned(),
            claim: claim.clone(),
        },
    )?;
    app.plugin_state_mut().overlay.as_mut()?.claim_req = Some(req);
    app.peek_mut()?.claim = Some(claim);
    Some(req)
}

pub(crate) fn plugin_terminal_input_allowed<H: PluginOverlayHost>(app: &H) -> bool {
    app.plugin_state().overlay.as_ref().is_none_or(|state| {
        !state.confirm_terminate
            && app.peek().is_some_and(|peek| {
                app.bridge().plugin_connection(&peek.host).as_ref() == Some(&state.connection)
                    && !app
                        .plugin_state()
                        .releasing
                        .contains_key(&(peek.host.clone(), peek.tab.id.clone()))
            })
    })
}

pub(crate) fn plugin_overlay_connection<H: PluginOverlayHost>(
    app: &H,
    host: &str,
    channel: u32,
) -> Option<PluginConnection> {
    (app.peek()
        .is_some_and(|peek| peek.host == host && peek.tab.channel == Some(channel)))
    .then(|| {
        app.plugin_state()
            .overlay
            .as_ref()
            .map(|s| s.connection.clone())
    })
    .flatten()
}

pub(crate) fn detach_plugin_overlay<H: PluginOverlayHost>(app: &mut H, window: &mut Window) {
    app.close_peek(false);
    restore_pending_plugin_focus(app, window);
    if app.root_focus().is_focused(window) {
        app.record_focus_control();
    }
    app.ensure_selected_attached();
    app.advance_focus_control();
}

pub(crate) fn end_plugin_overlay<H: PluginOverlayHost>(app: &mut H) {
    let Some((state, peek)) = app.plugin_state().overlay.as_ref().zip(app.peek()) else {
        return;
    };
    if state.confirm_terminate && state.pending.is_none() && peek.tab.is_running() {
        let host = peek.host.clone();
        let connection = state.connection.clone();
        let command = PluginCall::Terminate(PluginOverlayCloseParams {
            tab_id: peek.tab.id.clone(),
            expected_run_generation: peek.tab.run_generation,
        });
        app.plugin_state_mut()
            .overlay
            .as_mut()
            .unwrap()
            .confirm_terminate = false;
        let pending = app.bridge().plugin_call(&host, connection, command);
        app.plugin_state_mut().overlay.as_mut().unwrap().pending = pending;
    }
}

pub(crate) fn plugin_overlay_key<H: PluginOverlayHost>(
    app: &mut H,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<H>,
) -> bool {
    let Some((state, peek)) = app.plugin_state().overlay.as_ref().zip(app.peek()) else {
        return false;
    };
    let key = &event.keystroke;
    let m = key.modifiers;
    let plain = m == Modifiers::default();
    let terminate = primary_shift(key, cfg!(target_os = "macos")) && key.key == "w";
    let detach = (key.key == "escape"
        && m == Modifiers {
            shift: true,
            ..Default::default()
        })
        || (key.key == "]"
            && m == Modifiers {
                control: true,
                ..Default::default()
            });
    if detach
        || (!peek.tab.is_running() && plain && key.key == "escape" && !state.confirm_terminate)
    {
        if !event.is_held {
            detach_plugin_overlay(app, window);
        }
    } else if state.confirm_terminate {
        if !event.is_held && plain {
            match key.key.as_str() {
                "escape" => {
                    app.plugin_state_mut()
                        .overlay
                        .as_mut()
                        .unwrap()
                        .confirm_terminate = false
                }
                "enter" => end_plugin_overlay(app),
                _ => {}
            }
        }
    } else if terminate {
        if !event.is_held && peek.tab.is_running() && state.pending.is_none() {
            app.plugin_state_mut()
                .overlay
                .as_mut()
                .unwrap()
                .confirm_terminate = true;
        }
    } else {
        return false;
    }
    app.remember_plugin_key(key.key.clone());
    window.prevent_default();
    cx.stop_propagation();
    cx.notify();
    true
}

pub(crate) fn promote_plugin_overlay<H: PluginOverlayHost>(app: &mut H, room: &RoomId) {
    if app.active_room_id() != Some(room) {
        return;
    }
    if let Some((state, peek)) = app.plugin_state().overlay.as_ref().zip(app.peek())
        && state.pending.is_none()
        && state.claim_req.is_none()
        && !state.confirm_terminate
        && peek.host == app.active_host_id()
        && peek.tab.is_running()
    {
        let pending = app.bridge().plugin_call(
            &peek.host,
            state.connection.clone(),
            PluginCall::Promote(PluginOverlayPromoteParams {
                target_room_id: room.clone(),
                tab_id: peek.tab.id.clone(),
                expected_run_generation: peek.tab.run_generation,
            }),
        );
        app.plugin_state_mut().overlay.as_mut().unwrap().pending = pending;
    }
}

pub(crate) fn reset_plugin_settings<H: PluginOverlayHost>(app: &mut H) {
    app.plugin_state_mut().revoke = None;
    app.plugin_state_mut().settings_host = None;
}

pub(crate) fn send_plugin_admin<H: PluginOverlayHost>(
    app: &H,
    host: &str,
    connection: PluginConnection,
    shown: &PluginInfo,
    revoke: bool,
) {
    if !app.plugin_settings_active() {
        return;
    }
    if let Some((current, PluginStreamEvent::Snapshot { plugins, .. })) = plugin_snapshot(app, host)
        && current == &connection
        && plugins.contains(shown)
    {
        app.bridge()
            .plugin_admin(host, connection, shown.name.clone(), revoke);
    }
}
