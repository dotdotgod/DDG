use crate::{
    Desktop, MachineView, SettingsTab,
    ui_scale::UiScale,
    update::{UpdateHost, UpdateModal, UpdateResult, UpdateState},
};
use gpui::{Context, Window};
use std::future::Future;

impl UpdateHost for Desktop {
    fn update_state(&self) -> &UpdateState {
        &self.update
    }
    fn update_state_mut(&mut self) -> &mut UpdateState {
        &mut self.update
    }
    fn ui_scale(&self) -> UiScale {
        self.scale.current
    }
    fn active_host_id(&self) -> &str {
        &self.active_host_id
    }
    fn machines(&self) -> &[MachineView] {
        &self.machines
    }
    fn machine(&self, id: &str) -> Option<&MachineView> {
        self.machine(id)
    }
    fn active_update_modal(&self) -> Option<&UpdateModal> {
        self.active_update_modal()
    }
    fn active_update_modal_mut(&mut self) -> Option<&mut UpdateModal> {
        self.active_update_modal_mut()
    }
    fn any_update_modal_mut(&mut self) -> Option<&mut UpdateModal> {
        self.any_update_modal_mut()
    }
    fn open_update_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.open_settings_modal(SettingsTab::Version, window, cx)
    }
    fn close_update_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_settings_modal(window, cx);
    }
    fn set_update_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }
    fn run_update<F: Future<Output = UpdateResult>>(
        &self,
        work: impl FnOnce() -> F + Send + 'static,
    ) -> u64 {
        self.bridge.run_update(work)
    }
}
