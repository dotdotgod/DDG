use crate::{
    Desktop,
    file_drop::{DropTargetStatus, FileDropHost, FileDropState, PendingDropTarget},
    terminal_interaction::InputTarget,
};
use gpui::{Context, Window};

impl FileDropHost for Desktop {
    fn file_drop_state(&self) -> &FileDropState {
        &self.file_drop
    }
    fn file_drop_state_mut(&mut self) -> &mut FileDropState {
        &mut self.file_drop
    }
    fn window_active(&self) -> bool {
        self.focus_ctl.window_active
    }
    fn is_file_drop_blocked(&self) -> bool {
        self.file_drop_blocked()
            || self.find.is_some()
            || self.recovery_review_has_input()
            || !self.plugin_terminal_input_allowed()
    }
    fn pane_target_at_point(&self, x: f32, y: f32) -> Option<String> {
        if self.file_drop_blocked() {
            return None;
        }
        crate::layout::pane_at_window_point(self, x, y)
    }
    fn capture_drop_target(&self, tab_id: &str) -> Option<PendingDropTarget> {
        let tab = self.room()?.tabs.iter().find(|tab| tab.id == tab_id)?;
        Some(PendingDropTarget {
            host_id: self.active_host_id.clone(),
            room_id: self.active_room_id.clone()?,
            tab_id: tab_id.to_owned(),
            run_generation: tab.run_generation,
            conn_id: Some(self.connection_id(&self.active_host_id)?),
        })
    }
    fn connection_id(&self, host: &str) -> Option<u64> {
        self.connection_id(host)
    }
    fn validate_drop_target(&self, target: &PendingDropTarget) -> Option<DropTargetStatus> {
        if self.active_host_id != target.host_id
            || self.active_room_id.as_ref() != Some(&target.room_id)
            || self.is_releasing(&target.host_id, &target.tab_id)
        {
            return None;
        }
        let machine = self
            .machine(&target.host_id)
            .filter(|m| m.has_live_catalog())?;
        let room = machine
            .rooms
            .iter()
            .find(|room| room.id == target.room_id)?;
        let tab = room.tabs.iter().find(|tab| tab.id == target.tab_id)?;
        Some(DropTargetStatus {
            running: tab.is_running(),
            closing: tab.closing,
            run_generation: tab.run_generation,
            visible: self
                .pane_geometry()
                .0
                .iter()
                .any(|(id, _)| id == &target.tab_id),
            attached_or_attaching: tab.channel.is_some() || tab.attach_request.is_some(),
            attachment_conn_id: tab.control.conn_id,
            waiting_for_control: tab.attach_request.is_some()
                || tab.mode == crate::ControlMode::Readonly && tab.control.pending.is_some(),
        })
    }
    fn is_drop_target_focused(&self, target: &PendingDropTarget) -> bool {
        self.active_terminal_target()
            .is_some_and(|(host, tab)| host == target.host_id && tab.id == target.tab_id)
    }
    fn focus_drop_target(&mut self, target: &PendingDropTarget, window: &mut Window) -> bool {
        self.focus_pane(&target.tab_id, window)
    }
    fn drop_target(&self, tab_id: &str) -> Option<InputTarget> {
        self.drop_target(tab_id)
    }
    fn deliver_terminal_text(
        &mut self,
        target: &InputTarget,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        self.send_terminal_text(target, text.as_bytes(), cx)
    }
    fn set_drop_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }
}
