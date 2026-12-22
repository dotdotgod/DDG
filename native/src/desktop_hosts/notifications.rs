use crate::{
    Desktop,
    notifications::{NotificationHost, NotificationState, NotificationTabInfo, NotificationTarget},
    ui_scale::{UiPrefs, UiScale},
};
use gpui::{Context, Window};

impl NotificationHost for Desktop {
    fn notification_state(&self) -> &NotificationState {
        &self.notifications
    }
    fn notification_state_mut(&mut self) -> &mut NotificationState {
        &mut self.notifications
    }
    fn notification_prefs(&self) -> crate::NotificationPrefs {
        self.scale.ui_prefs.notifications
    }
    fn notification_prefs_path(&self) -> Option<&std::path::Path> {
        self.scale.ui_prefs_path.as_deref()
    }
    fn apply_notification_prefs(&mut self, prefs: UiPrefs) {
        self.apply_ui_prefs(prefs);
    }
    fn ui_scale(&self) -> UiScale {
        self.scale.current
    }
    fn notification_top(&self) -> f32 {
        self.layout.canvas.y
    }
    fn notification_notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }
    fn set_notification_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }
    fn window_active(&self) -> bool {
        self.focus_ctl.window_active
    }
    fn is_tab_visible_and_active(&self, host: &str, tab: &str) -> bool {
        self.tab_is_visible(host, tab)
    }
    fn resolve_notification_tab(&self, host: &str, id: &str, activity: Option<&crate::TabActivity>) -> Option<NotificationTabInfo> {
        let machine = self.machine(host)?;
        let crate::ConnectionState::Connected { host_id, .. } = &machine.conn_state else {
            return None;
        };
        machine.catalog_seq?;
        let (room, room_label, tab, background) = machine.notification_tab(id)?;
        if activity.is_some() && tab.plugin_owned { return None; }
        Some(NotificationTabInfo {
            identity: host_id.clone(),
            room: room.to_owned(),
            room_label: room_label.map(str::to_owned),
            host_label: machine.profile.label.clone(),
            background,
            closing: tab.closing,
            run_generation: tab.run_generation,
            has_agent_profile: tab.agent_profile.is_some(),
            runtime_agent: tab.runtime_agent_for(activity),
            legacy_activity: !tab.foreground_observed,
            alias: tab.name.clone(),
            profile_label: tab
                .agent_profile
                .as_deref()
                .and_then(|id| self.agents.find(id))
                .map(|p| p.label.clone()),
        })
    }
    fn open_notification_destination(
        &mut self,
        target: &NotificationTarget,
        room: String,
        background: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_rename(false, cx);
        self.close_settings_modal(window, cx);
        if self.settings_modal().is_some() {
            return;
        }
        self.active_overlay = None;
        self.cancel_terminal_mouse();
        self.pending_paste = None;
        self.cancel_attachment();
        self.focus.focus(window);
        if background {
            if !self.peek.as_ref().is_some_and(|peek| {
                peek.host == target.host_id
                    && peek.tab.id == target.tab_id
                    && peek.tab.run_generation == target.run_generation
            }) {
                self.close_peek(false);
                self.open_background_peek(&target.host_id, &room, &target.tab_id, window);
            }
        } else {
            self.close_peek(false);
            self.select_room_and_tab(
                &crate::RoomKey {
                    host_id: target.host_id.clone(),
                    room_id: room,
                },
                &target.tab_id,
            );
            self.record_focus_control();
            self.ensure_selected_attached();
            self.advance_focus_control();
        }
        self.mark_active_seen();
    }
}
