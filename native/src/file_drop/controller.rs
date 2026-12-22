use super::{
    FileDropHost, PlatformDropEvent,
    model::{DropAuthority, FILE_DROP_DELIVERY_TIMEOUT, PendingDropTarget, PendingFileDropDelivery,
        format_dropped_paths, is_safe_file_drop_path},
    platform::{self, StagedDropDir},
};
use crate::{Desktop, HostTransport};
use ddg_agents_proto::host::TabId;
use gpui::{Context, Window};
use std::path::PathBuf;

pub(crate) fn start_platform_file_drops(
    app: &mut Desktop,
    mut events: tokio::sync::mpsc::UnboundedReceiver<PlatformDropEvent>,
    window: &Window,
    cx: &mut Context<Desktop>,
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

pub(crate) fn on_platform_file_drop(
    app: &mut Desktop,
    event: PlatformDropEvent,
    window: &mut Window,
    cx: &mut Context<Desktop>,
) {
    match event {
        PlatformDropEvent::Hover { x, y } => {
            supersede_file_drops(app);
            set_platform_drop_hover(app, app.pane_target_at_point(x, y), cx);
        }
        PlatformDropEvent::Exited => set_platform_drop_hover(app, None, cx),
        PlatformDropEvent::Started { drop_id, x, y } => {
            set_platform_drop_hover(app, None, cx);
            if app.pending_paste.is_some() || app.pending_attachment.is_some() {
                return;
            }
            cancel_pending_file_drop(app, None);
            let Some(target) = app.pane_target_at_point(x, y)
                .and_then(|tab| app.capture_drop_target(&tab))
            else { return };
            let drops = &mut app.file_drop_state_mut().pending_platform_drops;
            if drops.len() == 16 && let Some(oldest) = drops.keys().min().copied() {
                drops.remove(&oldest);
            }
            drops.insert(drop_id, target);
        }
        PlatformDropEvent::Completed { drop_id, paths, staged_dir } => {
            let target = app.file_drop_state_mut().pending_platform_drops.remove(&drop_id);
            submit_file_drop(app, target, paths, staged_dir, window, cx);
        }
        PlatformDropEvent::Cancelled { drop_id } => {
            app.file_drop_state_mut().pending_platform_drops.remove(&drop_id);
        }
    }
}

pub(crate) fn handle_file_drop(
    app: &mut Desktop,
    tab_id: &str,
    paths: &[PathBuf],
    window: &mut Window,
    cx: &mut Context<Desktop>,
) -> bool {
    submit_file_drop(app, app.capture_drop_target(tab_id), paths.to_vec(), StagedDropDir::new(None), window, cx)
}

fn submit_file_drop(
    app: &mut Desktop,
    target: Option<PendingDropTarget>,
    paths: Vec<PathBuf>,
    staged_dir: StagedDropDir,
    window: &mut Window,
    cx: &mut Context<Desktop>,
) -> bool {
    if paths.is_empty() {
        return false;
    }
    if paths.iter().any(|path| !is_safe_file_drop_path(path)) {
        app.set_drop_notice("Dropped file path contains unsupported characters and was ignored.".into());
        cx.notify();
        return false;
    }
    let Some(target) = target.filter(|target| app.drop_target_is_current(target)) else { return false };
    if app.pending_paste.is_some() || app.pending_attachment.is_some() {
        return false;
    }
    supersede_file_drops(app);
    app.file_drop_state_mut().next_file_drop_delivery_id += 1;
    let id = app.file_drop_state().next_file_drop_delivery_id;
    app.file_drop_state_mut().pending_file_drop_delivery = Some(PendingFileDropDelivery {
        id, target, paths, staged_dir,
        deadline: cx.background_executor().now() + FILE_DROP_DELIVERY_TIMEOUT,
    });
    if try_deliver_pending_file_drop(app, window, cx) {
        return true;
    }
    if let Some(drop) = &app.file_drop_state().pending_file_drop_delivery {
        let executor = cx.background_executor();
        let timer = executor.timer(drop.deadline.saturating_duration_since(executor.now()));
        app.file_drop_state_mut().file_drop_delivery_timeout = Some(cx.spawn_in(window, async move |entity, cx| {
            timer.await;
            let _ = cx.update(|_, app| entity.update(app, |this, cx| expire_file_drop(this, id, cx)));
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

pub(crate) fn pending_file_drop_matches(app: &Desktop, host: &str, tab: &str, run_generation: u64) -> bool {
    app.file_drop_state().pending_file_drop_delivery.as_ref().is_some_and(|drop| {
        let target = &drop.target;
        target.host_id == host && target.tab_id == tab && target.run_generation == run_generation
            && app.connection_id(host) == Some(target.conn_id)
    })
}

pub(crate) fn cancel_stale_file_drop<H: FileDropHost>(app: &mut H) {
    let mut platform = std::mem::take(&mut app.file_drop_state_mut().pending_platform_drops);
    platform.retain(|_, target| app.drop_target_is_current(target));
    app.file_drop_state_mut().pending_platform_drops = platform;
    if app.file_drop_state().pending_file_drop_delivery.as_ref()
        .is_some_and(|drop| !app.drop_target_is_current(&drop.target))
    {
        cancel_pending_file_drop(app, None);
    }
}

// Only an accepted response to the captured request may advance an asynchronous drop.
pub(crate) fn advance_file_drop_authority(app: &mut Desktop, host: &str, tab: &str, from: DropAuthority) {
    let Some(current) = app.capture_drop_target(tab).filter(|target| target.host_id == host) else { return };
    let DropAuthority::Controlled { channel, pty, .. } = current.authority else { return };
    let same_stream = match from {
        DropAuthority::Attaching { pty: previous, .. } => pty == previous,
        DropAuthority::Claiming { channel: previous, pty: previous_pty, .. } => {
            channel == previous && pty == previous_pty
        }
        DropAuthority::Controlled { .. } => false,
    };
    if !same_stream {
        return;
    }
    let original = PendingDropTarget { authority: from, ..current.clone() };
    let state = app.file_drop_state_mut();
    for target in state.pending_platform_drops.values_mut().chain(
        state.pending_file_drop_delivery.iter_mut().map(|drop| &mut drop.target),
    ) {
        if *target == original {
            target.authority = current.authority;
        }
    }
}

pub(crate) fn expire_file_drop<H: FileDropHost>(app: &mut H, id: u64, cx: &mut Context<H>) {
    if app.file_drop_state().pending_file_drop_delivery.as_ref().is_some_and(|drop| drop.id == id) {
        cancel_pending_file_drop(app, Some("Dropped file was not inserted because the terminal did not gain control."));
        cx.notify();
    }
}

pub(crate) fn try_deliver_pending_file_drop(app: &mut Desktop, window: &mut Window, cx: &mut Context<Desktop>) -> bool {
    cancel_stale_file_drop(app);
    let Some(mut drop) = app.file_drop_state_mut().pending_file_drop_delivery.take() else { return false };
    if app.pending_paste.is_some() || app.pending_attachment.is_some() {
        cancel_pending_file_drop(app, None);
        return false;
    }
    if cx.background_executor().now() >= drop.deadline {
        let id = drop.id;
        app.file_drop_state_mut().pending_file_drop_delivery = Some(drop);
        expire_file_drop(app, id, cx);
        return false;
    }
    let Some(input) = drop.target.input() else {
        app.file_drop_state_mut().pending_file_drop_delivery = Some(drop);
        return false;
    };
    cancel_pending_file_drop(app, None);
    match app.machine(&drop.target.host_id).map(|m| &m.profile.transport) {
        Some(HostTransport::Local { .. }) => {}
        Some(transport) => return app.stage_remote_drop(transport.clone(), drop, window, cx),
        None => return false,
    }
    let delivered = app.send_file_drop_text(&drop.target, &input, &format_dropped_paths(&drop.paths));
    if delivered && drop.staged_dir.commit() {
        cx.background_executor().spawn(async { platform::prune() }).detach();
    }
    if !delivered {
        app.set_drop_notice("Could not insert dropped file into terminal.".into());
    }
    cx.notify();
    delivered
}
