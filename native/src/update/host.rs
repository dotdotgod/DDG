use super::{UpdateModal, UpdateResult, UpdateState};
use crate::{MachineView, ui_scale::UiScale};
use gpui::{Context, Window};
use std::future::Future;

pub(crate) trait UpdateHost: Sized + 'static {
    fn update_state(&self) -> &UpdateState;
    fn update_state_mut(&mut self) -> &mut UpdateState;
    fn ui_scale(&self) -> UiScale;
    fn active_host_id(&self) -> &str;
    fn machines(&self) -> &[MachineView] {
        &[]
    }
    fn machine(&self, id: &str) -> Option<&MachineView>;
    fn active_update_modal(&self) -> Option<&UpdateModal>;
    fn active_update_modal_mut(&mut self) -> Option<&mut UpdateModal>;
    fn any_update_modal_mut(&mut self) -> Option<&mut UpdateModal>;
    fn open_update_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool;
    fn close_update_settings(&mut self, window: &mut Window, cx: &mut Context<Self>);
    fn set_update_notice(&mut self, notice: Option<String>);
    fn run_update<F: Future<Output = UpdateResult>>(
        &self,
        work: impl FnOnce() -> F + Send + 'static,
    ) -> u64;
}
