use super::view::WorktreeModal;
use super::{
    WorktreeHost,
    model::{
        Inventory, RoomWorktreeControl, WorktreeAction, WorktreeCommand, WorktreeReply,
        WorktreeTicket, is_absolute_host_path, next_force, repo_error, visible_worktree_rows,
    },
};
use crate::{MachineView, RoomKey, RoomView, layout::TabDrag};
use ddg_agents_proto::{
    host::{
        RepoWorktreesResult, RepoWorktreesStatus, RoomRepoRecord, WorktreeBranchMode,
        WorktreeCreateParams, WorktreeListParams, WorktreeRemoveParams, WorktreeScope,
    },
    rpc::RpcError,
};
use gpui::{Context, EntityId, KeyDownEvent, Window};
pub(crate) fn worktree_room<'a, H: WorktreeHost>(
    app: &'a H,
    key: &RoomKey,
) -> Option<&'a RoomView> {
    app.machine(&key.host_id)
        .filter(|m| m.has_live_catalog())?
        .rooms
        .iter()
        .find(|room| room.id == key.room_id)
}
pub(crate) fn worktree_repo<'a, H: WorktreeHost>(
    app: &'a H,
    key: &RoomKey,
) -> Option<&'a RoomRepoRecord> {
    worktree_room(app, key)?.repo.as_ref()
}
pub(crate) fn worktree_status<H: WorktreeHost>(app: &H, host: &str) -> Option<&'static str> {
    if !app.machine(host).is_some_and(MachineView::has_live_catalog)
        || app.worktree_connection(host).is_none()
    {
        Some("offline")
    } else {
        None
    }
}
pub(crate) fn active_scope_available<H: WorktreeHost>(app: &H) -> bool {
    app.room().is_none_or(|r| r.active_scope.is_none())
        || worktree_status(app, app.active_host_id()).is_none()
}
pub(crate) fn sync_worktree_context<H: WorktreeHost>(app: &mut H) {
    let context = app
        .room()
        .filter(|_| app.is_active_connected())
        .map(|room| {
            (
                RoomKey {
                    host_id: app.active_host_id().to_owned(),
                    room_id: room.id.clone(),
                },
                room.active_scope.clone(),
            )
        });
    if let Some(effect) = app.worktree_state_mut().update_context(context) {
        app.invalidate_tab_drag();
        app.dismiss_scope_overlay(effect.changed_room);
    }
    if let Some(modal) = app.worktree_modal() {
        let connected = worktree_status(app, &modal.key.host_id).is_none()
            && app.worktree_connection(&modal.key.host_id).as_ref() == Some(&modal.connection);
        let target_exists =
            worktree_repo(app, &modal.key).is_some_and(|current| match &modal.action {
                WorktreeAction::Create(repo) | WorktreeAction::Remove(repo, _) => {
                    current.id == repo.id
                }
            });
        if !connected || !target_exists {
            if modal.pending.is_some() {
                app.set_worktree_notice("Stopped waiting for the Git action. Refresh worktrees to check the outcome before retrying.".into());
            }
            app.clear_overlay();
        }
    }
}
pub(crate) fn ticket<H: WorktreeHost>(app: &mut H, key: RoomKey) -> Option<WorktreeTicket> {
    worktree_room(app, &key)?;
    let connection = app.worktree_connection(&key.host_id)?;
    Some(app.worktree_state_mut().issue_ticket(key, connection))
}
pub(crate) fn sync_worktree_inventory<H: WorktreeHost>(app: &mut H) {
    let mut inventory = std::mem::take(&mut app.worktree_state_mut().inventory);
    inventory.retain(|key, entry| {
        app.worktree_connection(&key.host_id).as_ref() == Some(&entry.ticket.connection)
            && worktree_repo(app, key).is_some_and(|repo| repo.id == entry.repo_id)
    });
    app.worktree_state_mut().inventory = inventory;

    let mut expanded = std::mem::take(&mut app.worktree_state_mut().expanded_rooms);
    expanded.retain(|key| {
        let Some(room) = worktree_room(app, key) else {
            return false;
        };
        let Some(repo) = room.repo.as_ref() else {
            return false;
        };
        !is_confirmed_empty_worktrees(app, key, room)
            && (worktree_status(app, &key.host_id).is_none()
                || visible_worktree_rows(room, repo, None).next().is_some())
    });
    app.worktree_state_mut().expanded_rooms = expanded;

    let grouped = app.show_machine_sections();
    let mut eligible = Vec::new();
    for machine in app.machines() {
        let host = &machine.profile.id;
        if grouped && machine.collapsed || worktree_status(app, host).is_some() {
            continue;
        }
        for room in machine.rooms.iter().filter(|room| room.is_selectable()) {
            let Some(repo) = room.repo.as_ref() else {
                continue;
            };
            let key = RoomKey {
                host_id: host.clone(),
                room_id: room.id.clone(),
            };
            if app.worktree_state().inventory.contains_key(&key)
                || matches!(app.worktree_modal(), Some(modal) if modal.key == key && modal.pending.is_some())
            {
                continue;
            }
            eligible.push((key, repo.id.clone()));
        }
    }
    for (key, repo_id) in eligible {
        if let Some(ticket) = ticket(app, key.clone()) {
            let command = WorktreeCommand::List(WorktreeListParams {
                room_id: key.room_id.clone(),
            });
            app.request_worktree(ticket.clone(), command);
            app.worktree_state_mut().inventory.insert(
                key,
                Inventory {
                    ticket,
                    repo_id,
                    result: None,
                },
            );
        }
    }
}
pub(crate) fn start_scoped_tab<H: WorktreeHost>(app: &mut H, command: WorktreeCommand) {
    sync_worktree_context(app);
    let Some((key, _)) = app.worktree_state_mut().context.clone() else {
        return;
    };
    if let Some(ticket) = ticket(app, key) {
        app.worktree_state_mut().pending_tab = None;
        app.worktree_state_mut().tab_request = Some(ticket.clone());
        app.request_worktree(ticket, command);
    } else {
        app.set_worktree_notice("Not connected to this machine.".into());
    }
}
pub(crate) fn finish_scoped_tab_selection<H: WorktreeHost>(app: &mut H) {
    let Some((ticket, id)) = &app.worktree_state().pending_tab else {
        return;
    };
    if app.worktree_connection(&ticket.key.host_id).as_ref() != Some(&ticket.connection) {
        app.worktree_state_mut().pending_tab = None;
        return;
    }
    let id = id.clone();
    if app
        .room_mut()
        .is_some_and(|room| room.select_tab_in_scope(&id))
    {
        app.worktree_state_mut().pending_tab = None;
        app.record_focus_control();
        app.ensure_selected_attached();
    }
}
pub(crate) fn apply_worktree_reply<H: WorktreeHost>(
    app: &mut H,
    ticket: WorktreeTicket,
    result: Result<WorktreeReply, RpcError>,
    _cx: &mut Context<H>,
) -> bool {
    if !app
        .machine(&ticket.key.host_id)
        .is_some_and(MachineView::has_live_catalog)
        || app.worktree_connection(&ticket.key.host_id).as_ref() != Some(&ticket.connection)
    {
        return false;
    }
    if app.worktree_state_mut().tab_request.as_ref() == Some(&ticket) {
        app.worktree_state_mut().tab_request = None;
        match result {
            Ok(WorktreeReply::Tab(id)) => {
                app.worktree_state_mut().pending_tab = Some((ticket, id));
                finish_scoped_tab_selection(app);
            }
            Err(error) => app.set_worktree_notice(error.message),
            _ => unreachable!("tab request returned a non-tab response"),
        }
        return true;
    }
    if let Some(entry) = app
        .worktree_state()
        .inventory
        .get(&ticket.key)
        .filter(|entry| entry.ticket == ticket && entry.result.is_none())
    {
        if !worktree_repo(app, &ticket.key).is_some_and(|repo| repo.id == entry.repo_id) {
            return false;
        }
        let result = match result {
            Ok(WorktreeReply::List(result)) => match result.repo {
                Some(repo) if repo.repo_id == entry.repo_id => Ok(Some(repo)),
                _ => Err("Host did not return inventory for this repository.".into()),
            },
            Err(error) => Err(error.message),
            _ => unreachable!("inventory request returned a non-list response"),
        };
        let active_room = app
            .worktree_state_mut()
            .context
            .as_ref()
            .is_some_and(|(key, _)| *key == ticket.key);
        let removed_scope = active_room && app.room().is_some_and(|room| room.active_scope.as_ref().is_some_and(|scope| {
            !room.tabs.iter().any(|tab| tab.worktree_scope.as_ref() == Some(scope))
                && result.as_ref().ok().and_then(Option::as_ref).is_some_and(|repo| {
                    repo.repo_id == scope.repo_id
                        && matches!(&repo.status, RepoWorktreesStatus::Ok { items } if !items.iter().any(|w| w.path == scope.worktree_path))
                })
        }));
        app.worktree_state_mut()
            .inventory
            .get_mut(&ticket.key)
            .unwrap()
            .result = Some(result);
        if removed_scope {
            app.room_mut().unwrap().select_scope(None);
            sync_worktree_context(app);
            app.ensure_selected_attached();
        }
        if worktree_room(app, &ticket.key)
            .is_some_and(|room| is_confirmed_empty_worktrees(app, &ticket.key, room))
        {
            app.worktree_state_mut().expanded_rooms.remove(&ticket.key);
        }
        return true;
    }
    if let Some(modal) = app.worktree_modal_mut()
        && modal.pending.as_ref() == Some(&ticket)
    {
        modal.pending = None;
        match result {
            Err(error) => {
                if let WorktreeAction::Remove(_, item) = &modal.action {
                    modal.force = next_force(&error, &item.path, modal.force.unwrap_or(0));
                }
                modal.error = Some(error.message);
            }
            Ok(reply) => {
                let status = |repo: &RepoWorktreesResult| match &repo.status {
                    RepoWorktreesStatus::Ok { .. } => String::new(),
                    RepoWorktreesStatus::Error { code, message } => format!(
                        " Inventory refresh failed ({}): {message}",
                        repo_error(*code)
                    ),
                };
                let notice = match reply {
                    WorktreeReply::Created(result) => {
                        app.worktree_state_mut()
                            .expanded_rooms
                            .insert(ticket.key.clone());
                        format!(
                            "Created {}.{}",
                            result.worktree.path,
                            status(&result.repo_worktrees)
                        )
                    }
                    WorktreeReply::Removed(result) if !result.git_removed => {
                        "Git did not remove the worktree. Refresh before retrying.".into()
                    }
                    WorktreeReply::Removed(result) if !result.catalog_saved => format!(
                        "Git removed {}, but DDG could not save the catalog: {}. Refresh worktrees to reconcile; do not retry removal.",
                        result.removed_path,
                        result
                            .catalog_save_error
                            .as_deref()
                            .unwrap_or("unknown error"),
                    ),
                    WorktreeReply::Removed(result) => format!(
                        "Removed {}.{}",
                        result.removed_path,
                        status(&result.repo_worktrees)
                    ),
                    _ => unreachable!("mutation returned a non-mutation response"),
                };
                app.set_worktree_notice(notice);
                app.clear_overlay();
                app.worktree_state_mut().inventory.remove(&ticket.key);
            }
        }
        return true;
    }
    false
}
pub(crate) fn select_sidebar_scope<H: WorktreeHost>(
    app: &mut H,
    key: &RoomKey,
    scope: Option<WorktreeScope>,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    if app.is_pane_dragging() {
        return;
    }
    app.prepare_scope_switch(key, window, cx);
    if let Some(room) = app.room_mut() {
        room.select_scope(scope);
    }
    sync_worktree_context(app);
    app.schedule_room_icons();
    app.ensure_selected_attached();
    app.root_focus().focus(window);
}
pub(crate) fn leave_worktree_keyboard<H: WorktreeHost>(app: &mut H) {
    app.worktree_state_mut().keyboard = false;
}
pub(crate) fn is_confirmed_empty_worktrees<H: WorktreeHost>(
    app: &H,
    key: &RoomKey,
    room: &RoomView,
) -> bool {
    let (Some(repo), Some(Ok(Some(result)))) = (room.repo.as_ref(), worktree_inventory(app, key))
    else {
        return false;
    };
    matches!(result.status, RepoWorktreesStatus::Ok { .. })
        && visible_worktree_rows(room, repo, Some(&result.status))
            .next()
            .is_none()
}
pub(crate) fn room_worktree_control<H: WorktreeHost>(
    app: &H,
    key: &RoomKey,
    room: &RoomView,
) -> RoomWorktreeControl {
    let Some(repo) = room.repo.as_ref() else {
        return RoomWorktreeControl::None;
    };
    let online = worktree_status(app, &key.host_id).is_none();
    let inventory = worktree_inventory(app, key);
    let repo_status = inventory
        .and_then(|result| result.as_ref().ok())
        .and_then(Option::as_ref)
        .map(|repo| &repo.status);
    let has_rows = visible_worktree_rows(room, repo, repo_status)
        .next()
        .is_some();
    let confirmed_empty = matches!(repo_status, Some(RepoWorktreesStatus::Ok { .. })) && !has_rows;
    let has_error = matches!(inventory, Some(Err(_)))
        || matches!(repo_status, Some(RepoWorktreesStatus::Error { .. }));
    if has_rows
        || has_error
        || (app.worktree_state().expanded_rooms.contains(key) && !confirmed_empty)
    {
        RoomWorktreeControl::Toggle
    } else if confirmed_empty && online {
        RoomWorktreeControl::CreateOnHover
    } else {
        RoomWorktreeControl::None
    }
}
pub(crate) fn toggle_worktrees<H: WorktreeHost>(app: &mut H, key: &RoomKey) {
    if !app.worktree_state_mut().expanded_rooms.remove(key)
        && worktree_room(app, key).is_some_and(|room| {
            room_worktree_control(app, key, room) == RoomWorktreeControl::Toggle
        })
    {
        app.worktree_state_mut().expanded_rooms.insert(key.clone());
    }
}
pub(crate) fn worktree_inventory<'a, H: WorktreeHost>(
    app: &'a H,
    key: &RoomKey,
) -> Option<&'a Result<Option<RepoWorktreesResult>, String>> {
    let entry = app.worktree_state().inventory.get(key)?;
    let repo = worktree_repo(app, key)?;
    if repo.id != entry.repo_id
        || app.worktree_connection(&key.host_id).as_ref() != Some(&entry.ticket.connection)
    {
        return None;
    }
    entry.result.as_ref()
}
pub(crate) fn insert_tab_group<H: WorktreeHost>(
    app: &mut H,
    drag: &TabDrag,
    insert_before_vis: usize,
) -> bool {
    let Some((projected, src)) = app.tab_drag_source(drag) else {
        return false;
    };
    if insert_before_vis > projected.len() || (src..=src + 1).contains(&insert_before_vis) {
        return false;
    }
    let room = app.room_mut().unwrap();
    let focused = room.focused_tab_id().map(str::to_owned);
    // Rotate only the visible raw slots. A projected tree may omit closing leaves.
    let slots: Vec<_> = projected.into_iter().map(|(raw, _)| raw).collect();
    let mut groups: Vec<_> = slots
        .iter()
        .map(|&raw| room.layout.groups[raw].clone())
        .collect();
    let moved = groups.remove(src);
    groups.insert(
        insert_before_vis - usize::from(insert_before_vis > src),
        moved,
    );
    for (raw, group) in slots.into_iter().zip(groups) {
        room.layout.groups[raw] = group;
    }
    // Focus, remembered scope focus, and zoom are leaf IDs, not raw slots.
    if let Some(focused) = focused {
        room.selected_group = room
            .layout
            .groups
            .iter()
            .position(|g| g.contains(&focused))
            .unwrap();
    }
    let (id, layout) = (room.id.clone(), room.layout.clone());
    app.set_room_layout(
        app.active_host_id(),
        id,
        app.machine(app.active_host_id())
            .and_then(|m| m.catalog_seq),
        layout,
    );
    true
}
pub(crate) fn open_worktree_modal<H: WorktreeHost>(
    app: &mut H,
    key: RoomKey,
    action: WorktreeAction,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    sync_worktree_context(app);
    if app.has_overlay() || worktree_status(app, &key.host_id).is_some() {
        return;
    }
    let Some(connection) = app.worktree_connection(&key.host_id) else {
        return;
    };
    let count = match action {
        WorktreeAction::Create(_) => 3,
        _ => 0,
    };
    let inputs = (0..count).map(|_| app.new_worktree_input(cx)).collect();
    app.worktree_state_mut().keyboard = false;
    app.set_worktree_modal(WorktreeModal {
        key,
        connection,
        action,
        inputs,
        field: 0,
        mode: 0,
        pending: None,
        force: None,
        error: None,
    });
    app.root_focus().focus(window);
    app.sync_terminal_interaction(Some(window), cx);
}
pub(crate) fn submit_worktree<H: WorktreeHost>(app: &mut H, cx: &mut Context<H>) {
    sync_worktree_context(app);
    let Some(modal) = app.worktree_modal_mut() else {
        return;
    };
    if modal.pending.is_some() || modal.inputs.iter().any(|i| i.read(cx).has_marked()) {
        return;
    }
    let room_id = modal.key.room_id.clone();
    let field = |i: usize| modal.inputs[i].read(cx).value().to_owned();
    let command = match &modal.action {
        WorktreeAction::Create(_) if !is_absolute_host_path(modal.inputs[0].read(cx).value()) => {
            modal.error = Some("Enter an absolute path on the target machine.".into());
            return;
        }
        WorktreeAction::Create(repo) => {
            let reference = field(1);
            if reference.is_empty() {
                modal.error = Some("Enter a branch name or target ref.".into());
                return;
            }
            let branch_mode = match modal.mode {
                0 => {
                    let start = field(2);
                    WorktreeBranchMode::NewBranch {
                        branch: reference,
                        start_point: (!start.is_empty()).then_some(start),
                    }
                }
                1 => WorktreeBranchMode::ExistingBranch { branch: reference },
                _ => WorktreeBranchMode::Detached { target: reference },
            };
            WorktreeCommand::Create(WorktreeCreateParams {
                room_id,
                repo_id: repo.id.clone(),
                path: field(0),
                branch_mode,
            })
        }
        WorktreeAction::Remove(repo, item) => WorktreeCommand::Remove(WorktreeRemoveParams {
            room_id,
            repo_id: repo.id.clone(),
            worktree_path: item.path.clone(),
            force_level: modal.force.unwrap_or(0),
        }),
    };
    let key = modal.key.clone();
    let connection = modal.connection.clone();
    let ticket = app.worktree_state_mut().issue_ticket(key, connection);
    let modal = app.worktree_modal_mut().unwrap();
    modal.pending = Some(ticket.clone());
    modal.error = None;
    app.worktree_state_mut().inventory.remove(&ticket.key);
    app.request_worktree(ticket, command);
}
pub(crate) fn worktree_input_is_current<H: WorktreeHost>(app: &H, input: EntityId) -> bool {
    matches!(app.worktree_modal(), Some(modal) if modal.pending.is_none()
        && modal.inputs.get(modal.field).is_some_and(|field| field.entity_id() == input))
}
pub(crate) fn worktree_key<H: WorktreeHost>(
    app: &mut H,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<H>,
) -> bool {
    let key = &event.keystroke;
    if let Some(modal) = app.worktree_modal_mut() {
        let primary = if cfg!(target_os = "macos") {
            key.modifiers.platform
        } else {
            key.modifiers.control
        };
        if modal
            .inputs
            .get(modal.field)
            .is_some_and(|input| input.read(cx).has_marked())
        {
            return true;
        }
        match key.key.as_str() {
            "escape" => app.clear_overlay(),
            "enter"
                if !event.is_held && (modal.force.is_none() || primary && key.modifiers.shift) =>
            {
                submit_worktree(app, cx)
            }
            "tab" if modal.pending.is_none() && !modal.inputs.is_empty() => {
                let n = if modal.mode != 0 && modal.inputs.len() == 3 {
                    2
                } else {
                    modal.inputs.len()
                };
                if !modal.inputs[modal.field].read(cx).has_marked() {
                    modal.field = (modal.field + if key.modifiers.shift { n - 1 } else { 1 }) % n;
                }
            }
            "left" | "right"
                if key.modifiers.alt
                    && matches!(modal.action, WorktreeAction::Create(_))
                    && modal.pending.is_none() =>
            {
                modal.mode = (modal.mode + if key.key == "left" { 2 } else { 1 }) % 3;
                modal.field = 0;
            }
            _ => {
                if let Some(input) = modal
                    .inputs
                    .get(modal.field)
                    .filter(|_| modal.pending.is_none())
                {
                    let input = input.clone();
                    match key.key.as_str() {
                        "backspace" => input.update(cx, |i, _| i.pop_char()),
                        "v" if primary => {
                            if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                                input.update(cx, |i, _| i.paste(&text));
                            }
                        }
                        _ if !key.modifiers.platform && !key.modifiers.control => return true,
                        _ => {}
                    }
                }
            }
        }
    } else if key.key == "f6"
        && !app.has_overlay()
        && !app.has_peek()
        && app.room().is_some_and(|room| room.repo.is_some())
    {
        app.worktree_state_mut().keyboard = !app.worktree_state_mut().keyboard;
    } else if app.worktree_state_mut().keyboard
        && !app.has_overlay()
        && !app.has_peek()
        && !key.modifiers.alt
        && !key.modifiers.shift
        && !key.modifiers.control
        && !key.modifiers.platform
    {
        let Some((target, active)) = app.worktree_state_mut().context.clone() else {
            return false;
        };
        match key.key.as_str() {
            "escape" => app.worktree_state_mut().keyboard = false,
            "left" => {
                app.worktree_state_mut().expanded_rooms.remove(&target);
            }
            "right" => {
                let control = worktree_room(app, &target)
                    .map_or(RoomWorktreeControl::None, |room| {
                        room_worktree_control(app, &target, room)
                    });
                match control {
                    RoomWorktreeControl::Toggle => {
                        app.worktree_state_mut().expanded_rooms.insert(target);
                    }
                    RoomWorktreeControl::CreateOnHover => {
                        if let Some(repo) = worktree_repo(app, &target).cloned() {
                            open_worktree_modal(
                                app,
                                target,
                                WorktreeAction::Create(repo),
                                window,
                                cx,
                            );
                        }
                    }
                    RoomWorktreeControl::None => {}
                }
            }
            "up" | "down" => {
                let mut scopes = vec![None];
                if app.worktree_state_mut().expanded_rooms.contains(&target)
                    && let Some(room) = app.room()
                    && let Some(repo) = room.repo.as_ref()
                {
                    let status = worktree_inventory(app, &target)
                        .and_then(|result| result.as_ref().ok())
                        .and_then(Option::as_ref)
                        .map(|r| &r.status);
                    scopes.extend(visible_worktree_rows(room, repo, status).map(|(path, _)| {
                        Some(WorktreeScope {
                            repo_id: repo.id.clone(),
                            worktree_path: path.into(),
                        })
                    }));
                }
                let index = scopes
                    .iter()
                    .position(|scope| *scope == active)
                    .unwrap_or(0);
                let next = if key.key == "up" {
                    index.saturating_sub(1)
                } else {
                    (index + 1).min(scopes.len() - 1)
                };
                select_sidebar_scope(app, &target, scopes.swap_remove(next), window, cx);
            }
            _ => return false,
        }
    } else {
        return false;
    }
    window.prevent_default();
    cx.stop_propagation();
    cx.notify();
    true
}
