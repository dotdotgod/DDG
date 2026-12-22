use super::{FileDropState, PendingDropTarget};

pub(crate) trait FileDropHost: Sized + 'static {
    fn file_drop_state(&self) -> &FileDropState;
    fn file_drop_state_mut(&mut self) -> &mut FileDropState;
    fn pane_target_at_point(&self, x: f32, y: f32) -> Option<String>;
    fn capture_drop_target(&self, tab_id: &str) -> Option<PendingDropTarget>;
    fn drop_target_is_current(&self, target: &PendingDropTarget) -> bool {
        self.capture_drop_target(&target.tab_id).as_ref() == Some(target)
    }
    fn set_drop_notice(&mut self, notice: String);
}
