use super::{DropTargetStatus, FileDropState, PendingDropTarget};
use crate::terminal_interaction::InputTarget;
use gpui::{Context, Window};

pub(crate) trait FileDropHost: Sized + 'static {
    fn file_drop_state(&self) -> &FileDropState;
    fn file_drop_state_mut(&mut self) -> &mut FileDropState;
    fn window_active(&self) -> bool;
    fn is_file_drop_blocked(&self) -> bool;
    fn pane_target_at_point(&self, x: f32, y: f32) -> Option<String>;
    fn capture_drop_target(&self, tab_id: &str) -> Option<PendingDropTarget>;
    fn connection_id(&self, host: &str) -> Option<u64>;
    fn validate_drop_target(&self, target: &PendingDropTarget) -> Option<DropTargetStatus>;
    fn is_drop_target_focused(&self, target: &PendingDropTarget) -> bool;
    fn focus_drop_target(&mut self, target: &PendingDropTarget, window: &mut Window) -> bool;
    fn drop_target(&self, tab_id: &str) -> Option<InputTarget>;
    fn deliver_terminal_text(
        &mut self,
        target: &InputTarget,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool;
    fn set_drop_notice(&mut self, notice: String);
}
