use super::{
    FileDropHost, PlatformDropEvent,
    model::{
        DeliveryStep, DropTargetStatus, FILE_DROP_DELIVERY_TIMEOUT, PendingDropTarget,
        PendingFileDropDelivery, format_dropped_paths, is_safe_file_drop_path,
    },
    platform::{self, StagedDropDir},
};
use ddg_agents_proto::host::TabId;
use gpui::{Context, Window};
use std::path::PathBuf;

pub(crate) fn start_platform_file_drops<H: FileDropHost>(
    app: &mut H,
    mut events: tokio::sync::mpsc::UnboundedReceiver<PlatformDropEvent>,
    window: &Window,
    cx: &mut Context<H>,
) {
    app.file_drop_state_mut()._platform_file_drop_task =
        Some(cx.spawn_in(window, async move |entity, cx| {
            while let Some(event) = events.recv().await {
                if !matches!(
                    cx.update(|window, app| entity.update(app, |this, cx| {
                        on_platform_file_drop(this, event, window, cx);
                    })),
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        }));
}

pub(crate) fn set_platform_drop_hover<H: FileDropHost>(
    app: &mut H,
    tab: Option<TabId>,
    cx: &mut Context<H>,
) {
    if app.file_drop_state().platform_drag_hover_tab != tab {
        app.file_drop_state_mut().platform_drag_hover_tab = tab;
        cx.notify();
    }
}

pub(crate) fn on_platform_file_drop<H: FileDropHost>(
    app: &mut H,
    event: PlatformDropEvent,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    match event {
        PlatformDropEvent::Hover { x, y } => {
            supersede_file_drops(app);
            set_platform_drop_hover(app, app.pane_target_at_point(x, y), cx);
        }
        PlatformDropEvent::Exited => set_platform_drop_hover(app, None, cx),
        PlatformDropEvent::Started { drop_id, x, y } => {
            cancel_pending_file_drop(app, None);
            set_platform_drop_hover(app, None, cx);
            let Some(target) = app
                .pane_target_at_point(x, y)
                .and_then(|tab_id| pin_file_drop_target(app, &tab_id))
                .filter(|target| eligible_file_drop_tab(app, target, false).is_some())
            else {
                return;
            };
            if app.file_drop_state().pending_platform_drops.len() == 16
                && let Some(oldest) = app
                    .file_drop_state()
                    .pending_platform_drops
                    .keys()
                    .min()
                    .copied()
            {
                app.file_drop_state_mut()
                    .pending_platform_drops
                    .remove(&oldest);
            }
            app.file_drop_state_mut()
                .pending_platform_drops
                .insert(drop_id, target);
        }
        PlatformDropEvent::Completed {
            drop_id,
            paths,
            staged_dir,
        } => {
            let target = app
                .file_drop_state_mut()
                .pending_platform_drops
                .remove(&drop_id);
            submit_file_drop(app, target, paths, staged_dir, window, cx);
        }
        PlatformDropEvent::Cancelled { drop_id } => {
            app.file_drop_state_mut()
                .pending_platform_drops
                .remove(&drop_id);
        }
    }
}

pub(crate) fn handle_file_drop<H: FileDropHost>(
    app: &mut H,
    tab_id: &str,
    paths: &[PathBuf],
    window: &mut Window,
    cx: &mut Context<H>,
) -> bool {
    submit_file_drop(
        app,
        pin_file_drop_target(app, tab_id),
        paths.to_vec(),
        StagedDropDir::new(None),
        window,
        cx,
    )
}

pub(crate) fn pin_file_drop_target<H: FileDropHost>(
    app: &H,
    tab_id: &str,
) -> Option<PendingDropTarget> {
    app.capture_drop_target(tab_id)
}

pub(crate) fn eligible_file_drop_tab<H: FileDropHost>(
    app: &H,
    target: &PendingDropTarget,
    active: bool,
) -> Option<DropTargetStatus> {
    if app.is_file_drop_blocked() || app.connection_id(&target.host_id) != target.conn_id {
        return None;
    }
    let status = app.validate_drop_target(target)?;
    status.eligible(target, active).then_some(status)
}

pub(crate) fn submit_file_drop<H: FileDropHost>(
    app: &mut H,
    target: Option<PendingDropTarget>,
    paths: Vec<PathBuf>,
    staged_dir: StagedDropDir,
    window: &mut Window,
    cx: &mut Context<H>,
) -> bool {
    if paths.is_empty() {
        return false;
    }
    if paths.iter().any(|path| !is_safe_file_drop_path(path)) {
        app.set_drop_notice(
            "Dropped file path contains unsupported characters and was ignored.".into(),
        );
        cx.notify();
        return false;
    }
    let active = app.window_active() && window.is_window_active();
    let Some(target) =
        target.filter(|target| eligible_file_drop_tab(app, target, active).is_some())
    else {
        return false;
    };
    supersede_file_drops(app);
    app.file_drop_state_mut().next_file_drop_delivery_id += 1;
    let id = app.file_drop_state().next_file_drop_delivery_id;
    app.file_drop_state_mut().pending_file_drop_delivery = Some(PendingFileDropDelivery {
        id,
        target,
        paths,
        staged_dir,
        activated: false,
        deadline: cx.background_executor().now() + FILE_DROP_DELIVERY_TIMEOUT,
    });
    if try_deliver_pending_file_drop(app, window, cx) {
        return true;
    }
    if let Some(drop) = &app.file_drop_state().pending_file_drop_delivery {
        let executor = cx.background_executor();
        let timer = executor.timer(drop.deadline.saturating_duration_since(executor.now()));
        app.file_drop_state_mut().file_drop_delivery_timeout =
            Some(cx.spawn_in(window, async move |entity, cx| {
                timer.await;
                let _ = cx.update(|window, app| {
                    entity.update(app, |this, cx| {
                        expire_file_drop(
                            this,
                            id,
                            this.window_active() && window.is_window_active(),
                            cx,
                        );
                    })
                });
            }));
    }
    false
}

pub(crate) fn supersede_file_drops<H: FileDropHost>(app: &mut H) {
    cancel_pending_file_drop(app, None);
    app.file_drop_state_mut().pending_platform_drops.clear();
}

pub(crate) fn cancel_pending_file_drop<H: FileDropHost>(app: &mut H, notice: Option<&str>) {
    app.file_drop_state_mut().pending_file_drop_delivery = None;
    app.file_drop_state_mut().file_drop_delivery_timeout = None;
    if let Some(notice) = notice {
        app.set_drop_notice(notice.into());
    }
}

pub(crate) fn pending_file_drop_matches<H: FileDropHost>(
    app: &H,
    host: &str,
    tab: &str,
    run_generation: u64,
) -> bool {
    app.file_drop_state()
        .pending_file_drop_delivery
        .as_ref()
        .is_some_and(|drop| {
            let target = &drop.target;
            target.host_id == host
                && target.tab_id == tab
                && target.run_generation == run_generation
                && app.connection_id(host) == target.conn_id
        })
}

pub(crate) fn cancel_stale_file_drop<H: FileDropHost>(app: &mut H) {
    // Run at terminal interaction boundaries, including render for overlays opened by other modules.
    if app
        .file_drop_state()
        .pending_file_drop_delivery
        .as_ref()
        .is_some_and(|drop| {
            eligible_file_drop_tab(app, &drop.target, drop.activated).is_none()
                || drop.activated && !app.is_drop_target_focused(&drop.target)
        })
    {
        cancel_pending_file_drop(app, None);
    }
}

pub(crate) fn expire_file_drop<H: FileDropHost>(
    app: &mut H,
    id: u64,
    active: bool,
    cx: &mut Context<H>,
) {
    if app
        .file_drop_state()
        .pending_file_drop_delivery
        .as_ref()
        .is_some_and(|drop| drop.id == id)
    {
        cancel_pending_file_drop(
            app,
            Some(if active {
                "Dropped file was not inserted because the terminal did not gain control."
            } else {
                "Dropped file was not inserted because the window did not become active."
            }),
        );
        cx.notify();
    }
}

pub(crate) fn try_deliver_pending_file_drop<H: FileDropHost>(
    app: &mut H,
    window: &mut Window,
    cx: &mut Context<H>,
) -> bool {
    cancel_stale_file_drop(app);
    let Some(mut drop) = app.file_drop_state_mut().pending_file_drop_delivery.take() else {
        return false;
    };
    let active = app.window_active() && window.is_window_active();
    let now = cx.background_executor().now();
    let eligible = now < drop.deadline
        && active
        && eligible_file_drop_tab(app, &drop.target, drop.activated).is_some();
    match drop.next_step(now, active, eligible) {
        DeliveryStep::Expire => {
            let id = drop.id;
            app.file_drop_state_mut().pending_file_drop_delivery = Some(drop);
            expire_file_drop(app, id, active, cx);
            return false;
        }
        DeliveryStep::WaitForActivation => {
            app.file_drop_state_mut().pending_file_drop_delivery = Some(drop);
            return false;
        }
        DeliveryStep::Cancel => {
            cancel_pending_file_drop(app, None);
            return false;
        }
        DeliveryStep::Focus => {
            if !app.focus_drop_target(&drop.target, window) {
                cancel_pending_file_drop(app, None);
                return false;
            }
            drop.activated = true;
            cx.notify();
        }
        DeliveryStep::Deliver => {}
    }
    if let Some(target) = app.drop_target(&drop.target.tab_id) {
        let delivered = app.deliver_terminal_text(&target, &format_dropped_paths(&drop.paths), cx);
        if delivered && drop.staged_dir.commit() {
            cx.background_executor()
                .spawn(async { platform::prune() })
                .detach();
        }
        cancel_pending_file_drop(
            app,
            (!delivered).then_some("Could not insert dropped file into terminal."),
        );
        cx.notify();
        return delivered;
    }
    if eligible_file_drop_tab(app, &drop.target, true).is_some_and(|tab| tab.waiting_for_control) {
        app.file_drop_state_mut().pending_file_drop_delivery = Some(drop);
    } else {
        cancel_pending_file_drop(app, None);
    }
    false
}
