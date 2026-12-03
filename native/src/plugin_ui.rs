use super::*;
use crate::host_bridge::PluginConnection;
use ddg_agents_proto::host::{
    FEATURE_PLUGINS_V1, PluginActionRunParams, PluginActionRunResult, PluginOverlayCloseParams,
    PluginOverlayPromoteParams, PluginOverlayPromoteResult, PluginStreamEvent,
};
use ddg_agents_proto::plugin::{
    PluginActionScope, PluginActionSpec, PluginBadge, PluginInfo, PluginStatus, PluginTuiMode,
};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) enum PluginCall {
    Action {
        params: PluginActionRunParams,
        view: Arc<AtomicU64>,
        expected_view: u64,
    },
    Terminate(PluginOverlayCloseParams),
    Promote(PluginOverlayPromoteParams),
    Attach {
        tab: TabId,
        grid: (u16, u16),
    },
    Claim {
        tab: TabId,
        claim: Arc<host_bridge::PeekClaim>,
    },
    Detach {
        tab: TabId,
        channel: Option<u32>,
        release: bool,
    },
    Input(u32, Vec<u8>),
    Resize(u32, u16, u16),
}

pub(super) enum PluginReply {
    Action(PluginActionRunResult),
    Terminated,
    Promoted(Box<PluginOverlayPromoteResult>),
    Attached(TabStreamHandle),
    Claimed(u64),
    Detached,
}

pub(super) struct PluginPalette {
    input: Entity<PaletteInput>,
    selected: usize,
    return_focus_zone: Option<FocusHandle>,
    rows: Vec<ActionRow>,
    scroll: ScrollHandle,
}

// ModalTextInput's platform owner is the rename modal. Share its editor
// state, but validate the palette entity before committing any platform edit.
struct PaletteInput {
    desktop: WeakEntity<Desktop>,
    draft: ModalTextInput,
}

