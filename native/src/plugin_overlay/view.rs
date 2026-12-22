use super::{
    PluginOverlayHost,
    controller::{
        close_plugin_palette, detach_plugin_overlay, dispatch_plugin_action, end_plugin_overlay,
        plugin_actions, plugin_context, plugin_snapshot, plugin_status, promote_plugin_overlay,
        send_plugin_admin,
    },
    model::{Shortcut, badge_label},
};
use crate::{AgentTooltip, ControlMode, PEEK_BANNER_HEIGHT, stable_elem_id};
use ddg_agents_proto::{
    host::{MAX_TABS_PER_ROOM, PluginStreamEvent},
    id::sanitize_display_text,
    plugin::PluginStatus,
};
use ddg_agents_transport::HostTransport;
use gpui::{prelude::*, *};
pub(crate) fn plugin_palette_view<H: PluginOverlayHost>(
    app: &mut H,
    cx: &mut Context<H>,
) -> Option<Div> {
    let state = app.active_palette()?;
    let input = state.input.clone();
    let draft = &input.read(cx).draft;
    let text = draft.value().to_owned();
    let marked = draft.marked.clone();
    let rows = plugin_actions(app, &text);
    let status = if plugin_snapshot(app, app.active_host_id()).is_none() {
        plugin_status(app, app.active_host_id())
    } else if rows.is_empty() {
        "No matching actions".into()
    } else {
        String::new()
    };
    let focus = app.root_focus();
    let state = app.active_palette_mut()?;
    state.rows = rows;
    state.selected = state.selected.min(state.rows.len().saturating_sub(1));
    let scroll = state.scroll.clone();
    let selected = state.selected;
    let rows = state.rows.clone();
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
            app.active_host_id(),
            app.active_room_id().map(String::as_str).unwrap_or("—"),
            app.plugin_state().view.tab.as_ref().map_or_else(
                || "—".into(),
                |(tab, generation)| format!("{tab} (gen {generation})")
            )
        )))
        .child(
            div()
                .id("plugin-action-list")
                .track_scroll(&scroll)
                .overflow_y_scroll()
                .max_h(px(app.ui_scale().px(270.)))
                .children(rows.iter().enumerate().map(|(i, row)| {
                    let hint = match &row.shortcut {
                        Shortcut::None => "",
                        Shortcut::Bound(hint, _) => hint,
                        Shortcut::Conflict => "[충돌·팔레트]",
                    };
                    let target = row.target.clone();
                    crate::widgets::action_button(
                        cx,
                        ("plugin-action", i),
                        format!("{}  {hint}", row.label),
                        move |this, window, _| {
                            if this.active_palette().is_some() {
                                let focus = close_plugin_palette(this, window);
                                dispatch_plugin_action(this, target.clone(), focus);
                            }
                        },
                    )
                    .when(i == selected, |row| row.bg(rgb(0x30456b)))
                })),
        )
        .when(!status.is_empty(), |d| d.child(status))
        .child(div().text_xs().child("↑↓ Navigate · Enter Run · Esc Close"));
    Some(app.overlay_panel("Plugin Commands", 500., content.into_any_element(), cx))
}

