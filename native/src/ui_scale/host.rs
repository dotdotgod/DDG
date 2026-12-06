use super::UiScaleState;
use gpui::Context;

pub(crate) trait UiScaleHost: Sized + 'static {
    fn scale_state(&self) -> &UiScaleState;
    fn scale_state_mut(&mut self) -> &mut UiScaleState;
    fn cancel_active_interactions(&mut self, cx: &mut Context<Self>);
    fn invalidate_pinned_agents(&mut self);
    fn set_scale_notice(&mut self, notice: String);
}
