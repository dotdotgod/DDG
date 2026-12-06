use super::controller::{
    active_scope_available, open_worktree_modal, room_worktree_control, select_sidebar_scope,
    submit_worktree, toggle_worktrees, worktree_inventory, worktree_repo, worktree_room,
    worktree_status,
};
use super::{
    WorktreeHost,
    model::{
        MODES, RoomWorktreeControl, WorktreeAction, WorktreeConnection, WorktreeTicket, repo_error,
        visible_worktree_rows, worktree_label,
    },
};
use crate::{
    AgentTooltip, DISPLAY_TEXT_LIMIT, ICON_HOVER_GROUP, Icon, MachineView, RoomKey, RoomView,
    hover_icon, icon, icon_box, modal_input::ModalTextInput, stable_elem_id,
};
use ddg_agents_proto::{
    host::{
        MAX_TABS_PER_ROOM, RepoWorktreesResult, RepoWorktreesStatus, RoomRepoRecord, WorktreeInfo,
        WorktreeScope,
    },
    id::sanitize_display_text,
};
use gpui::{prelude::*, *};
pub(crate) struct WorktreeModal {
    pub(super) key: RoomKey,
    pub(super) connection: WorktreeConnection,
    pub(super) action: WorktreeAction,
    pub(super) inputs: Vec<Entity<ModalTextInput>>,
    pub(super) field: usize,
    pub(super) mode: usize,
    pub(super) pending: Option<WorktreeTicket>,
    pub(super) force: Option<u8>,
    pub(super) error: Option<String>,
}
pub(crate) fn room_worktree_action<H: WorktreeHost>(
    app: &H,
    key: &RoomKey,
    room: &RoomView,
    is_hovered: bool,
    cx: &mut Context<H>,
) -> Option<Stateful<Div>> {
    let parts = [&*key.host_id, &*key.room_id];
    let slot = || icon_box(px(app.ui_scale().px(17.)));
    match room_worktree_control(app, key, room) {
        RoomWorktreeControl::None => None,
        RoomWorktreeControl::Toggle => {
            let glyph = if app.worktree_state().expanded_rooms.contains(key) {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            };
            let key_click = key.clone();
            Some(
                slot()
                    .id(stable_elem_id("room-worktrees-chevron", &parts))
                    .debug_selector(|| format!("room-worktrees-chevron:{}:{}", parts[0], parts[1]))
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x505050)))
                    .tooltip(|_, cx| {
                        cx.new(|_| AgentTooltip("Toggle worktrees (F6, then ←/→)".into(), 252.))
                            .into()
                    })
                    .child(icon(glyph, app.ui_scale().px(10.), rgb(0xbcbcbc)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        toggle_worktrees(this, &key_click);
                        cx.notify();
                    })),
            )
        }
        RoomWorktreeControl::CreateOnHover => Some(
            slot()
                .id(stable_elem_id("room-worktrees-add", &parts))
                .when(is_hovered, |slot| {
                    let key_add = key.clone();
                    slot.debug_selector(|| format!("room-worktrees-add:{}:{}", parts[0], parts[1]))
                        .group(ICON_HOVER_GROUP)
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x505050)))
                        .tooltip(|_, cx| {
                            cx.new(|_| AgentTooltip("New Worktree…".into(), 180.))
                                .into()
                        })
                        .child(hover_icon(Icon::Plus, app.ui_scale().px(12.), 0x9a9a9a))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let Some(repo) = worktree_repo(this, &key_add).cloned() else {
                                return;
                            };
                            open_worktree_modal(
                                this,
                                key_add.clone(),
                                WorktreeAction::Create(repo),
                                window,
                                cx,
                            );
                            cx.notify();
                        }))
                }),
        ),
    }
}
pub(crate) fn worktree_icon_button<H: WorktreeHost>(
    app: &H,
    id: &'static str,
    glyph: Icon,
    tooltip: &'static str,
    cx: &mut Context<H>,
    action: impl Fn(&mut H, &mut Window, &mut Context<H>) + 'static,
) -> Stateful<Div> {
    icon_box(px(app.ui_scale().px(17.)))
        .id(id)
        .debug_selector(move || id.into())
        .group(ICON_HOVER_GROUP)
        .rounded_sm()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(0x262626)))
        .child(hover_icon(glyph, app.ui_scale().px(12.), 0x9a9a9a))
        .tooltip(move |_, cx| cx.new(|_| AgentTooltip(tooltip.into(), 180.)).into())
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            action(this, window, cx);
            cx.notify();
        }))
}
pub(crate) fn render_room_tree<H: WorktreeHost>(
    app: &H,
    machine: &MachineView,
    room: &RoomView,
    indented: bool,
    compact: bool,
    cx: &mut Context<H>,
) -> AnyElement {
    let host = &machine.profile.id;
    let key = RoomKey {
        host_id: host.clone(),
        room_id: room.id.clone(),
    };
    let row = app.render_room_row(host, room, indented, compact, cx);
    let Some(repo) = room.repo.as_ref() else {
        return row.into_any_element();
    };
    if !app.worktree_state().expanded_rooms.contains(&key) {
        return row.into_any_element();
    }
    let status = worktree_status(app, host);
    let online = status.is_none();
    let inventory = worktree_inventory(app, &key);
    let repo_status = inventory
        .and_then(|result| result.as_ref().ok())
        .and_then(Option::as_ref)
        .map(|repo| &repo.status);
    let header = div()
        .flex()
        .items_center()
        .gap_1()
        .child(
            app.sidebar_label("worktrees-header", "Worktrees")
                .flex_1()
                .min_w_0(),
        )
        .when(online, |header| {
            let key_create = key.clone();
            let create = repo.clone();
            let key_refresh = key.clone();
            header
                .child(worktree_icon_button(
                    app,
                    "new-worktree",
                    Icon::Plus,
                    "New Worktree…",
                    cx,
                    move |this, window, cx| {
                        open_worktree_modal(
                            this,
                            key_create.clone(),
                            WorktreeAction::Create(create.clone()),
                            window,
                            cx,
                        );
                    },
                ))
                .child(worktree_icon_button(
                    app,
                    "refresh-worktrees",
                    Icon::Refresh,
                    "Refresh worktrees",
                    cx,
                    move |this, _, _| {
                        this.worktree_state_mut().inventory.remove(&key_refresh);
                    },
                ))
        });
    div()
        .id(stable_elem_id("room-worktrees", &[host, &room.id]))
        .flex()
        .flex_col()
        .gap_1()
        .child(row)
        .child(
            div()
                .pl_2()
                .flex()
                .flex_col()
                .gap_1()
                .text_xs()
                .child(header)
                .children(status.map(worktree_badge))
                .when(
                    app.worktree_state().keyboard
                        && app
                            .worktree_state()
                            .context
                            .as_ref()
                            .is_some_and(|(active, _)| *active == key),
                    |d| d.child(worktree_badge("↑/↓ Select · ← Collapse · Esc Exit")),
                )
                .children(
                    repo_worktree_summary(inventory, online)
                        .as_deref()
                        .map(worktree_badge),
                )
                .children(
                    visible_worktree_rows(room, repo, repo_status).map(|(path, item)| {
                        render_worktree_row(app, &key, repo, path, item, online, cx)
                    }),
                ),
        )
        .into_any_element()
}
pub(crate) fn worktree_badge(message: &str) -> Div {
    let display = sanitize_display_text(message, 1024);
    let selector = display.clone();
    div()
        .debug_selector(move || format!("worktree-status:{selector}"))
        .text_xs()
        .text_color(rgb(0xe5c07b))
        .child(display)
}
pub(crate) fn repo_worktree_summary(
    inventory: Option<&Result<Option<RepoWorktreesResult>, String>>,
    online: bool,
) -> Option<String> {
    match inventory {
        Some(Ok(Some(RepoWorktreesResult {
            status: RepoWorktreesStatus::Error { code, message },
            ..
        }))) => Some(format!("{}: {message}", repo_error(*code))),
        Some(Err(message)) => Some(message.clone()),
        None if online => Some("Loading worktrees…".into()),
        _ => None,
    }
}
pub(crate) fn render_worktree_row<H: WorktreeHost>(
    app: &H,
    key: &RoomKey,
    repo: &RoomRepoRecord,
    path: &str,
    item: Option<&WorktreeInfo>,
    online: bool,
    cx: &mut Context<H>,
) -> Stateful<Div> {
    let scope = WorktreeScope {
        repo_id: repo.id.clone(),
        worktree_path: path.into(),
    };
    let active = app
        .worktree_state()
        .context
        .as_ref()
        .is_some_and(|(k, s)| *k == *key && s.as_ref() == Some(&scope));
    let label = worktree_label(path, item.and_then(|i| i.branch.as_deref()));
    let key_click = key.clone();
    let key_remove = key.clone();
    let repo = repo.clone();
    let display_path = sanitize_display_text(path, 1024);
    let badges: Vec<_> = match item {
        Some(item) => [
            (item.detached, "detached"),
            (item.locked.is_some(), "locked"),
            (item.prunable.is_some(), "prunable"),
            (item.bare, "bare"),
        ]
        .into_iter()
        .filter_map(|(show, label)| show.then_some(label))
        .collect(),
        None => vec!["saved tabs"],
    };
    let selector_path = path.to_owned();
    let remove_path = path.to_owned();
    div()
        .id(stable_elem_id("worktree", &[&repo.id, path]))
        .debug_selector(move || format!("worktree-{selector_path}"))
        .pl_1()
        .rounded_sm()
        .when(active, |d| d.bg(rgb(0x373737)))
        .hover(|d| d.bg(rgb(0x303030)))
        .cursor_pointer()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .child(sanitize_display_text(label, DISPLAY_TEXT_LIMIT)),
                )
                .children(item.filter(|_| online).cloned().map(|item| {
                    crate::widgets::action_button(
                        cx,
                        "remove-worktree",
                        "Remove…",
                        move |this, window, cx| {
                            open_worktree_modal(
                                this,
                                key_remove.clone(),
                                WorktreeAction::Remove(repo.clone(), item.clone()),
                                window,
                                cx,
                            );
                        },
                    )
                    .debug_selector(move || format!("remove-worktree-{remove_path}"))
                })),
        )
        .when(!badges.is_empty(), |d| {
            d.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(badges.into_iter().map(worktree_badge)),
            )
        })
        .tooltip(move |_, cx| cx.new(|_| AgentTooltip(display_path.clone(), 280.)).into())
        .on_click(cx.listener(move |this, _, window, cx| {
            this.worktree_state_mut().keyboard = false;
            select_sidebar_scope(this, &key_click, Some(scope.clone()), window, cx);
            cx.notify();
        }))
}
pub(crate) fn empty_scope_view<H: WorktreeHost>(app: &H, cx: &mut Context<H>) -> Div {
    let available = app.is_active_connected() && active_scope_available(app);
    let room = app.room().unwrap();
    let full = room.tabs.len() >= MAX_TABS_PER_ROOM;
    let scoped = room.repo.is_some();
    let label = match &room.active_scope {
        Some(scope) => format!(
            "No tabs in {}.",
            sanitize_display_text(&scope.worktree_path, 256)
        ),
        None if scoped => "No tabs in Room General.".into(),
        None => "No tabs in this room.".into(),
    };
    let selector = if scoped {
        "empty-worktree-scope"
    } else {
        "empty-room-tabs"
    };
    div()
        .debug_selector(move || selector.into())
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .child(label)
        .when(full, |d| {
            d.child(
                div()
                    .debug_selector(|| "scope-full".into())
                    .child(format!("Full ({MAX_TABS_PER_ROOM}/{MAX_TABS_PER_ROOM})")),
            )
        })
        .when(available && !full, |d| {
            d.child(
                crate::widgets::action_button(
                    cx,
                    "scope-empty-terminal",
                    "New Terminal",
                    |this, _, _| this.add_tab(),
                )
                .debug_selector(|| "scope-empty-terminal".into()),
            )
            .child(
                crate::widgets::action_button(
                    cx,
                    "scope-empty-agent",
                    "Start Default Agent",
                    |this, _, _| this.launch_default(0),
                )
                .debug_selector(|| "scope-empty-agent".into()),
            )
        })
}
pub(crate) fn worktree_modal_view<H: WorktreeHost>(
    app: &H,
    cx: &mut Context<H>,
) -> Option<impl IntoElement> {
    let Some(modal) = app.worktree_modal() else {
        return None;
    };
    let host = app.machine(&modal.key.host_id)?;
    let room = worktree_room(app, &modal.key)?;
    let pending = modal.pending.is_some();
    let (title, detail) = match &modal.action {
        WorktreeAction::Create(repo) => (
            "New Worktree",
            format!("{} ({})", repo.label, repo.common_dir),
        ),
        WorktreeAction::Remove(repo, item) => {
            let active_sessions = host
                .rooms
                .iter()
                .flat_map(|room| &room.tabs)
                .filter(|tab| {
                    tab.is_running()
                        && tab.worktree_scope.as_ref().is_some_and(|scope| {
                            scope.repo_id == repo.id && scope.worktree_path == item.path
                        })
                })
                .count();
            let lock = item.locked.as_ref().map_or(String::new(), |reason| {
                format!(
                    "\nLocked: {}",
                    if reason.is_empty() {
                        "no reason given"
                    } else {
                        reason
                    }
                )
            });
            (
                "Remove Worktree",
                format!(
                    "{} ({})\n{}\n{active_sessions} active scoped session(s); sessions will not be stopped.\nDirty or untracked files may be present; Git checks them on removal.{lock}",
                    repo.label, repo.common_dir, item.path
                ),
            )
        }
    };
    let fields: &[&str] = match &modal.action {
        WorktreeAction::Create(_) => match modal.mode {
            0 => &[
                "Worktree absolute path",
                "New branch name",
                "Start ref (optional)",
            ],
            1 => &["Worktree absolute path", "Existing branch name"],
            _ => &["Worktree absolute path", "Target ref"],
        },
        _ => &[],
    };
    let submit = if pending {
        "Working…"
    } else if modal.force.is_some() {
        "Force Remove"
    } else {
        title
    };
    let content = div().id("worktree-form").debug_selector(|| "worktree-form".into()).overflow_y_scroll()
        .min_h_0().flex().flex_col().gap_2()
        .child(div().text_xs().child(format!("Machine: {} ({}) · Room: {}", host.profile.label, modal.key.host_id, room.label())))
        .children(detail.lines().map(|s| div().child(sanitize_display_text(s, 1024))))
        .when(matches!(modal.action, WorktreeAction::Create(_)), |d| d.child(div().text_xs().text_color(rgb(0xbcbcbc))
            .child("Alt+←/→ Change mode · Tab Next field"))
            .child(div().flex().flex_wrap().gap_1()
            .children(MODES.into_iter().enumerate().map(|(mode, name)| {
                crate::widgets::action_button(cx, ("worktree-create-mode", mode), name, move |this, _, _| {
                    if let Some(modal) = this.worktree_modal_mut() && modal.pending.is_none() {
                        modal.mode = mode;
                        modal.field = 0;
                    }
                }).when(mode == modal.mode, |d| d.bg(rgb(0x394354)))
            }))))
        .children(fields.iter().enumerate().map(|(index, label)| {
            let input = modal.inputs[index].clone();
            let draft = input.read(cx);
            let text = draft.value().to_owned();
            let marked = draft.marked.clone();
            let focus = app.root_focus();
            let active = !pending && index == modal.field;
            div().child(div().text_xs().child(*label)).child(
                div().id(("worktree-input", index)).debug_selector(move || format!("worktree-input-{index}"))
                    .relative().px_1().py_1().rounded_sm().border_1()
                    .border_color(rgb(if active { 0x80a8ff } else { 0x505050 }))
                    .overflow_hidden().whitespace_nowrap().cursor_text()
                    .child(div().flex().child(text).child(div().underline().child(marked)).when(active, |d| d.child("▏")))
                    .when(active, |d| d.child(canvas(|_, _, _| (), move |bounds, _, window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, input), cx);
                    }).absolute().size_full().top_0().left_0()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(modal) = this.worktree_modal_mut() && modal.pending.is_none() {
                            modal.field = index;
                            this.root_focus().focus(window);
                            cx.notify();
                        }
                    })),
            )
        }))
        .when(pending, |d| d.child(worktree_badge("Dismissing this window will not cancel the host action.")))
        .children(modal.error.as_deref().map(|err| div().debug_selector(|| "worktree-error".into())
            .children(err.lines().map(worktree_badge))))
        .when(modal.force.is_some(), |d| d.child(worktree_badge(if cfg!(target_os = "macos") {
            "Force can discard local changes or remove a locked worktree. Confirm with Force Remove or ⌘⇧Enter."
        } else {
            "Force can discard local changes or remove a locked worktree. Confirm with Force Remove or Ctrl+Shift+Enter."
        })))
        .child(div().flex().justify_end().gap_2()
            .child(crate::widgets::action_button(cx, "cancel-worktree", if pending { "Dismiss" } else { "Cancel" }, |this, _, _| this.clear_overlay()))
            .child(crate::widgets::action_button_with_style(cx, "submit-worktree", submit, !pending,
                |b| crate::widgets::primary_action(b, !pending), |this, _, cx| submit_worktree(this, cx))
                .debug_selector(|| "submit-worktree".into())));
    Some(deferred(app.overlay_panel(
        title,
        430.,
        content.into_any_element(),
        cx,
    )))
}
