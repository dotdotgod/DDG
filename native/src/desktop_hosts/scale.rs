use crate::{
    Desktop,
    ui_scale::{UiScaleHost, UiScaleState},
};
use gpui::Context;

impl UiScaleHost for Desktop {
    fn scale_state(&self) -> &UiScaleState {
        &self.scale
    }
    fn scale_state_mut(&mut self) -> &mut UiScaleState {
        &mut self.scale
    }
    fn cancel_active_interactions(&mut self, _: &mut Context<Self>) {
        self.cancel_terminal_mouse();
        self.layout.sidebar_drag = None;
        self.layout.sidebar_split_drag = None;
        self.finish_pane_drag();
    }
    fn invalidate_pinned_agents(&mut self) {
        self.agent_ui.invalidate();
    }
    fn set_scale_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }
}
