use super::controller::{
    navigate_to_notification_target, request_os_permission, update_notification_prefs,
};
use super::{NotificationHost, OsPermissionState, status_label};
use crate::{AgentTooltip, ui_scale::NotificationPrefs};
use ddg_agents_proto::terminal::AgentState;
use gpui::{prelude::*, *};
pub(crate) fn notification_toasts<H: NotificationHost>(
    app: &H,
    cx: &mut Context<H>,
) -> Option<Div> {
    (!app
        .notification_state()
        .in_app_notifications
        .cards
        .is_empty())
    .then(|| {
        let scale = app.ui_scale();
        div()
            .absolute()
            .top(px(app.notification_top() + scale.px(7.)))
            .right_2()
            .w(px(scale.px(306.)))
            .max_w(relative(0.9))
            .flex()
            .flex_col()
            .gap_1()
            .children(
                app.notification_state()
                    .in_app_notifications
                    .cards
                    .iter()
                    .map(|card| {
                        let toast = &card.payload;
                        let token = card.token;
                        let target = toast.target.clone();
                        let dismiss_target = target.clone();
                        let color = match toast.state {
                            AgentState::Done => 0x8ad3a6,
                            AgentState::Blocked => 0xf2ca80,
                            _ => 0xff9292,
                        };
                        div()
                            .id(("in-app-notif-card", token))
                            .debug_selector(|| "in-app-notif-card".into())
                            .occlude()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(0x424851))
                            .bg(rgb(0x23282f))
                            .hover(|style| style.bg(rgb(0x2d353e)))
                            .cursor_pointer()
                            .flex()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(color))
                                            .child(format!(
                                                "{} · {}",
                                                status_label(toast.state),
                                                toast.agent_label
                                            )),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .text_color(rgb(0xc6cbd2))
                                            .child(toast.location.clone()),
                                    )
                                    .children(toast.preview.as_ref().map(|preview| {
                                        div().truncate().text_xs().child(preview.clone())
                                    })),
                            )
                            .child(crate::widgets::action_button_with_style(
                                cx,
                                ("in-app-notif-dismiss", token),
                                "×",
                                true,
                                |button| {
                                    button
                                        .debug_selector(|| "in-app-notif-dismiss".into())
                                        .hover(|style| style.bg(rgb(0x515967)))
                                        .tooltip(move |_, cx| {
                                            cx.new(|_| {
                                                AgentTooltip(
                                                    "Dismiss notification".into(),
                                                    scale.px(157.),
                                                )
                                            })
                                            .into()
                                        })
                                },
                                move |this, _, _| {
                                    this.notification_state_mut()
                                        .in_app_notifications
                                        .dismiss(&dismiss_target, token);
                                },
                            ))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                if this
                                    .notification_state()
                                    .in_app_notifications
                                    .cards
                                    .iter()
                                    .any(|item| item.token == token)
                                {
                                    if !this.machine_installing() {
                                        this.notification_state_mut()
                                            .in_app_notifications
                                            .dismiss(&target, token);
                                    }
                                    navigate_to_notification_target(this, &target, window, cx);
                                    cx.notify();
                                }
                            }))
                    }),
            )
    })
}

pub(crate) fn settings_notification_body<H: NotificationHost>(
    app: &H,
    cx: &mut Context<H>,
) -> Stateful<Div> {
    let prefs = app.notification_prefs();
    let (state_label, state_color) = match app.notification_state().os_permission_state {
        OsPermissionState::Checking => ("Checking…", 0xc6cbd2),
        OsPermissionState::NotDetermined => ("Permission not requested", 0xf2ca80),
        OsPermissionState::Denied => ("Disabled in macOS", 0xff9292),
        OsPermissionState::Allowed => ("Allowed", 0x8ad3a6),
        OsPermissionState::UnavailableUnbundled => ("Requires packaged DDG.app", 0xc6cbd2),
        OsPermissionState::UnavailableSystem => ("Notification Center unavailable", 0xf2ca80),
        OsPermissionState::UnsupportedPlatform => ("Not supported on this platform", 0xc6cbd2),
    };
    let status_action = match app.notification_state().os_permission_state {
        OsPermissionState::NotDetermined
            if prefs.background_os && !app.notification_state().os_permission_requested =>
        {
            Some(("Request Permission", false))
        }
        OsPermissionState::Denied => Some(("Open System Settings", true)),
        _ => None,
    };
    let row = |cx: &mut Context<H>,
               id: &'static str,
               title: &'static str,
               body: &'static str,
               enabled: bool,
               setter: fn(&mut NotificationPrefs, bool)| {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(rgb(0x323740))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(div().text_xs().text_color(rgb(0xc6cbd2)).child(body))
            .child(div().flex().gap_1().children([true, false].map(|value| {
                let selected = enabled == value;
                crate::widgets::action_button_with_style(
                    cx,
                    (id, usize::from(value)),
                    if value { "On" } else { "Off" },
                    !selected,
                    |button| {
                        crate::widgets::segmented_choice(button, selected, true, 0x394354)
                            .when(!selected, |button| button.debug_selector(move || id.into()))
                    },
                    move |this, _, _| {
                        update_notification_prefs(
                            this,
                            id == "settings-notif-os-toggle" && value,
                            |prefs| setter(prefs, value),
                        );
                    },
                )
            })))
    };
    let alert_sound = if app.notification_state().alert_sound_sink.supported() {
        "Play the system alert sound with notifications."
    } else {
        "In-app alert sound is not supported on this platform."
    };
    div()
        .id("settings-notifications-body")
        .overflow_y_scroll()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .child("Notifications"),
        )
        .child(row(
            cx,
            "settings-notif-os-toggle",
            "macOS Local Notifications",
            "Send Notification Center alerts when the DDG window is inactive.",
            prefs.background_os,
            |p, value| p.background_os = value,
        ))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .debug_selector(|| "settings-notif-os-status".into())
                        .text_xs()
                        .text_color(rgb(state_color))
                        .child(state_label),
                )
                .children(status_action.map(|(label, open_settings)| {
                    crate::widgets::action_button_with_style(
                        cx,
                        "settings-notif-permission-action",
                        label,
                        true,
                        |button| {
                            button
                                .debug_selector(|| "settings-notif-permission-action".into())
                                .hover(|style| style.bg(rgb(0x394354)))
                        },
                        move |this, _, _| {
                            if open_settings {
                                this.notification_state()
                                    .os_notification_sink
                                    .open_system_settings();
                            } else {
                                request_os_permission(this);
                            }
                        },
                    )
                })),
        )
        .child(row(
            cx,
            "settings-notif-inapp-toggle",
            "In-App Notifications",
            "Show clickable alerts for other tabs while DDG is focused.",
            prefs.foreground_in_app,
            |p, value| p.foreground_in_app = value,
        ))
        .child(row(
            cx,
            "settings-notif-sound-toggle",
            "Notification Sound",
            alert_sound,
            prefs.sound_enabled,
            |p, value| p.sound_enabled = value,
        ))
        .child(
            div()
                .text_xs()
                .text_color(rgb(0xc6cbd2))
                .child("Applies to Done, Blocked, and Error states."),
        )
        .children(app.notification_notice().map(|notice| {
            div()
                .text_xs()
                .text_color(rgb(0xf2ca80))
                .child(notice.to_owned())
        }))
}