impl PaletteInput {
    fn edit(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut ModalTextInput)) {
        let id = cx.entity_id();
        let _ = self.desktop.clone().update(cx, |desktop, cx| {
            if let Some(ActiveOverlay::PluginCommandPalette(state)) = &mut desktop.active_overlay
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

impl EntityInputHandler for PaletteInput {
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

pub(super) struct PluginTuiOverlay {
    pub connection: PluginConnection,
    return_focus_zone: Option<FocusHandle>,
    action: ActionTarget,
    pub confirm_terminate: bool,
    pub pending: Option<u64>,
    claim_req: Option<u64>,
}

pub(super) fn restore_plugin_focus(focus: Option<FocusHandle>, window: &mut Window) {
    if let Some(focus) = focus {
        focus.focus(window);
    } else {
        window.blur();
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ViewTarget {
    host: String,
    room: Option<RoomId>,
    tab: Option<(TabId, u64)>,
    peek: Option<(String, TabId, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActionTarget {
    context: ViewTarget,
    connection: PluginConnection,
    view_gen: u64,
    plugin: String,
    id: String,
    scope: PluginActionScope,
    rev: u64,
}

struct PendingPluginTab {
    key: RoomKey,
    tab: TabId,
    connection: PluginConnection,
    detach_req: Option<u64>,
}

struct PendingAction {
    req_id: u64,
    target: ActionTarget,
    return_focus_zone: Option<FocusHandle>,
}

#[derive(Clone)]
struct ActionRow {
    target: ActionTarget,
    label: String,
    shortcut: Shortcut,
}

#[derive(Clone)]
enum Shortcut {
    None,
    Bound(String, Keystroke),
    Conflict,
}

struct HostPlugins {
    connection: PluginConnection,
    last_rev: Option<u64>,
    snapshot: Result<Arc<PluginStreamEvent>, String>,
}

#[derive(Default)]
pub(super) struct PluginUi {
    hosts: HashMap<String, HostPlugins>,
    overrides: HashMap<String, Option<String>>,
    view: ViewTarget,
    view_generation: Arc<AtomicU64>,
    request: Option<PendingAction>,
    pending_tab: Option<PendingPluginTab>,
    pub(super) releasing: HashMap<(String, TabId), u64>,
    focus_after_termination: bool,
    settings_host: Option<String>,
    revoke: Option<(String, PluginConnection, PluginInfo)>,
    admin_notice: Option<(String, String)>,
    pub return_focus: Option<Option<FocusHandle>>,
}

impl PluginUi {
    pub(super) fn load() -> Self {
        let path =
            ddg_agents_os::paths::config_dir().map(|dir| dir.join("plugin-keybindings.json"));
        let overrides = path
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            overrides,
            ..Self::default()
        }
    }

    fn view_gen(&self) -> u64 {
        self.view_generation.load(Ordering::Acquire)
    }

    fn observe(&mut self, view: ViewTarget) {
        if self.view != view {
            self.view = view;
            self.view_generation.fetch_add(1, Ordering::Release);
            self.request = None;
            self.pending_tab = None;
        }
    }

    pub fn invalidate_host(&mut self, host: &str) {
        self.hosts.remove(host);
        self.releasing.retain(|(profile, _), _| profile != host);
        if self
            .admin_notice
            .as_ref()
            .is_some_and(|(profile, _)| profile == host)
        {
            self.admin_notice = None;
        }
        if self
            .pending_tab
            .as_ref()
            .is_some_and(|pending| pending.key.host_id == host)
        {
            self.pending_tab = None;
        }
        if self
            .request
            .as_ref()
            .is_some_and(|request| request.target.context.host == host)
        {
            self.request = None;
        }
    }

    pub fn admin_result(&mut self, host: &str, result: Result<(), String>) {
        self.admin_notice = Some((
            host.into(),
            result.map_or_else(
                |error| sanitize_display_text(&error, 240),
                |()| "Plugin settings updated".into(),
            ),
        ));
    }

    pub fn snapshot(
        &mut self,
        host: &str,
        connection: PluginConnection,
        next: Arc<PluginStreamEvent>,
    ) {
        let PluginStreamEvent::Snapshot {
            plugins_rev: next_rev,
            ..
        } = *next;
        if let Some(old) = self.hosts.get(host)
            && old.connection == connection
            && let Some(rev) = old.last_rev
            && (next_rev < rev || (next_rev == rev && old.snapshot.is_ok()))
        {
            return;
        }
        self.hosts.insert(
            host.into(),
            HostPlugins {
                connection,
                last_rev: Some(next_rev),
                snapshot: Ok(next),
            },
        );
    }

    pub fn unavailable(&mut self, host: &str, connection: PluginConnection, message: String) {
        let last_rev = self
            .hosts
            .get(host)
            .filter(|old| old.connection == connection)
            .and_then(|old| old.last_rev);
        self.hosts.insert(
            host.into(),
            HostPlugins {
                connection,
                last_rev,
                snapshot: Err(sanitize_display_text(&message, 300)),
            },
        );
    }
}

fn action_fields(
    action: &PluginActionSpec,
) -> (&str, &str, PluginActionScope, Option<&str>, &'static str) {
    match action {
        PluginActionSpec::Rpc {
            id,
            label,
            scope,
            default_shortcut,
            ..
        } => (id, label, *scope, default_shortcut.as_deref(), "RPC"),
        PluginActionSpec::Tui {
            id,
            label,
            scope,
            default_shortcut,
            mode,
            ..
        } => (
            id,
            label,
            *scope,
            default_shortcut.as_deref(),
            match mode {
                PluginTuiMode::Tab => "TUI·Tab",
                PluginTuiMode::Overlay => "TUI·Overlay",
            },
        ),
    }
}

fn primary_shift(key: &Keystroke, mac: bool) -> bool {
    nav_modifiers(key.modifiers, mac)
}

pub(super) fn palette_chord(key: &Keystroke, mac: bool) -> bool {
    primary_shift(key, mac) && key.key == "k"
}

fn parse_shortcut(raw: &str, mac: bool) -> Shortcut {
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

impl ActionTarget {
    fn params(&self, grid: (u16, u16)) -> Option<PluginActionRunParams> {
        let (room, tab) = match self.scope {
            PluginActionScope::Host => (None, None),
            PluginActionScope::Room => (Some(self.context.room.clone()?), None),
            PluginActionScope::Tab => (
                Some(self.context.room.clone()?),
                Some(self.context.tab.clone()?),
            ),
        };
        Some(PluginActionRunParams {
            plugin: self.plugin.clone(),
            action_id: self.id.clone(),
            expected_action_rev: self.rev,
            scope_room_id: room,
            scope_tab_id: tab.as_ref().map(|(id, _)| id.clone()),
            expected_tab_gen: tab.map(|(_, generation)| generation),
            cols: Some(grid.0),
            rows: Some(grid.1),
        })
    }
}

impl Desktop {
    fn plugin_context(&self) -> ViewTarget {
        let room = self.room();
        ViewTarget {
            host: self.active_host_id.clone(),
            room: room.map(|r| r.id.clone()),
            tab: room
                .and_then(RoomView::focused_tab)
                .filter(|t| !t.closing)
                .map(|tab| (tab.id.clone(), tab.run_generation)),
            peek: self.peek.as_ref().map(|peek| {
                (
                    peek.host.clone(),
                    peek.tab.id.clone(),
                    peek.tab.run_generation,
                )
            }),
        }
    }

    pub(super) fn observe_plugin_view(&mut self) {
        if self.plugins.request.is_some()
            || self.plugins.pending_tab.is_some()
            || matches!(
                self.active_overlay,
                Some(ActiveOverlay::PluginCommandPalette(_))
            )
        {
            self.plugins.observe(self.plugin_context());
        }
    }

    fn plugin_snapshot(&self, host: &str) -> Option<(&PluginConnection, &PluginStreamEvent)> {
        let state = self.plugins.hosts.get(host)?;
        if Some(&state.connection) != self.bridge.plugin_connection(host).as_ref() {
            return None;
        }
        Some((&state.connection, state.snapshot.as_ref().ok()?.as_ref()))
    }

    fn plugin_status(&self, host: &str) -> String {
        match self.machine(host).map(|m| &m.conn_state) {
            Some(ConnectionState::Connected { features, .. })
                if !features.iter().any(|f| f == FEATURE_PLUGINS_V1) =>
            {
                format!("{host}: host does not support plugins_v1")
            }
            Some(ConnectionState::Connected { .. }) => self
                .plugins
                .hosts
                .get(host)
                .filter(|state| {
                    self.bridge.plugin_connection(host).as_ref() == Some(&state.connection)
                })
                .map(|state| &state.snapshot)
                .and_then(|snapshot| snapshot.as_ref().err())
                .cloned()
                .unwrap_or_else(|| "Loading plugins…".into()),
            _ => format!("{host}: host disconnected"),
        }
    }

    fn plugin_actions(&self, filter: &str) -> Vec<ActionRow> {
        let context = self.plugin_context();
        let Some((connection, PluginStreamEvent::Snapshot { plugins, .. })) =
            self.plugin_snapshot(&context.host)
        else {
            return vec![];
        };
        let mut rows = Vec::new();
        let terminal_control = self.is_active_connected()
            && self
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
                    view_gen: self.plugins.view_gen(),
                };
                if target.params(self.viewport_grid).is_none() {
                    continue;
                }
                let key = self
                    .plugins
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

    pub(super) fn open_plugin_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.peek.is_some()
            || self.find.is_some()
            || self.pending_paste.is_some()
            || self.pane_drag.is_some()
        {
            return;
        }
        let focus = window.focused(cx);
        let desktop = cx.weak_entity();
        self.plugins.observe(self.plugin_context());
        let rows = self.plugin_actions("");
        self.active_overlay = Some(ActiveOverlay::PluginCommandPalette(PluginPalette {
            input: cx.new(|_| PaletteInput {
                draft: ModalTextInput::new(desktop.clone(), ""),
                desktop,
            }),
            selected: 0,
            return_focus_zone: focus,
            rows,
            scroll: ScrollHandle::new(),
        }));
        self.focus.focus(window);
        cx.notify();
    }

    pub(super) fn close_plugin_palette(&mut self, window: &mut Window) -> Option<FocusHandle> {
        let Some(ActiveOverlay::PluginCommandPalette(palette)) = self.active_overlay.take() else {
            return None;
        };
        restore_plugin_focus(palette.return_focus_zone.clone(), window);
        palette.return_focus_zone
    }

    pub(super) fn plugin_palette_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ActiveOverlay::PluginCommandPalette(state)) = self.active_overlay.as_mut() else {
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
                self.close_plugin_palette(window);
            }
            "enter" if plain && !event.is_held => {
                let target = state.rows.get(state.selected).map(|row| row.target.clone());
                if let Some(target) = target {
                    let focus = self.close_plugin_palette(window);
                    self.dispatch_plugin_action(target, focus);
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
        self.input_owner_repeat.insert(key.key.clone());
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn plugin_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        let key = &event.keystroke;
        if !(key.modifiers.control || key.modifiers.platform)
            || event.is_held
            || self.active_overlay.is_some()
            || self.peek.is_some()
            || self.find.is_some()
            || self.pending_paste.is_some()
            || self.pane_drag.is_some()
            || !self.focus.is_focused(window)
            || self
                .terminal_input
                .as_ref()
                .is_some_and(|input| !input.read(cx).marked.is_empty())
            || (!key.modifiers.platform && self.input_target(window).is_some())
        {
            return false;
        }
        self.plugins.observe(self.plugin_context());
        let Some(row) = self.plugin_actions("").into_iter().find(
            |row| matches!(&row.shortcut, Shortcut::Bound(_, binding) if same_chord(key, binding)),
        ) else {
            return false;
        };
        self.dispatch_plugin_action(row.target, window.focused(cx));
        true
    }

    fn dispatch_plugin_action(
        &mut self,
        target: ActionTarget,
        return_focus_zone: Option<FocusHandle>,
    ) {
        self.plugins.observe(self.plugin_context());
        if !self.plugin_action_is_current(&target) {
            return;
        }
        let Some(params) = target.params(self.viewport_grid) else {
            return;
        };
        let call = PluginCall::Action {
            params,
            view: self.plugins.view_generation.clone(),
            expected_view: target.view_gen,
        };
        if let Some(req_id) =
            self.bridge
                .plugin_call(&target.context.host, target.connection.clone(), call)
        {
            self.plugins.request = Some(PendingAction {
                req_id,
                target,
                return_focus_zone,
            });
        }
    }

    fn plugin_action_is_current(&self, target: &ActionTarget) -> bool {
        target.context == self.plugin_context()
            && target.view_gen == self.plugins.view_gen()
            && self
                .plugin_snapshot(&target.context.host)
                .is_some_and(|(conn, snapshot)| {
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

    pub(super) fn plugin_palette_view(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let Some(ActiveOverlay::PluginCommandPalette(state)) = self.active_overlay.as_ref() else {
            return None;
        };
        let input = state.input.clone();
        let draft = &input.read(cx).draft;
        let text = draft.value().to_owned();
        let marked = draft.marked.clone();
        let rows = self.plugin_actions(&text);
        let status = if self.plugin_snapshot(&self.active_host_id).is_none() {
            self.plugin_status(&self.active_host_id)
        } else if rows.is_empty() {
            "No matching actions".into()
        } else {
            String::new()
        };
        let Some(ActiveOverlay::PluginCommandPalette(state)) = self.active_overlay.as_mut() else {
            return None;
        };
        state.rows = rows;
        state.selected = state.selected.min(state.rows.len().saturating_sub(1));
        let focus = self.focus.clone();
        let content = div()
            .flex()
            .flex_col()
            .min_h_0()
            .gap_2()
            .child(
                div()
                    .relative()
                    .p_1()
                    .border_1()
                    .border_color(rgb(0x688ac1))
                    .rounded_sm()
                    .child(
                        div()
                            .flex()
                            .child(if text.is_empty() && marked.is_empty() {
                                "Filter plugin actions…".into()
                            } else {
                                text
                            })
                            .child(div().underline().child(marked))
                            .child("▏"),
                    )
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, cx| {
                                window.handle_input(
                                    &focus,
                                    ElementInputHandler::new(bounds, input),
                                    cx,
                                );
                            },
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
            .child(div().text_xs().child(format!(
                "Host: {} · Room: {} · Tab: {}",
                self.active_host_id,
                self.active_room_id.as_deref().unwrap_or("—"),
                self.plugins.view.tab.as_ref().map_or_else(
                    || "—".into(),
                    |(tab, generation)| format!("{tab} (gen {generation})")
                )
            )))
            .child(
                div()
                    .id("plugin-action-list")
                    .track_scroll(&state.scroll)
                    .overflow_y_scroll()
                    .max_h(px(self.ui_scale.px(270.)))
                    .children(state.rows.iter().enumerate().map(|(i, row)| {
                        let hint = match &row.shortcut {
                            Shortcut::None => "",
                            Shortcut::Bound(hint, _) => hint,
                            Shortcut::Conflict => "[충돌·팔레트]",
                        };
                        let target = row.target.clone();
                        Self::action_button(
                            cx,
                            ("plugin-action", i),
                            format!("{}  {hint}", row.label),
                            move |this, window, _| {
                                if matches!(
                                    this.active_overlay,
                                    Some(ActiveOverlay::PluginCommandPalette(_))
                                ) {
                                    let focus = this.close_plugin_palette(window);
                                    this.dispatch_plugin_action(target.clone(), focus);
                                }
                            },
                        )
                        .when(i == state.selected, |row| row.bg(rgb(0x30456b)))
                    })),
            )
            .when(!status.is_empty(), |d| d.child(status))
            .child(div().text_xs().child("↑↓ Navigate · Enter Run · Esc Close"));
        Some(self.overlay_panel("Plugin Commands", 500., content, cx))
    }

    pub(super) fn plugin_event(
        &mut self,
        host: &str,
        connection: PluginConnection,
        req_id: u64,
        reply: Result<PluginReply, String>,
        bridge_generation: Option<u64>,
        inbox: &mut BridgeInbox,
    ) {
        self.observe_plugin_view();
        if self
            .plugins
            .request
            .as_ref()
            .is_some_and(|req| req.req_id == req_id)
        {
            let request = self.plugins.request.take().unwrap();
            if self.active_overlay.is_some()
                || self.find.is_some()
                || self.peek.is_some()
                || request.target.connection != connection
                || !self.plugin_action_is_current(&request.target)
            {
                return;
            }
            match reply {
                Ok(PluginReply::Action(PluginActionRunResult::Tui {
                    room_id,
                    tab,
                    mode: PluginTuiMode::Overlay,
                })) => {
                    let mut view = TabView::from_record(&tab, self.viewport_grid);
                    if view.begin_attach() {
                        view.control.conn_id = self.connection_id(host);
                        view.attach_request = self.bridge.plugin_call(
                            host,
                            connection.clone(),
                            PluginCall::Attach {
                                tab: view.id.clone(),
                                grid: self.viewport_grid,
                            },
                        );
                    }
                    self.peek = Some(PeekState {
                        host: host.into(),
                        room: room_id,
                        tab: view,
                        claim: None,
                    });
                    self.plugin_tui_overlay = Some(PluginTuiOverlay {
                        connection,
                        action: request.target,
                        return_focus_zone: request.return_focus_zone,
                        confirm_terminate: false,
                        pending: None,
                        claim_req: None,
                    });
                    self.plugins.return_focus = Some(Some(self.focus.clone()));
                }
                Ok(PluginReply::Action(PluginActionRunResult::Tui {
                    room_id,
                    tab,
                    mode: PluginTuiMode::Tab,
                })) => {
                    self.select_plugin_tab(host, room_id, tab.id, connection, None);
                }
                Ok(PluginReply::Action(PluginActionRunResult::Rpc { result })) => {
                    self.notice = Some(sanitize_display_text(&result.to_string(), 240));
                }
                Err(err) => self.notice = Some(sanitize_display_text(&err, 240)),
                _ => {}
            }
            return;
        }
        if matches!(reply, Ok(PluginReply::Detached)) {
            self.plugins
                .releasing
                .retain(|_, request| *request != req_id);
            if let Some(pending) = &mut self.plugins.pending_tab
                && pending.detach_req == Some(req_id)
                && pending.connection == connection
            {
                pending.detach_req = None;
                self.resolve_plugin_tab();
                self.ensure_selected_attached();
            }
            return;
        }
        let current = self
            .plugin_tui_overlay
            .as_ref()
            .filter(|state| state.connection == connection)
            .zip(self.peek.as_ref())
            .filter(|(_, peek)| peek.host == host);
        match reply {
            Ok(PluginReply::Attached(handle)) => {
                let accepted = current.is_some_and(|(_, peek)| {
                    peek.tab.attach_request == Some(req_id)
                        && peek.tab.run_generation == handle.run_generation
                        && peek.tab.id == handle.tab_id
                });
                if accepted {
                    let peek = self.peek.as_mut().unwrap();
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
                self.bridge.plugin_call(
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
                let state = self.plugin_tui_overlay.as_mut().unwrap();
                if attach {
                    if let Err(err) = result {
                        self.peek
                            .as_mut()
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
                    if let Some(conn_id) = self.connection_id(host)
                        && let Some(error) = self.peek.as_mut().unwrap().tab.finish_control_claim(req_id, conn_id, result)
                    {
                        self.notice = Some(sanitize_display_text(&error, 240));
                    }
                } else if state.pending == Some(req_id) {
                    state.pending = None;
                    match result {
                        Ok(PluginReply::Promoted(result)) => {
                            let detach = self
                                .peek
                                .take()
                                .and_then(|peek| self.detach_plugin_peek(peek));
                            self.select_plugin_tab(
                                host,
                                result.room_id,
                                result.tab.id,
                                connection,
                                detach,
                            );
                        }
                        Ok(PluginReply::Terminated) => {
                            self.close_peek(false);
                            self.plugins.focus_after_termination = true;
                            self.ensure_selected_attached();
                        }
                        Err(err) => self.notice = Some(sanitize_display_text(&err, 240)),
                        _ => {}
                    }
                }
            }
        }
    }

    fn select_plugin_tab(
        &mut self,
        host: &str,
        room_id: RoomId,
        tab: TabId,
        connection: PluginConnection,
        detach_req: Option<u64>,
    ) {
        self.plugins.observe(self.plugin_context());
        self.plugins.pending_tab = Some(PendingPluginTab {
            key: RoomKey {
                host_id: host.into(),
                room_id,
            },
            tab,
            connection,
            detach_req,
        });
        self.resolve_plugin_tab();
        self.ensure_selected_attached();
    }

    pub(super) fn hold_empty_view_for_plugin(&self, host: &str, catalog: &Catalog) -> bool {
        if self.active_host_id != host || self.active_room_id.is_some() {
            return false;
        }
        catalog.rooms.iter().filter(|room| room.visibility != RoomVisibility::Hidden)
            .flat_map(|room| &room.tabs).any(|tab| {
                self.plugins.pending_tab.as_ref().is_some_and(|p| p.key.host_id == host && p.tab == tab.id)
                    || self.plugins.request.as_ref().is_some_and(|req| {
                        req.target.context.host == host
                            && req.target.scope == PluginActionScope::Host
                            && matches!(&tab.plugin_origin, Some(ddg_agents_proto::plugin::PluginTabOrigin::ActionTui {
                                plugin_name, action_id, mode: PluginTuiMode::Tab, ..
                            }) if plugin_name == &req.target.plugin && action_id == &req.target.id)
                    })
            })
    }

    pub(super) fn resolve_plugin_tab(&mut self) {
        self.observe_plugin_view();
        let Some(pending) = self.plugins.pending_tab.take() else {
            return;
        };
        if self.bridge.plugin_connection(&pending.key.host_id).as_ref() != Some(&pending.connection)
        {
            return;
        }
        if pending.detach_req.is_some() || !self.select_room_and_tab(&pending.key, &pending.tab) {
            self.plugins.pending_tab = Some(pending);
        }
    }

    pub(super) fn detach_plugin_peek(&mut self, peek: PeekState) -> Option<u64> {
        let state = self.plugin_tui_overlay.take()?;
        self.plugins.return_focus = Some(state.return_focus_zone);
        let channel = peek.tab.channel;
        let release = match peek.claim {
            None => Some(false),
            Some(claim) => claim.close(channel, true),
        };
        let (request, releasing) = if let Some(release) = release {
            (
                self.bridge.plugin_call(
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
            self.plugins
                .releasing
                .insert((peek.host, peek.tab.id), request);
        }
        request
    }

    pub(super) fn restore_pending_plugin_focus(&mut self, window: &mut Window) {
        if let Some(focus) = self.plugins.return_focus.take() {
            restore_plugin_focus(focus, window);
            let terminated = std::mem::take(&mut self.plugins.focus_after_termination);
            if (terminated || self.plugin_tui_overlay.is_some()) && self.focus.is_focused(window) {
                self.record_focus_control();
                self.advance_focus_control();
            }
        }
    }

    pub(super) fn claim_plugin_focus(&mut self, host: &str, id: &str) -> Option<u64> {
        let state = self.plugin_tui_overlay.as_mut()?;
        let claim = Arc::new(host_bridge::PeekClaim::default());
        let req = self.bridge.plugin_call(host, state.connection.clone(), PluginCall::Claim {
            tab: id.to_owned(), claim: claim.clone(),
        })?;
        state.claim_req = Some(req);
        self.peek.as_mut()?.claim = Some(claim);
        Some(req)
    }

    pub(super) fn plugin_terminal_input_allowed(&self) -> bool {
        self.plugin_tui_overlay.as_ref().is_none_or(|state| {
            !state.confirm_terminate
                && self.peek.as_ref().is_some_and(|peek| {
                    self.bridge.plugin_connection(&peek.host).as_ref() == Some(&state.connection)
                        && !self
                            .plugins
                            .releasing
                            .contains_key(&(peek.host.clone(), peek.tab.id.clone()))
                })
        })
    }

    pub(super) fn plugin_overlay_connection(
        &self,
        host: &str,
        channel: u32,
    ) -> Option<PluginConnection> {
        (self
            .peek
            .as_ref()
            .is_some_and(|peek| peek.host == host && peek.tab.channel == Some(channel)))
        .then(|| {
            self.plugin_tui_overlay
                .as_ref()
                .map(|s| s.connection.clone())
        })
        .flatten()
    }

    fn detach_plugin_overlay(&mut self, window: &mut Window) {
        self.close_peek(false);
        self.restore_pending_plugin_focus(window);
        if self.focus.is_focused(window) { self.record_focus_control(); }
        self.ensure_selected_attached();
        self.advance_focus_control();
    }

    fn end_plugin_overlay(&mut self) {
        let Some((state, peek)) = self.plugin_tui_overlay.as_mut().zip(self.peek.as_ref()) else {
            return;
        };
        if state.confirm_terminate && state.pending.is_none() && peek.tab.is_running() {
            state.confirm_terminate = false;
            state.pending = self.bridge.plugin_call(
                &peek.host,
                state.connection.clone(),
                PluginCall::Terminate(PluginOverlayCloseParams {
                    tab_id: peek.tab.id.clone(),
                    expected_run_generation: peek.tab.run_generation,
                }),
            );
        }
    }

    pub(super) fn plugin_overlay_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((state, peek)) = self.plugin_tui_overlay.as_mut().zip(self.peek.as_ref()) else {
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
                self.detach_plugin_overlay(window);
            }
        } else if state.confirm_terminate {
            if !event.is_held && plain {
                match key.key.as_str() {
                    "escape" => state.confirm_terminate = false,
                    "enter" => self.end_plugin_overlay(),
                    _ => {}
                }
            }
        } else if terminate {
            if !event.is_held && peek.tab.is_running() && state.pending.is_none() {
                state.confirm_terminate = true;
            }
        } else {
            return false;
        }
        self.input_owner_repeat.insert(key.key.clone());
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
        true
    }

    fn promote_plugin_overlay(&mut self, room: &RoomId) {
        if self.active_room_id.as_ref() != Some(room) {
            return;
        }
        if let Some((state, peek)) = self.plugin_tui_overlay.as_mut().zip(self.peek.as_ref())
            && state.pending.is_none()
            && state.claim_req.is_none()
            && !state.confirm_terminate
            && peek.host == self.active_host_id
            && peek.tab.is_running()
        {
            state.pending = self.bridge.plugin_call(
                &peek.host,
                state.connection.clone(),
                PluginCall::Promote(PluginOverlayPromoteParams {
                    target_room_id: room.clone(),
                    tab_id: peek.tab.id.clone(),
                    expected_run_generation: peek.tab.run_generation,
                }),
            );
        }
    }

    pub(super) fn plugin_overlay_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let (state, peek) = self.plugin_tui_overlay.as_ref().zip(self.peek.as_ref())?;
        let connected =
            self.bridge.plugin_connection(&peek.host).as_ref() == Some(&state.connection);
        let running = peek.tab.is_running();
        let status = if !connected {
            "Disconnected"
        } else if !running || peek.tab.channel.is_none() {
            &peek.tab.status
        } else if peek.tab.mode == ControlMode::Control {
            "Control"
        } else if state.claim_req.is_some() {
            "Taking control…"
        } else {
            "Read-only"
        };
        let title = format!(
            "Plugin TUI · {} · {} · {} · gen {}",
            state.action.plugin,
            peek.tab.display_title(72),
            peek.host,
            peek.tab.run_generation
        );
        let room = self
            .room()
            .filter(|r| peek.host == self.active_host_id && r.tabs.len() < MAX_TABS_PER_ROOM)
            .map(|r| r.id.clone());
        let actions = div()
            .flex()
            .items_center()
            .gap_1()
            .whitespace_nowrap();
        #[cfg(test)]
        let actions = Self::track_terminal_children(actions, "plugin-actions");
        let mut actions = actions.id("plugin-overlay-actions").overflow_x_scroll();
        if state.confirm_terminate {
            actions = actions
                .child("Terminate this TUI process?")
                .child(Self::action_button(
                    cx,
                    "plugin-terminate-cancel",
                    "Cancel (Esc)",
                    |this, _, _| {
                        if let Some(state) = &mut this.plugin_tui_overlay {
                            state.confirm_terminate = false;
                        }
                    },
                ))
                .child(Self::action_button(
                    cx,
                    "plugin-terminate-confirm",
                    "Terminate (Enter)",
                    |this, _, _| this.end_plugin_overlay(),
                ));
        } else {
            actions = actions.child(Self::action_button(
                cx,
                "plugin-overlay-detach",
                Self::terminal_action_label("Detach (⇧Esc)"),
                |this, window, _| this.detach_plugin_overlay(window),
            ));
            if connected && running && state.pending.is_none() {
                if let Some(room) = room.filter(|_| state.claim_req.is_none()) {
                    actions = actions.child(Self::action_button(
                        cx,
                        "plugin-overlay-promote",
                        "Open as Tab",
                        move |this, _, _| {
                            this.promote_plugin_overlay(&room);
                        },
                    ));
                }
                actions = actions.child(Self::action_button(
                    cx,
                    "plugin-overlay-terminate",
                    "Terminate (⇧W)",
                    |this, _, _| {
                        if let Some(state) = &mut this.plugin_tui_overlay {
                            state.confirm_terminate = true;
                        }
                    },
                ));
            } else if connected && !running {
                actions = actions.child(Self::action_button(
                    cx,
                    "plugin-overlay-rerun",
                    "Run Again",
                    |this, window, _| {
                        let Some(state) = this.plugin_tui_overlay.as_ref() else {
                            return;
                        };
                        let target = state.action.clone();
                        let focus = state.return_focus_zone.clone();
                        this.detach_plugin_overlay(window);
                        this.plugins.observe(this.plugin_context());
                        if let Some(row) = this.plugin_actions("").into_iter().find(|row| {
                            let row = &row.target;
                            row.connection == target.connection
                                && row.context == target.context
                                && row.plugin == target.plugin
                                && row.id == target.id
                                && row.rev == target.rev
                        }) {
                            this.dispatch_plugin_action(row.target, focus);
                        }
                    },
                ));
            }
        }
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .justify_center()
                .h(px(self.ui_scale.px(PEEK_BANNER_HEIGHT)))
                .px_1()
                .gap_1()
                .overflow_hidden()
                .bg(rgb(0x263343))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .text_xs()
                        .child(div().flex_1().min_w_0().truncate().child(title))
                        .child(status.to_owned()),
                )
                .child(actions),
        )
    }

    pub(super) fn reset_plugin_settings(&mut self) {
        self.plugins.revoke = None;
        self.plugins.settings_host = None;
    }

    pub(super) fn plugin_settings_view(&self, cx: &mut Context<Self>) -> Div {
        let host = self
            .plugins
            .settings_host
            .as_deref()
            .filter(|host| self.machine(host).is_some())
            .unwrap_or(&self.active_host_id);
        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child("Host:")
            .children(self.machines.iter().map(|m| {
                let id = m.profile.id.clone();
                let selected = id == host;
                Self::action_button(
                    cx,
                    stable_elem_id("plugin-settings-host", &[&id]),
                    m.profile.label.clone(),
                    move |this, _, _| {
                        this.plugins.settings_host = Some(id.clone());
                        this.plugins.revoke = None;
                    },
                )
                .when(selected, |el| el.bg(rgb(0x30456b)))
            }))
            .children(self.bridge.plugin_connection(host).map(|connection| {
                let host = host.to_owned();
                Self::action_button(
                    cx,
                    "plugin-settings-refresh",
                    "Refresh",
                    move |this, _, _| this.bridge.plugin_refresh(&host, connection.clone()),
                )
            }));
        let view = div()
            .flex()
            .flex_col()
            .min_h_0()
            .gap_2()
            .child(header)
            .children(
                self.plugins
                    .admin_notice
                    .as_ref()
                    .filter(|(profile, _)| profile == host)
                    .map(|(_, notice)| div().text_xs().child(notice.clone())),
            );
        let Some((connection, PluginStreamEvent::Snapshot { plugins, .. })) =
            self.plugin_snapshot(host)
        else {
            return view.child(self.plugin_status(host));
        };
        let local = self
            .machine(host)
            .is_some_and(|m| matches!(m.profile.transport, HostTransport::Local { .. }));
        let host = host.to_owned();
        let rows = plugins.iter().map(|info| {
            let status = format!("{:?}", info.status);
            let source = match &info.source {
                ddg_agents_proto::plugin::PluginSource::LocalLink { canonical_dir } => {
                    format!("link:{canonical_dir}")
                }
                ddg_agents_proto::plugin::PluginSource::Manual { dir } => format!("manual:{dir}"),
                ddg_agents_proto::plugin::PluginSource::ManualSnapshot {
                    package_tree_sha256,
                } => format!("snapshot:{package_tree_sha256}"),
                ddg_agents_proto::plugin::PluginSource::Release { repo, tag, .. } => {
                    format!("gh:{repo}@{tag}")
                }
            };
            let caps = info
                .capabilities
                .iter()
                .map(|c| format!("{c:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            let valid_name = ddg_agents_proto::plugin::is_valid_plugin_name(&info.name);
            let manageable = valid_name
                && local
                && !matches!(
                    info.status,
                    PluginStatus::Unapproved | PluginStatus::Revoked
                );
            let mut actions = div().flex().gap_1();
            if manageable {
                let confirming = self
                    .plugins
                    .revoke
                    .as_ref()
                    .is_some_and(|(h, c, p)| h == &host && c == connection && p == info);
                if confirming {
                    actions = actions
                        .child("Revoke trust?")
                        .child(Self::action_button(
                            cx,
                            stable_elem_id("plugin-revoke-cancel", &[&info.name]),
                            "Cancel",
                            |this, _, _| this.plugins.revoke = None,
                        ))
                        .child(Self::action_button(
                            cx,
                            stable_elem_id("plugin-revoke-confirm", &[&info.name]),
                            "Revoke",
                            |this, _, _| {
                                let Some((host, conn, shown)) = this.plugins.revoke.take() else {
                                    return;
                                };
                                this.send_plugin_admin(&host, conn, &shown, true);
                            },
                        ));
                } else {
                    let (reload_host, reload_conn, reload_info) =
                        (host.clone(), connection.clone(), info.clone());
                    let revoke_target = (host.clone(), connection.clone(), info.clone());
                    actions = actions
                        .child(Self::action_button(
                            cx,
                            stable_elem_id("plugin-settings-reload", &[&info.name]),
                            "Reload",
                            move |this, _, _| {
                                this.send_plugin_admin(
                                    &reload_host,
                                    reload_conn.clone(),
                                    &reload_info,
                                    false,
                                )
                            },
                        ))
                        .child(Self::action_button(
                            cx,
                            stable_elem_id("plugin-settings-revoke", &[&info.name]),
                            "Revoke",
                            move |this, _, _| this.plugins.revoke = Some(revoke_target.clone()),
                        ));
                }
            } else if valid_name {
                let command = if local && info.status == PluginStatus::Unapproved {
                    format!("ddg plugin trust {} -H={}", info.name, host)
                } else {
                    format!("ddg plugin inspect {} -H={}", info.name, host)
                };
                actions = actions.child(Self::action_button(
                    cx,
                    stable_elem_id("plugin-settings-copy", &[&info.name]),
                    "Copy CLI command",
                    move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(command.clone()))
                    },
                ));
            }
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_1()
                .rounded_sm()
                .bg(rgb(0x252a31))
                .child(div().child(format!(
                    "{} v{} · {status}",
                    sanitize_display_text(&info.name, 80),
                    sanitize_display_text(&info.version, 80)
                )))
                .child(div().text_xs().child(sanitize_display_text(&source, 220)))
                .child(div().text_xs().child(format!(
                    "Capabilities: {caps} · Methods: {} · Actions: {}",
                    info.methods.len(),
                    info.actions.len()
                )))
                .children(info.error.as_deref().map(|error| {
                    div()
                        .text_xs()
                        .text_color(rgb(0xe5a074))
                        .child(sanitize_display_text(error, 240))
                }))
                .child(actions)
        });
        view.child(div().id("plugin-settings-rows").flex().flex_col().min_h_0().gap_1().overflow_y_scroll()
            .when(plugins.is_empty(), |view| view.child("No plugins installed"))
            .children(rows))
            .child(div().text_xs().child(if local {
                "Install and approve plugins with ddg plugin install, link, or trust."
            } else {
                "Remote plugins are read-only here. Use the CLI to manage them."
            }))
            .child(div().text_xs().child("Local key overrides: plugin-keybindings.json maps plugin.action to a chord (or null), applied at app startup."))
    }

    fn send_plugin_admin(
        &self,
        host: &str,
        connection: PluginConnection,
        shown: &PluginInfo,
        revoke: bool,
    ) {
        if !self
            .settings_modal()
            .is_some_and(|m| m.tab == SettingsTab::Plugins)
        {
            return;
        }
        if let Some((current, PluginStreamEvent::Snapshot { plugins, .. })) =
            self.plugin_snapshot(host)
            && current == &connection
            && plugins.contains(shown)
        {
            self.bridge
                .plugin_admin(host, connection, shown.name.clone(), revoke);
        }
    }

    pub(super) fn plugin_badge_slot(&self, host: &str, room: &str, tab: &str) -> Option<Div> {
        let (_, PluginStreamEvent::Snapshot { badges, .. }) = self.plugin_snapshot(host)?;
        let rows: Vec<_> = badges
            .iter()
            .filter(|b| b.room_id == room && b.tab_id.as_deref().is_none_or(|id| id == tab))
            .filter_map(badge_label)
            .collect();
        if rows.is_empty() {
            return None;
        }
        let width = self.ui_scale.px(250.);
        Some(
            div()
                .debug_selector(|| "plugin-badge-slot".into())
                .flex()
                .items_center()
                .gap_1()
                .text_xs()
                .children(rows.iter().take(2).map(|(label, _)| {
                    div()
                        .debug_selector(|| "plugin-badge-label".into())
                        .max_w(px(self.ui_scale.px(95.)))
                        .truncate()
                        .child(label.clone())
                }))
                .when(rows.len() > 2, |slot| {
                    let detail = rows
                        .iter()
                        .skip(2)
                        .map(|(_, detail)| detail.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    slot.child(
                        div()
                            .id(stable_elem_id("plugin-more-badges", &[host, tab]))
                            .debug_selector(|| "plugin-badge-overflow".into())
                            .child(format!("+{}", rows.len() - 2))
                            .tooltip(move |_, cx| {
                                cx.new(|_| AgentTooltip(detail.clone(), width)).into()
                            }),
                    )
                }),
        )
    }
}

fn badge_label(badge: &PluginBadge) -> Option<(String, String)> {
    let icon = sanitize_display_text(&badge.icon, 24);
    let label = sanitize_display_text(&badge.label, 80);
    if icon.trim().is_empty() || label.trim().is_empty() {
        return None;
    }
    let label = format!("{icon} {label}");
    let detail = badge
        .detail
        .as_ref()
        .map(|d| sanitize_display_text(d, 160))
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| label.clone(), |detail| format!("{label}: {detail}"));
    Some((label, detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_bridge::TestPlugins;
    use crate::tests::{
        headless::{connected_terminals, desktop},
        tab_rec,
    };
    use core::prelude::v1::test;
    use gpui::{TestAppContext, VisualTestContext};

    fn rpc(scope: PluginActionScope, shortcut: Option<&str>) -> PluginActionSpec {
        PluginActionSpec::Rpc {
            id: "inspect".into(),
            label: "Review changes".into(),
            scope,
            default_shortcut: shortcut.map(str::to_owned),
            method: "ext.demo.inspect".into(),
            default_params: None,
        }
    }

    fn inventory(
        rev: u64,
        action: PluginActionSpec,
        badges: Vec<PluginBadge>,
    ) -> Arc<PluginStreamEvent> {
        Arc::new(PluginStreamEvent::Snapshot {
            plugins_rev: rev,
            plugins: vec![PluginInfo {
                name: "demo".into(),
                version: "2".into(),
                status: PluginStatus::Running,
                source: ddg_agents_proto::plugin::PluginSource::LocalLink {
                    canonical_dir: "/fixture".into(),
                },
                capabilities: vec![],
                methods: vec![],
                actions: vec![action],
                action_rev: Some(rev),
                error: None,
            }],
            badges,
        })
    }

    fn setup(cx: &mut TestAppContext) -> (Entity<Desktop>, &mut VisualTestContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                connected_terminals(d);
                d.window_active = true;
                d.bridge.test_plugins = Some(TestPlugins {
                    connection: Some(PluginConnection::fixture(0)),
                    ..Default::default()
                });
                d.plugins.overrides.clear();
                d.plugins.snapshot(
                    "local",
                    PluginConnection::fixture(0),
                    inventory(7, rpc(PluginActionScope::Tab, None), vec![]),
                );
                d.focus.focus(window);
                cx.notify();
            })
        });
        (view, cx)
    }

    #[test]
    fn ut08_conflicts_cover_global_modal_tab_peek_and_terminal_owners() {
        for (mac, primary) in [(true, "cmd"), (false, "ctrl")] {
            for key in [
                "p", "l", "a", "t", "n", "k", "w", "r", "u", "enter", "left", "up", "tab",
            ] {
                assert!(
                    matches!(
                        parse_shortcut(&format!("{primary}+shift+{key}"), mac),
                        Shortcut::Conflict
                    ),
                    "{key}"
                );
            }
            for key in [
                "enter",
                "escape",
                "shift+escape",
                "ctrl+]",
                "ctrl+c",
                "a",
                "n",
                "cmd+w",
                "ctrl+t",
            ] {
                assert!(
                    matches!(parse_shortcut(key, mac), Shortcut::Conflict),
                    "{key}"
                );
            }
            assert!(matches!(
                parse_shortcut(&format!("{primary}+shift+g"), mac),
                Shortcut::Bound(..)
            ));
            assert_eq!(
                matches!(
                    parse_shortcut(&format!("{primary}+g"), mac),
                    Shortcut::Bound(..)
                ),
                mac
            );
        }
    }

    #[gpui::test]
    fn ut08_palette_keyboard_filter_conflict_and_stale_ime(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        cx.simulate_keystrokes("secondary-shift-p");
        cx.update(|_, app| {
            assert!(matches!(
                view.read(app).active_overlay,
                Some(ActiveOverlay::AgentLauncher(_))
            ))
        });
        cx.simulate_keystrokes("escape");
        let previous_focus = cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.plugins.overrides.insert(
                    "demo.inspect".into(),
                    Some(if cfg!(target_os = "macos") {
                        "cmd+shift+p".into()
                    } else {
                        "ctrl+shift+p".into()
                    }),
                );
                let previous_focus = cx.focus_handle();
                previous_focus.focus(window);
                previous_focus
            })
        });
        // Route through the root event handler while a previous focus zone owns focus.
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.key(
                    &KeyDownEvent {
                        keystroke: Keystroke::parse("secondary-shift-k").unwrap(),
                        is_held: false,
                    },
                    window,
                    cx,
                );
            })
        });
        let input = cx.update(|_, app| {
            let Some(ActiveOverlay::PluginCommandPalette(palette)) = &view.read(app).active_overlay
            else {
                panic!("palette not open")
            };
            assert!(matches!(palette.rows[0].shortcut, Shortcut::Conflict));
            palette.input.clone()
        });
        cx.simulate_input("review");
        cx.update(|window, app| {
            assert_eq!(input.read(app).draft.value(), "review");
            input.update(app, |input, cx| {
                input.replace_and_mark_text_in_range(None, "한", None, window, cx)
            });
            assert_eq!(input.read(app).draft.marked, "한");
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            assert!(matches!(
                view.read(app).active_overlay,
                Some(ActiveOverlay::PluginCommandPalette(_))
            ));
            input.update(app, |input, cx| {
                input.replace_text_in_range(None, "글", window, cx)
            });
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| {
            assert!(previous_focus.is_focused(window));
            assert!(view.read(app).active_overlay.is_none());
            input.update(app, |input, cx| {
                input.replace_text_in_range(None, "stale", window, cx)
            });
            assert_eq!(input.read(app).draft.value(), "review글");
            assert!(
                view.read(app)
                    .bridge
                    .test_plugins
                    .as_ref()
                    .unwrap()
                    .requests
                    .borrow()
                    .is_empty()
            );
        });
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.open_tab_add_menu(window, cx);
                cx.notify();
            })
        });
        assert!(cx.debug_bounds("tab-add-plugins").is_some());
        cx.simulate_keystrokes("secondary-shift-k");
        cx.update(|_, app| {
            assert!(matches!(
                view.read(app).active_overlay,
                Some(ActiveOverlay::PluginCommandPalette(_))
            ))
        });
    }

    #[gpui::test]
    fn ut08_actions_target_cas_aba_replacement_and_connection(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        let mut inbox = HostBridge::new(&[]).take_inbox();
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.plugins.observe(d.plugin_context());
                let row = d.plugin_actions("").remove(0);
                let (tab, run) = row.target.context.tab.clone().unwrap();
                let room_id = row.target.context.room.clone().unwrap();
                let params = row.target.params((80, 24)).unwrap();
                assert_eq!(
                    (
                        params.scope_room_id,
                        params.scope_tab_id,
                        params.expected_tab_gen,
                        params.expected_action_rev
                    ),
                    (Some(room_id), Some(tab.clone()), Some(run), 7)
                );
                d.dispatch_plugin_action(row.target.clone(), window.focused(cx));
                let req = d.plugins.request.as_ref().unwrap().req_id;
                let other = d
                    .room()
                    .unwrap()
                    .tabs
                    .iter()
                    .find(|t| t.id != tab)
                    .unwrap()
                    .id
                    .clone();
                assert!(d.focus_pane(&other, window));
                assert!(d.focus_pane(&tab, window));
                d.notice = None;
                d.plugin_event(
                    "local",
                    PluginConnection::fixture(0),
                    req,
                    Ok(PluginReply::Action(PluginActionRunResult::Rpc {
                        result: serde_json::json!("stale"),
                    })),
                    None,
                    &mut inbox,
                );
                assert!(d.notice.is_none());
                d.dispatch_plugin_action(row.target, None);
                assert!(d.plugins.request.is_none());
                let before_restart = d.plugin_actions("").remove(0).target;
                d.room_mut()
                    .unwrap()
                    .focused_tab_mut()
                    .unwrap()
                    .run_generation += 1;
                d.dispatch_plugin_action(before_restart, None);
                assert!(d.plugins.request.is_none());

                let current = d.plugin_actions("").remove(0).target;
                d.plugins.snapshot(
                    "local",
                    PluginConnection::fixture(0),
                    inventory(8, rpc(PluginActionScope::Tab, None), vec![]),
                );
                d.dispatch_plugin_action(current, None);
                assert!(d.plugins.request.is_none());

                let current = d.plugin_actions("").remove(0).target;
                d.dispatch_plugin_action(current.clone(), None);
                let req = d.plugins.request.as_ref().unwrap().req_id;
                d.bridge.test_plugins.as_mut().unwrap().connection =
                    Some(PluginConnection::fixture(1));
                let stale = BridgeMessage::Host(
                    "local".into(),
                    None,
                    BridgeEvent::PluginReply(
                        current.connection,
                        req,
                        Ok(PluginReply::Action(PluginActionRunResult::Rpc {
                            result: serde_json::json!("old boot"),
                        })),
                    ),
                );
                assert!(!d.bridge.is_current(&stale));
                assert!(d.plugin_actions("").is_empty());
                d.plugins.invalidate_host("local");
                d.plugins.snapshot(
                    "local",
                    PluginConnection::fixture(1),
                    inventory(1, rpc(PluginActionScope::Tab, None), vec![]),
                );
                d.plugins.snapshot(
                    "local",
                    PluginConnection::fixture(1),
                    inventory(0, rpc(PluginActionScope::Tab, None), vec![]),
                );
                assert_eq!(d.plugin_actions("")[0].target.rev, 1);
            })
        });
    }

    #[gpui::test]
    fn ut08_host_scope_visits_actual_returned_tab_without_room_scope(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        let mut inbox = HostBridge::new(&[]).take_inbox();
        cx.update(|_, app| {
            view.update(app, |d, _| {
                let connection = PluginConnection::fixture(0);
                d.plugins.snapshot(
                    "local",
                    connection.clone(),
                    inventory(8, rpc(PluginActionScope::Host, None), vec![]),
                );
                d.plugins.observe(d.plugin_context());
                let action = d.plugin_actions("").remove(0).target;
                let params = action.params((80, 24)).unwrap();
                assert_eq!(
                    (
                        params.scope_room_id,
                        params.scope_tab_id,
                        params.expected_tab_gen
                    ),
                    (None, None, None)
                );
                d.dispatch_plugin_action(action, None);
                let req = d.plugins.request.as_ref().unwrap().req_id;
                let added = crate::tests::room_rec(91, vec![tab_rec(91, true)]);
                let tab = added.tabs[0].clone();
                d.plugin_event(
                    "local",
                    connection,
                    req,
                    Ok(PluginReply::Action(PluginActionRunResult::Tui {
                        room_id: added.id.clone(),
                        tab: Box::new(tab.clone()),
                        mode: PluginTuiMode::Tab,
                    })),
                    None,
                    &mut inbox,
                );
                assert!(d.plugins.pending_tab.is_some());
                let rooms = &mut d.machine_mut("local").unwrap().rooms;
                rooms.push(RoomView::from_record(
                    &added,
                    vec![TabView::from_record(&tab, (80, 24))],
                ));
                d.resolve_plugin_tab();
                assert_eq!(d.active_room_id.as_ref(), Some(&added.id));
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(tab.id.as_str()));
            })
        });
    }

    #[gpui::test]
    fn ut08_overlay_detach_never_terminates_or_writes_and_confirmation_is_explicit(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = setup(cx);
        let mut inbox = HostBridge::new(&[]).take_inbox();
        cx.update(|window, app| view.update(app, |d, cx| {
            let connection = PluginConnection::fixture(0);
            let focused = cx.focus_handle();
            let open = |d: &mut Desktop, inbox: &mut BridgeInbox| {
                d.plugins.observe(d.plugin_context());
                d.dispatch_plugin_action(d.plugin_actions("").remove(0).target, Some(focused.clone()));
                let req = d.plugins.request.as_ref().unwrap().req_id;
                let rec = tab_rec(5, true);
                d.plugin_event("local", connection.clone(), req,
                    Ok(PluginReply::Action(PluginActionRunResult::Tui {
                        room_id: "rm_bg_test".into(), tab: Box::new(rec.clone()), mode: PluginTuiMode::Overlay,
                    })), None, inbox);
                let attach = d.peek.as_ref().unwrap().tab.attach_request.unwrap();
                d.plugin_event("local", connection.clone(), attach, Ok(PluginReply::Attached(TabStreamHandle {
                    tab_id: rec.id, channel: 100, mode: ControlMode::Readonly, control_epoch: 1,
                    cols: 80, rows: 24, run_generation: rec.run_generation,
                })), None, inbox);

            };
            let press = |d: &mut Desktop, chord, window: &mut Window, cx: &mut Context<Desktop>| {
                d.key(&KeyDownEvent { keystroke: Keystroke::parse(chord).unwrap(), is_held: false }, window, cx);
            };
            let requests = |d: &Desktop| d.bridge.test_plugins.as_ref().unwrap().requests.take();

            let grant = |d: &mut Desktop, window: &mut Window, cx: &mut Context<Desktop>, inbox: &mut BridgeInbox, notification_first| {
                d.restore_pending_plugin_focus(window);
                let req = d.plugin_tui_overlay.as_ref().unwrap().claim_req.unwrap();
                assert_eq!(requests(d).into_iter().filter(|(_, call)| matches!(call, PluginCall::Claim { .. })).count(), 1);
                press(d, "x", window, cx);
                assert!(requests(d).is_empty());
                let tab = &d.peek.as_ref().unwrap().tab;
                let notice = || BridgeEvent::TabControlChanged {
                    tab_id: tab.id.clone(), pty_id: tab.pty_id().unwrap(), conn_id: 1,
                    mode: ControlMode::Control, control_epoch: Some(2),
                };
                let notice = notice();
                if notification_first {
                    d.handle_host_event("local", None, notice, inbox, cx);
                    assert!(d.control_target().is_none());
                }
                d.peek.as_ref().unwrap().claim.as_ref().unwrap().finish(Some(2));
                d.plugin_event("local", connection.clone(), req, Ok(PluginReply::Claimed(2)), None, inbox);
                assert!(d.control_target().is_some());
                if !notification_first {
                    let tab = &d.peek.as_ref().unwrap().tab;
                    d.handle_host_event("local", None, BridgeEvent::TabControlChanged {
                        tab_id: tab.id.clone(), pty_id: tab.pty_id().unwrap(), conn_id: 1,
                        mode: ControlMode::Control, control_epoch: Some(2),
                    }, inbox, cx);
                }
            };
            for (i, chord) in ["shift-escape", "ctrl-]"].into_iter().enumerate() {
                open(d, &mut inbox);
                grant(d, window, cx, &mut inbox, i == 0);
                press(d, "escape", window, cx);
                assert!(matches!(&requests(d)[..], [(_, PluginCall::Input(100, bytes))] if bytes == b"\x1b"));
                press(d, chord, window, cx);
                assert!(d.plugin_tui_overlay.is_none());
                assert!(focused.is_focused(window));
                let detached = requests(d);
                assert!(matches!(&detached[..], [(_, PluginCall::Detach { channel: Some(100), release: true, .. })]));
                d.plugin_event("local", connection.clone(), detached[0].0, Ok(PluginReply::Detached), None, &mut inbox);
            }
            open(d, &mut inbox);
            d.restore_pending_plugin_focus(window);
            requests(d);
            let late = d.peek.as_ref().unwrap().claim.as_ref().unwrap().clone();
            let late_req = d.plugin_tui_overlay.as_ref().unwrap().claim_req.unwrap();
            press(d, "shift-escape", window, cx);
            assert!(requests(d).is_empty());
            assert_eq!(late.test_closed(), Some((Some(100), true)));

            open(d, &mut inbox);
            d.restore_pending_plugin_focus(window);
            requests(d);
            assert!(d.plugin_tui_overlay.as_ref().unwrap().claim_req.is_none());
            assert!(d.control_target().is_none());
            d.plugin_event("local", connection.clone(), late_req, Ok(PluginReply::Detached), None, &mut inbox);
            d.advance_focus_control();
            grant(d, window, cx, &mut inbox, true);
            press(d, "secondary-w", window, cx);
            assert!(!d.plugin_tui_overlay.as_ref().unwrap().confirm_terminate);
            let plain_close = requests(d);
            if cfg!(target_os = "macos") {
                assert!(plain_close.is_empty());
            } else {
                assert!(matches!(&plain_close[..], [(_, PluginCall::Input(100, bytes))] if bytes == b"\x17"));
            }
            press(d, "secondary-shift-w", window, cx);
            assert!(d.plugin_tui_overlay.as_ref().unwrap().confirm_terminate);
            assert!(requests(d).is_empty());
            press(d, "escape", window, cx);
            assert!(!d.plugin_tui_overlay.as_ref().unwrap().confirm_terminate);
            assert!(requests(d).is_empty());
            press(d, "secondary-shift-w", window, cx);
            press(d, "enter", window, cx);
            assert!(matches!(&requests(d)[..], [(_, PluginCall::Terminate(params))] if params.expected_run_generation == d.peek.as_ref().unwrap().tab.run_generation));
            let req = d.plugin_tui_overlay.as_ref().unwrap().pending.unwrap();
            d.plugin_event("local", connection.clone(), req, Ok(PluginReply::Terminated), None, &mut inbox);
            assert!(d.plugin_tui_overlay.is_none());
            let detached = requests(d);
            d.plugin_event("local", connection.clone(), detached[0].0, Ok(PluginReply::Detached), None, &mut inbox);

            open(d, &mut inbox);
            grant(d, window, cx, &mut inbox, false);
            let target = d.active_room_id.clone().unwrap();
            let rec = tab_rec(5, true);
            d.promote_plugin_overlay(&target);
            let promoted_request = requests(d);
            assert!(matches!(&promoted_request[..], [(_, PluginCall::Promote(params))]
                if params.target_room_id == target && params.tab_id == rec.id && params.expected_run_generation == rec.run_generation));
            let room = d.room_mut().unwrap();
            room.layout.append_tab(rec.id.clone());
            room.tabs.push(TabView::from_record(&rec, (80, 24)));
            d.plugin_event("local", connection.clone(), promoted_request[0].0,
                Ok(PluginReply::Promoted(Box::new(PluginOverlayPromoteResult { room_id: target, tab: rec.clone() }))),
                None, &mut inbox);
            assert_ne!(d.room().unwrap().focused_tab_id(), Some(rec.id.as_str()));
            let detached_request = requests(d);
            assert!(matches!(&detached_request[..], [(_, PluginCall::Detach { channel: Some(100), release: true, .. })]));
            d.plugin_event("local", connection.clone(), detached_request[0].0, Ok(PluginReply::Detached), None, &mut inbox);
            assert_eq!(d.room().unwrap().focused_tab_id(), Some(rec.id.as_str()));

            open(d, &mut inbox);
            grant(d, window, cx, &mut inbox, false);
            let tab = &d.peek.as_ref().unwrap().tab;
            d.handle_host_event("local", None, BridgeEvent::TabControlChanged {
                tab_id: tab.id.clone(), pty_id: tab.pty_id().unwrap(), conn_id: 1,
                mode: ControlMode::Readonly, control_epoch: Some(3),
            }, &mut inbox, cx);
            assert!(requests(d).is_empty());
            cx.notify();
        }));
        Desktop::assert_terminal_actions(cx, "terminal-action-text:Detach (⇧Esc)");
        assert_eq!(TERMINAL_CHILD_COUNTS.with_borrow(|c| c["plugin-actions"]), 3);
        let body = cx.debug_bounds("terminal-body-ses_00000000000000000000000005").unwrap();
        cx.simulate_click(body.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            let requests = d.bridge.test_plugins.as_ref().unwrap().requests.take();
            assert!(matches!(&requests[..], [(_, PluginCall::Claim { tab, .. })] if tab == &tab_rec(5, true).id));
        });
    }

    #[gpui::test]
    fn ut08_badges_keep_builtin_status_and_bound_visible_labels(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                let target = d.plugin_context();
                let (tab, generation) = target.tab.unwrap();
                let room = target.room.unwrap();
                let badges: Vec<_> = (0..3)
                    .map(|i| PluginBadge {
                        plugin_name: "demo".into(),
                        key: format!("test{i}"),
                        room_id: room.clone(),
                        tab_id: Some(tab.clone()),
                        icon: "✓".into(),
                        label: format!("Check {i}"),
                        detail: Some("Details".into()),
                    })
                    .collect();
                assert_eq!(badge_label(&badges[0]).unwrap().0, "✓ Check 0");
                let bad = PluginBadge {
                    label: "\n".into(),
                    ..badges[0].clone()
                };
                assert!(badge_label(&bad).is_none());
                d.plugins.snapshot(
                    "local",
                    PluginConnection::fixture(0),
                    inventory(8, rpc(PluginActionScope::Tab, None), badges),
                );
                assert!(d.plugin_badge_slot("local", &room, &tab).is_some());
                let tab = d.find_tab_mut("local", &tab).unwrap();
                tab.activity = Some(TabActivity {
                    tab_id: tab.id.clone(),
                    run_generation: generation,
                    activity_seq: 1,
                    seen_seq: 0,
                    agent_status: Some(ddg_agents_proto::terminal::AgentStatus {
                        state: AgentState::Blocked,
                        kind: None,
                        progress: None,
                        app: None,
                        title: None,
                        msg: None,
                        records: vec![],
                        status_ms: 1,
                    }),
                    foreground: None,
                });
                cx.notify();
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("tab-built-in-status").is_some());
        assert!(cx.debug_bounds("plugin-badge-label").is_some());
        assert!(cx.debug_bounds("plugin-badge-overflow").is_some());
    }
}