pub(crate) fn plugin_overlay_banner<H: PluginOverlayHost>(
    app: &H,
    cx: &mut Context<H>,
) -> Option<Div> {
    let (state, peek) = app.plugin_state().overlay.as_ref().zip(app.peek())?;
    let connected = app.bridge().plugin_connection(&peek.host).as_ref() == Some(&state.connection);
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
    let room = app
        .room()
        .filter(|r| peek.host == app.active_host_id() && r.tabs.len() < MAX_TABS_PER_ROOM)
        .map(|r| r.id.clone());
    let actions = div().flex().items_center().gap_1().whitespace_nowrap();
    #[cfg(test)]
    let actions = crate::widgets::track_terminal_children(actions, "plugin-actions");
    let mut actions = actions.id("plugin-overlay-actions").overflow_x_scroll();
    if state.confirm_terminate {
        actions = actions
            .child("Terminate this TUI process?")
            .child(crate::widgets::action_button(
                cx,
                "plugin-terminate-cancel",
                "Cancel (Esc)",
                |this, _, _| {
                    if let Some(state) = &mut this.plugin_state_mut().overlay {
                        state.confirm_terminate = false;
                    }
                },
            ))
            .child(crate::widgets::action_button(
                cx,
                "plugin-terminate-confirm",
                "Terminate (Enter)",
                |this, _, _| end_plugin_overlay(this),
            ));
    } else {
        actions = actions.child(crate::widgets::action_button(
            cx,
            "plugin-overlay-detach",
            crate::widgets::terminal_action_label("Detach (⇧Esc)"),
            |this, window, _| detach_plugin_overlay(this, window),
        ));
        if connected && running && state.pending.is_none() {
            if let Some(room) = room.filter(|_| state.claim_req.is_none()) {
                actions = actions.child(crate::widgets::action_button(
                    cx,
                    "plugin-overlay-promote",
                    "Open as Tab",
                    move |this, _, _| {
                        promote_plugin_overlay(this, &room);
                    },
                ));
            }
            actions = actions.child(crate::widgets::action_button(
                cx,
                "plugin-overlay-terminate",
                "Terminate (⇧W)",
                |this, _, _| {
                    if let Some(state) = &mut this.plugin_state_mut().overlay {
                        state.confirm_terminate = true;
                    }
                },
            ));
        } else if connected && !running {
            actions = actions.child(crate::widgets::action_button(
                cx,
                "plugin-overlay-rerun",
                "Run Again",
                |this, window, _| {
                    let Some(state) = this.plugin_state().overlay.as_ref() else {
                        return;
                    };
                    let target = state.action.clone();
                    let focus = state.return_focus_zone.clone();
                    detach_plugin_overlay(this, window);
                    let context = plugin_context(this);
                    this.plugin_state_mut().observe(context);
                    if let Some(row) = plugin_actions(this, "").into_iter().find(|row| {
                        let row = &row.target;
                        row.connection == target.connection
                            && row.context == target.context
                            && row.plugin == target.plugin
                            && row.id == target.id
                            && row.rev == target.rev
                    }) {
                        dispatch_plugin_action(this, row.target, focus);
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
            .h(px(app.ui_scale().px(PEEK_BANNER_HEIGHT)))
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

pub(crate) fn plugin_settings_view<H: PluginOverlayHost>(app: &H, cx: &mut Context<H>) -> Div {
    let host = app
        .plugin_state()
        .settings_host
        .as_deref()
        .filter(|host| app.machine(host).is_some())
        .unwrap_or(app.active_host_id());
    let local = app
        .machine(host)
        .is_some_and(|m| matches!(m.profile.transport, HostTransport::Local { .. }));
    let mut header = div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(div().font_weight(FontWeight::SEMIBOLD).child("Host"))
        .children(app.machines().iter().map(|m| {
            let id = m.profile.id.clone();
            let selected = id == host;
            let selector = format!("plugin-settings-host:{id}");
            crate::widgets::action_button_with_style(
                cx,
                stable_elem_id("plugin-settings-host", &[&id]),
                div().min_w_0().truncate().child(m.profile.label.clone()),
                !selected,
                |b| {
                    b.debug_selector(|| selector)
                        .max_w_full()
                        .px_2()
                        .py_1()
                        .when(selected, |b| b.bg(rgb(0x30456b)).text_color(rgb(0xdef0ff)))
                        .when(!selected, |b| b.hover(|s| s.bg(rgb(0x394354))))
                },
                move |this, _, _| {
                    this.plugin_state_mut().settings_host = Some(id.clone());
                    this.plugin_state_mut().revoke = None;
                },
            )
        }));
    let connection = app.bridge().plugin_connection(host);
    let refresh_host = host.to_owned();
    header = header.child(crate::widgets::action_button_with_style(
        cx,
        "plugin-settings-refresh",
        "Refresh",
        connection.is_some(),
        |b| {
            b.debug_selector(|| "plugin-settings-refresh".into())
                .px_2()
                .py_1()
                .when(connection.is_some(), |b| {
                    b.bg(rgb(0x252a31)).hover(|s| s.bg(rgb(0x394354)))
                })
                .when(connection.is_none(), |b| b.text_color(rgb(0x9298a0)))
        },
        {
            let connection = connection.clone();
            move |this, _, _| {
                if let Some(connection) = &connection {
                    this.bridge()
                        .plugin_refresh(&refresh_host, connection.clone());
                }
            }
        },
    ));
    let view = div()
        .id("plugin-settings-rows")
        .debug_selector(|| "plugin-settings-rows".into())
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_2()
        .child(header)
        .child(
            div()
                .debug_selector(|| "plugin-settings-host-scope".into())
                .flex_none()
                .text_xs()
                .text_color(rgb(0xb6bbc1))
                .child(if local {
                    "Local host · Install and approve plugins with ddg plugin install, link, or trust."
                } else {
                    "Remote host · Read-only in Settings. Use the CLI to manage plugins."
                }),
        )
        .children(
            app.plugin_state()
                .admin_notice
                .as_ref()
                .filter(|(profile, _)| profile == host)
                .map(|(_, notice)| {
                    div().flex_none().text_xs().text_color(rgb(0xf2ca80)).child(notice.clone())
                }),
        );
    let view = if let Some((connection, PluginStreamEvent::Snapshot { plugins, .. })) =
        plugin_snapshot(app, host)
    {
        let host = host.to_owned();
        let rows = plugins.iter().map(|info| {
            let (status, status_color) = match info.status {
                PluginStatus::Running => ("Running", 0x8ad3a6),
                PluginStatus::Unapproved => ("Approval required", 0xf2ca80),
                PluginStatus::Failed => ("Failed", 0xffad9a),
                PluginStatus::Stopped => ("Stopped", 0xb6bbc1),
                PluginStatus::Revoked => ("Trust revoked", 0xb6bbc1),
                PluginStatus::IntegrityError => ("Integrity error", 0xffad9a),
            };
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
            let mut actions = div().flex().flex_wrap().items_center().gap_1();
            let mut revoke_warning = None;
            if manageable {
                let confirming = app
                    .plugin_state()
                    .revoke
                    .as_ref()
                    .is_some_and(|(h, c, p)| h == &host && c == connection && p == info);
                if confirming {
                    revoke_warning = Some(
                        div()
                            .debug_selector(|| "plugin-settings-revoke-warning".into())
                            .text_xs()
                            .text_color(rgb(0xf2ca80))
                            .child("Revoking trust stops this plugin from running on this host."),
                    );
                    actions = actions
                        .child(plugin_settings_action(
                            cx,
                            "plugin-revoke-cancel",
                            &info.name,
                            "Cancel",
                            |this, _, _| this.plugin_state_mut().revoke = None,
                        ))
                        .child(plugin_settings_action(
                            cx,
                            "plugin-revoke-confirm",
                            &info.name,
                            "Confirm Revoke Trust",
                            |this, _, _| {
                                let Some((host, conn, shown)) =
                                    this.plugin_state_mut().revoke.take()
                                else {
                                    return;
                                };
                                send_plugin_admin(this, &host, conn, &shown, true);
                            },
                        ));
                } else {
                    let (reload_host, reload_conn, reload_info) =
                        (host.clone(), connection.clone(), info.clone());
                    let revoke_target = (host.clone(), connection.clone(), info.clone());
                    actions = actions
                        .child(plugin_settings_action(
                            cx,
                            "plugin-settings-reload",
                            &info.name,
                            "Reload",
                            move |this, _, _| {
                                send_plugin_admin(
                                    this,
                                    &reload_host,
                                    reload_conn.clone(),
                                    &reload_info,
                                    false,
                                )
                            },
                        ))
                        .child(plugin_settings_action(
                            cx,
                            "plugin-settings-revoke",
                            &info.name,
                            "Revoke Trust…",
                            move |this, _, _| {
                                this.plugin_state_mut().revoke = Some(revoke_target.clone())
                            },
                        ));
                }
            } else if valid_name {
                let command = if local && info.status == PluginStatus::Unapproved {
                    format!("ddg plugin trust {} -H={}", info.name, host)
                } else {
                    format!("ddg plugin inspect {} -H={}", info.name, host)
                };
                actions = actions.child(plugin_settings_action(
                    cx,
                    "plugin-settings-copy",
                    &info.name,
                    if local && info.status == PluginStatus::Unapproved {
                        "Copy Trust Command"
                    } else {
                        "Copy Inspect Command"
                    },
                    move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(command.clone()))
                    },
                ));
            }
            div()
                .flex()
                .flex_none()
                .flex_col()
                .gap_1()
                .px_2()
                .py_1p5()
                .border_b_1()
                .border_color(rgb(0x323740))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(sanitize_display_text(&info.name, 80)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xb6bbc1))
                                .child(format!("v{}", sanitize_display_text(&info.version, 80))),
                        )
                        .child(div().text_xs().text_color(rgb(status_color)).child(status)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xb6bbc1))
                        .child(sanitize_display_text(&source, 220)),
                )
                .child(div().text_xs().text_color(rgb(0xb6bbc1)).child(format!(
                    "Capabilities: {} · Methods: {} · Actions: {}",
                    if caps.is_empty() { "None" } else { &caps },
                    info.methods.len(),
                    info.actions.len()
                )))
                .children(info.error.as_deref().map(|error| {
                    div()
                        .text_xs()
                        .text_color(rgb(0xffad9a))
                        .child(sanitize_display_text(error, 240))
                }))
                .children(revoke_warning)
                .when(valid_name, |row| row.child(actions))
        });
        view.child(
            div()
                .flex()
                .flex_none()
                .flex_col()
                .bg(rgb(0x1b1e23))
                .when(plugins.is_empty(), |view| {
                    view.child(div().px_2().py_1p5().child("No plugins installed"))
                })
                .children(rows),
        )
    } else {
        view.child(
            div()
                .debug_selector(|| "plugin-settings-status".into())
                .flex_none()
                .px_2()
                .py_1p5()
                .bg(rgb(0x1b1e23))
                .child(plugin_status(app, host)),
        )
    };
    div().flex().flex_col().flex_1().min_h_0().min_w_0().child(view.child(
        div()
            .flex_none()
            .text_xs()
            .text_color(rgb(0xb6bbc1))
            .child("Local key overrides: set plugin.action to a chord or null in plugin-keybindings.json, then restart DDG."),
    ))
}

fn plugin_settings_action<H: PluginOverlayHost>(
    cx: &mut Context<H>,
    kind: &'static str,
    name: &str,
    label: &'static str,
    action: impl Fn(&mut H, &mut Window, &mut Context<H>) + 'static,
) -> Stateful<Div> {
    crate::widgets::action_button_with_style(
        cx,
        stable_elem_id(kind, &[name]),
        label,
        true,
        |b| {
            b.debug_selector(|| format!("{kind}:{name}"))
                .px_2()
                .py_1()
                .bg(rgb(0x252a31))
                .hover(|s| s.bg(rgb(0x394354)))
        },
        action,
    )
}

pub(crate) fn plugin_badge_slot<H: PluginOverlayHost>(
    app: &H,
    host: &str,
    room: &str,
    tab: &str,
) -> Option<Div> {
    let (_, PluginStreamEvent::Snapshot { badges, .. }) = plugin_snapshot(app, host)?;
    let rows: Vec<_> = badges
        .iter()
        .filter(|b| b.room_id == room && b.tab_id.as_deref().is_none_or(|id| id == tab))
        .filter_map(badge_label)
        .collect();
    if rows.is_empty() {
        return None;
    }
    let width = app.ui_scale().px(250.);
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
                    .max_w(px(app.ui_scale().px(95.)))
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
