use crate::{
    Desktop, HostProfile, MachineModal, MachineView, SettingsTab,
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
    fn machine(&self, id: &str) -> Option<&MachineView> {
        self.machine(id)
    }
    fn machine_mut(&mut self, id: &str) -> Option<&mut MachineView> {
        self.machine_mut(id)
    }
    fn active_machine(&self) -> Option<&MachineView> {
        self.active_machine()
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
    fn machine_installing(&self) -> bool {
        self.any_machine_modal()
            .is_some_and(MachineModal::is_installing)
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
        target: Option<String>,
        work: impl FnOnce() -> F + Send + 'static,
    ) -> u64 {
        self.bridge.run_update(target, work)
    }
    fn reconnect_updated_machine(&mut self, profile: HostProfile) {
        self.bridge.add_or_update_machine(profile);
    }
}
