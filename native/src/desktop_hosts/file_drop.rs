use crate::{
    ControlMode, Desktop,
    file_drop::{DropAuthority, FileDropHost, FileDropState, PendingDropTarget},
};

impl FileDropHost for Desktop {
    fn file_drop_state(&self) -> &FileDropState {
        &self.file_drop
    }
    fn file_drop_state_mut(&mut self) -> &mut FileDropState {
        &mut self.file_drop
    }
    fn pane_target_at_point(&self, x: f32, y: f32) -> Option<String> {
        if self.file_drop_blocked() {
            return None;
        }
        crate::layout::pane_at_window_point(self, x, y)
    }
    fn capture_drop_target(&self, tab_id: &str) -> Option<PendingDropTarget> {
        let host = &self.active_host_id;
        if self.file_drop_blocked()
            || self.is_releasing(host, tab_id)
            || !self.machine(host)?.has_live_catalog()
            || !self.pane_geometry().0.iter().any(|(id, rect)| {
                id == tab_id && rect.w > 0. && rect.h > 0.
            })
        {
            return None;
        }
        let conn_id = self.connection_id(host)?;
        let room = self.room()?;
        let tab = room.tabs.iter().find(|tab| tab.id == tab_id)?;
        let pty = tab.pty_id()?;
        if tab.closing || tab.control.conn_id != Some(conn_id) {
            return None;
        }
        let authority = if let Some(request) = tab.attach_request {
            DropAuthority::Attaching { request, pty }
        } else {
            let channel = tab.channel?;
            tab.vt.as_ref()?;
            if tab.mode == ControlMode::Control && tab.control.epoch != 0 {
                DropAuthority::Controlled { channel, pty, epoch: tab.control.epoch }
            } else {
                let claim = tab.control.pending.filter(|claim| {
                    claim.conn_id == conn_id && claim.pty_id == pty
                        && claim.run_generation == tab.run_generation && claim.channel == channel
                })?;
                DropAuthority::Claiming { request: claim.request, channel, pty }
            }
        };
        Some(PendingDropTarget {
            host_id: host.clone(),
            room_id: room.id.clone(),
            tab_id: tab_id.to_owned(),
            run_generation: tab.run_generation,
            conn_id,
            authority,
        })
    }
    fn set_drop_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }
}
