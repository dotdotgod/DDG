use super::{
    NotificationEffect, NotificationHost, NotificationTab, NotificationTarget, OsPermissionState,
    PlatformEvent, PlatformNotifications, route_notification, toast_duration,
};
use crate::ui_scale::{NotificationPrefs, UiPrefs};
use ddg_agents_proto::host::TabActivity;
use gpui::{Context, Window};

pub(crate) fn start_platform_notifications<H: NotificationHost>(
    app: &mut H,
    window: &Window,
    cx: &mut Context<H>,
) {
    let (sink, state, mut events) = PlatformNotifications::initialize();
    app.notification_state_mut().os_notification_sink = Box::new(sink);
    app.notification_state_mut().os_permission_state = state;
    app.notification_state_mut().request_on_permission_refresh =
        app.notification_prefs().background_os;
    refresh_os_permission(app);
    app.notification_state_mut()._platform_notification_task =
        Some(cx.spawn_in(window, async move |entity, cx| {
            while let Some(event) = events.recv().await {
                if !matches!(
                    cx.update(|window, app| entity.update(app, |this, cx| {
                        on_platform_notification(this, event, window, cx);
                    })),
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        }));
}

pub(crate) fn refresh_os_permission<H: NotificationHost>(app: &mut H) {
    if !app.notification_state_mut().os_permission_in_flight {
        app.notification_state_mut().os_permission_in_flight = app
            .notification_state_mut()
            .os_notification_sink
            .refresh_permission();
    }
}

pub(crate) fn request_os_permission<H: NotificationHost>(app: &mut H) {
    if app.notification_state_mut().os_permission_state == OsPermissionState::NotDetermined
        && app.notification_prefs().background_os
        && !app.notification_state_mut().os_permission_in_flight
        && !app.notification_state_mut().os_permission_requested
        && app
            .notification_state_mut()
            .os_notification_sink
            .request_permission()
    {
        app.notification_state_mut().os_permission_in_flight = true;
        app.notification_state_mut().os_permission_requested = true;
    }
}

pub(crate) fn on_platform_notification<H: NotificationHost>(
    app: &mut H,
    event: PlatformEvent,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    match event {
        PlatformEvent::Clicked(target) => {
            cx.activate(true);
            window.activate_window();
            navigate_to_notification_target(app, &target, window, cx);
        }
        PlatformEvent::Permission(state) => {
            app.notification_state_mut().os_permission_state = state;
            app.notification_state_mut().os_permission_in_flight = false;
            if std::mem::take(&mut app.notification_state_mut().request_on_permission_refresh) {
                request_os_permission(app);
            }
        }
    }
    cx.notify();
}

pub(super) fn activity_effect<H: NotificationHost>(
    app: &mut H,
    host: &str,
    activity: &TabActivity,
) -> NotificationEffect {
    let Some(tab) = app.resolve_notification_tab(host, &activity.tab_id) else {
        return NotificationEffect::None;
    };
    if tab.closing || tab.run_generation != activity.run_generation {
        return NotificationEffect::None;
    }
    let meta = NotificationTab {
        has_agent_profile: tab.has_agent_profile,
        profile_label: tab.profile_label.as_deref(),
        alias: tab.alias.as_deref(),
        host_label: &tab.host_label,
        room_label: tab.room_label.as_deref(),
        background: tab.background,
    };
    let visible = app.is_tab_visible_and_active(host, &activity.tab_id);
    let Some(candidate) = app
        .notification_state_mut()
        .notification_tracker
        .on_activity_changed(host, &tab.identity, meta, activity)
    else {
        return NotificationEffect::None;
    };
    route_notification(
        candidate,
        app.window_active(),
        visible,
        app.notification_prefs(),
    )
}

pub(crate) fn deliver_live_notification<H: NotificationHost>(
    app: &mut H,
    host: &str,
    activity: &TabActivity,
    cx: &mut Context<H>,
) {
    match activity_effect(app, host, activity) {
        NotificationEffect::None => {}
        NotificationEffect::Os(payload) => {
            if app.notification_state_mut().os_permission_state == OsPermissionState::Allowed {
                app.notification_state_mut()
                    .os_notification_sink
                    .post(&payload);
            }
        }
        NotificationEffect::InApp { toast, play_sound } => {
            let target = toast.target.clone();
            let duration = toast_duration(toast.state);
            let token = app
                .notification_state_mut()
                .in_app_notifications
                .insert(toast);
            cx.spawn(async move |entity, cx| {
                cx.background_executor().timer(duration).await;
                let _ = entity.update(cx, |this, cx| {
                    if this
                        .notification_state_mut()
                        .in_app_notifications
                        .dismiss(&target, token)
                    {
                        cx.notify();
                    }
                });
            })
            .detach();
            if play_sound && app.notification_state_mut().alert_sound_sink.supported() {
                app.notification_state_mut().alert_sound_sink.play();
            }
        }
    }
}

pub(crate) fn update_notification_prefs<H: NotificationHost>(
    app: &mut H,
    enable_os: bool,
    mutate: impl FnOnce(&mut NotificationPrefs),
) {
    match UiPrefs::update_notifications(app.notification_prefs_path(), mutate) {
        Ok(prefs) => {
            app.apply_notification_prefs(prefs);
            app.set_notification_notice(None);
            if enable_os {
                if app.notification_state_mut().os_permission_state
                    == OsPermissionState::NotDetermined
                    && !app.notification_state_mut().os_permission_in_flight
                {
                    request_os_permission(app);
                } else {
                    app.notification_state_mut().request_on_permission_refresh = true;
                    refresh_os_permission(app);
                }
            }
        }
        Err(err) => app
            .set_notification_notice(Some(format!("Failed to save notification settings: {err}"))),
    }
}

pub(crate) fn navigate_to_notification_target<H: NotificationHost>(
    app: &mut H,
    target: &NotificationTarget,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    if app.machine_installing() {
        app.set_notification_notice(Some(
            "Finish the machine installation before opening the notification.".into(),
        ));
        return;
    }
    let destination = app
        .resolve_notification_tab(&target.host_id, &target.tab_id)
        .and_then(|tab| {
            (tab.identity == target.host_identity
                && tab.run_generation == target.run_generation
                && !tab.closing
                && app
                    .notification_state()
                    .notification_tracker
                    .contains_target(target))
            .then_some((tab.room, tab.background))
        });
    let Some((room, background)) = destination else {
        app.set_notification_notice(Some(
            "This notification's session is no longer available.".into(),
        ));
        return;
    };
    app.open_notification_destination(target, room, background, window, cx);
}
