use super::*;
use crate::browser_settings::NameInput;
use gpui::{EntityInputHandler, Subscription};

#[derive(Clone, Copy)]
struct Entry(SettingsTab, &'static str, &'static str);

use SettingsTab::*;

// Settings labels and aliases only; never include data from a page or config file.
const INDEX: &[Entry] = &[
    Entry(Agents, "Profiles", "agents 에이전트 프로필 name add delete default"),
    Entry(Agents, "Launch command", "argv command 명령 실행"),
    Entry(Agents, "Advanced", "profile id working directory cwd icon 고급 작업 디렉터리"),
    Entry(Agents, "Environment Variables", "env environment policy 환경 변수 환경변수"),
    Entry(Agents, "Machine Overrides", "host override machine 환경 덮어쓰기"),
    Entry(Agents, "Detected presets", "preset refresh 프리셋"),
    Entry(Browser, "Browser Profiles", "browser common defaults default workspace custom incognito private rename create custom profile use for new browsers 브라우저 프로필 시크릿"),
    Entry(Browser, "Downloads", "download folder ask where to save each file ask each time directory 다운로드 저장 폴더"),
    Entry(Browser, "Download history", "download clear history 기록 다운로드"),
    Entry(Browser, "Extensions", "register unpacked mv3 folder remove registration chrome web store 확장 프로그램"),
    Entry(Version, "Local App", "version desktop app check now roll back rollback apply update updates install on quit install restart download in background 업데이트 버전 적용 롤백"),
    Entry(Version, "Update Source", "version repository source auto-check channel check now updates 업데이트 자동 확인 채널"),
    Entry(Version, "Machine Status", "remote host machine status stop sessions apply update 업데이트 원격 호스트 중지"),
    Entry(Machines, "Devices", "connections machines host local this mac cloud 기기 연결"),
    Entry(Machines, "DDG Cloud", "account sign in sign out register heartbeat refresh 클라우드 로그인 등록"),
    Entry(Machines, "Cloud remote access", "enrollment connectivity enable disable 원격 연결"),
    Entry(Notifications, "macOS Local Notifications", "notification background os desktop macos 알림 백그라운드"),
    Entry(Notifications, "Permission", "request permission open system settings 알림 권한 시스템 설정"),
    Entry(Notifications, "In-App Notifications", "toast foreground desktop 알림 앱"),
    Entry(Notifications, "Notification Sound", "alert sound audio notification 알림 소리"),
    Entry(Plugins, "Host Plugins", "plugin host refresh reload revoke trust copy cli command 플러그인 새로고침 신뢰"),
    Entry(Plugins, "Local Key Overrides", "plugin keyboard shortcuts shortcut key binding keybindings 단축키 키 바인딩"),
    Entry(Recovery, "Policy", "recovery native batch review resume on intentional tab click manual only automatic recovery 복구 정책 자동"),
    Entry(Recovery, "Resume Hooks", "automatic recovery auto-link resume hooks 재개 훅 자동 연결"),
];

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty())
}

fn matches(query: &str, recovery_visible: bool) -> impl Iterator<Item = (usize, Entry)> {
    let query = query.to_lowercase();
    INDEX.iter().copied().enumerate().filter(move |(_, Entry(tab, label, aliases))| {
        if *tab == Recovery && !recovery_visible || tokens(&query).next().is_none() {
            return false;
        }
        let title = tab.title().to_lowercase();
        let label = label.to_lowercase();
        tokens(&query).all(|term| {
            tokens(&label).chain(tokens(aliases)).chain(tokens(&title))
                .any(|word| word.starts_with(term))
        })
    })
}

pub(crate) struct Search {
    input: Entity<NameInput>,
    _observe: Subscription,
}

impl Search {
    pub(super) fn new(cx: &mut Context<Desktop>) -> Self {
        let input = cx.new(|cx| NameInput::with_label(String::new(), cx.focus_handle(),
            "settings-search-input", "Search settings"));
        let observe = cx.observe(&input, |_, _, cx| cx.notify());
        Self { input, _observe: observe }
    }

    pub(super) fn has_query(&self, cx: &App) -> bool {
        !self.input.read(cx).value().trim().is_empty()
    }
}

impl Desktop {
    pub(crate) fn settings_search_owns_input(&self, window: &Window, cx: &App) -> bool {
        self.settings_modal().filter(|s| !s.close_pending)
            .and_then(|s| s.search.as_ref())
            .is_some_and(|search| search.input.read(cx).is_focused(window))
    }

    fn clear_settings_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(settings) = self.settings_modal().filter(|s| !s.close_pending) else { return; };
        if let Some(search) = &settings.search {
            search.input.update(cx, |input, cx| { input.clear(); cx.notify(); });
        }
        if settings.tab != Browser || !settings.browser.as_ref().is_some_and(|p| p.focus_name(window, cx)) {
            self.focus.focus(window);
        }
    }

    fn activate_settings_result(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(search) = self.settings_modal().and_then(|s| s.search.as_ref()) else { return; };
        let input = search.input.clone();
        if input.read(cx).is_composing() { return; }
        let target = matches(input.read(cx).value(), self.recovery_settings_visible())
            .find(|(i, _)| index.is_none_or(|index| *i == index));
        if let Some((_, Entry(tab, label, _))) = target && self.navigate_settings_tab(tab, window, cx) {
            if let Some(agent) = self.active_agent_modal_mut().filter(|agent| !agent.blocked) {
                match label {
                    "Advanced" => agent.advanced_open = true,
                    "Environment Variables" => { agent.env_open = true; agent.reveal_env = false; }
                    "Machine Overrides" => { agent.hosts_open = true; agent.reveal_env = false; }
                    _ => ()
                }
            } else if tab == Browser && let Some(panel) = self.settings_modal_mut().and_then(|s| s.browser.as_mut()) {
                panel.reveal_section(label);
            }
            input.update(cx, |input, cx| { input.clear(); cx.notify(); });
        }
    }

    fn settings_search_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_search_owns_input(window, cx) { return; }
        let key = &event.keystroke;
        // The native input gets first shot at composition. Plain key_char is the fallback
        // after dispatch, so insert it here rather than bubbling to the current page.
        cx.stop_propagation();
        window.prevent_default();
        let modifiers = key.modifiers;
        let input = self.settings_modal().unwrap().search.as_ref().unwrap().input.clone();
        if input.read(cx).is_composing() { return; }
        match key.key.as_str() {
            "escape" | "enter" if !event.is_held && modifiers == Modifiers::default() => {
                if key.key == "escape" {
                    self.clear_settings_search(window, cx);
                } else {
                    self.activate_settings_result(None, window, cx);
                }
            }
            _ if !modifiers.platform && !modifiers.control && !modifiers.function => {
                if let Some(text) = &key.key_char {
                    input.update(cx, |input, cx| input.replace_text_in_range(None, text, window, cx));
                }
            }
            _ => ()
        }
    }

    pub(super) fn settings_search_field(&self, search: &Search, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut field = div().id("settings-search-field").flex().flex_none().items_center().gap_1().px_2().pt_2()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.settings_search_owns_input(window, cx) {
                    this.input_owner_repeat.insert(event.keystroke.key.clone());
                }
            }))
            .on_key_down(cx.listener(Self::settings_search_key))
            .child(div().flex_1().min_w_0().child(search.input.clone()));
        if search.has_query(cx) {
            field = field.child(Self::action_button_with_style(cx, "settings-search-clear", "Clear", true,
                |b| b.debug_selector(|| "settings-search-clear".into()).text_xs().flex_none()
                    .hover(|s| s.bg(rgb(0x394354))),
                Self::clear_settings_search));
        }
        field
    }

    pub(super) fn settings_search_results(&self, search: &Search, cx: &mut Context<Self>) -> Div {
        let results: Vec<_> = matches(search.input.read(cx).value(), self.recovery_settings_visible()).collect();
        let mut list = div().flex().flex_col().gap_1().flex_none()
            .debug_selector(|| "settings-search-results".into());
        if results.is_empty() {
            return list.child(div().px_1().text_xs().text_color(rgb(0xb6bbc1)).child("No matching settings"));
        }
        list = list.child(div().px_1().text_xs().text_color(rgb(0xb6bbc1)).child("Enter opens first result"));
        for (position, (index, Entry(tab, label, _))) in results.into_iter().enumerate() {
            list = list.child(Self::action_button_with_style(cx, ("settings-search-result", index),
                div().flex().flex_col()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                    .child(div().text_xs().text_color(rgb(0xb6bbc1)).child(tab.title())),
                true,
                |b| b.debug_selector(move || format!("settings-search-result:{label}"))
                    .px_1p5().py_1().min_w_0().text_xs().bg(rgb(if position == 0 { 0x30456b } else { 0x202328 }))
                    .hover(|s| s.bg(rgb(0x394354))),
                move |this, window, cx| this.activate_settings_result(Some(index), window, cx)));
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, SettingsTab::*, matches};
    use crate::{tests::headless::{click_settings_control, desktop}};
    use gpui::{EntityInputHandler, KeyDownEvent, Keystroke, Modifiers, TestAppContext, px, size};

    #[::core::prelude::v1::test]
    fn settings_search_folds_tokens_matches_korean_and_excludes_hidden_recovery() {
        let first = |query| matches(query, false).next().map(|(_, Entry(tab, label, _))| (tab, label));
        assert_eq!(first("enVIROnMENT, VARIABLE"), Some((Agents, "Environment Variables")));
        assert_eq!(first("다운로드 폴더"), Some((Browser, "Downloads")));
        assert_eq!(first("keyboard SHORTCUT"), Some((Plugins, "Local Key Overrides")));
        assert_eq!(first("permission"), Some((Notifications, "Permission")));
        assert_eq!(first("update channel"), Some((Version, "Update Source")));
        assert_eq!(first("update"), Some((Version, "Local App")));
        assert_eq!(first("download"), Some((Browser, "Downloads")));
        assert_eq!(first("download in background"), Some((Version, "Local App")));
        assert_eq!(first("connections"), Some((Machines, "Devices")));
        assert_eq!(first("create custom profile"), Some((Browser, "Browser Profiles")));
        assert_eq!(first("use for new browsers"), Some((Browser, "Browser Profiles")));
        assert_eq!(first("remove registration"), Some((Browser, "Extensions")));
        assert_eq!(first("register unpacked mv3 folder"), Some((Browser, "Extensions")));
        assert_eq!(first("복구"), None);
        assert_eq!(matches("복구", true).next().unwrap().1.0, Recovery);
        assert_eq!(first("secret-session-value"), None);
        assert_eq!(first("!!!"), None);
    }

    #[gpui::test]
    fn settings_search_ime_click_enter_and_escape_preserve_agent_draft(cx: &mut TestAppContext) {
        let temp = tempfile::tempdir().unwrap();
        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(1000.), px(740.)));
        let input = cx.update(|window, app| view.update(app, |d, cx| {
            d.test_agents_path = Some(temp.path().join("agents.json"));
            assert!(d.open_settings_modal(Agents, window, cx));
            let agent = d.active_agent_modal_mut().unwrap();
            agent.add();
            agent.profile_mut().unwrap().env.insert("TEST_ENV".into(), "not-indexed".into());
            agent.reveal_env = true;
            d.settings_modal().unwrap().search.as_ref().unwrap().input.clone()
        }));
        cx.run_until_parked();
        click_settings_control(cx, "settings-search-input");
        cx.update(|window, app| {
            assert!(input.read(app).is_focused(window));
            input.update(app, |input, cx| {
                input.replace_and_mark_text_in_range(None, "환경", Some(2..2), window, cx);
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter escape");
        cx.update(|window, app| {
            assert!(input.read(app).is_focused(window));
            assert!(input.read(app).is_composing());
            assert!(!view.read(app).active_agent_modal().unwrap().env_open);
            input.update(app, |input, cx| input.replace_text_in_range(None, "환경 변수", window, cx));
        });
        cx.run_until_parked();
        cx.simulate_event(KeyDownEvent { keystroke: Keystroke::parse("enter").unwrap(), is_held: true });
        cx.update(|window, app| assert!(input.read(app).is_focused(window)));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_event(KeyDownEvent { keystroke: Keystroke::parse("enter").unwrap(), is_held: true });
        cx.update(|window, app| {
            let d = view.read(app);
            let agent = d.active_agent_modal().unwrap();
            assert!(d.focus.is_focused(window));
            assert!(agent.env_open && !agent.reveal_env && agent.is_dirty());
            assert!(input.read(app).value().is_empty());
        });
        click_settings_control(cx, "settings-search-input");
        cx.simulate_input("not-indexed");
        assert_eq!(cx.update(|_, app| input.read(app).value().to_owned()), "not-indexed");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, app| {
            let d = view.read(app);
            assert!(!d.settings_modal().unwrap().close_pending);
            assert!(d.focus.is_focused(window));
            assert!(d.active_agent_modal().unwrap().is_dirty());
        });

        click_settings_control(cx, "settings-search-input");
        cx.simulate_input("local app");
        cx.run_until_parked();
        click_settings_control(cx, "settings-search-result:Local App");
        cx.update(|_, app| {
            let d = view.read(app);
            assert_eq!(d.settings_modal().unwrap().tab, Version);
            assert!(d.any_agent_modal().unwrap().is_dirty());
        });
        click_settings_control(cx, "settings-close");
        assert!(cx.debug_bounds("settings-close-prompt").is_some());
        cx.update(|window, app| {
            let d = view.read(app);
            assert!(d.settings_modal().unwrap().close_pending);
            assert!(d.focus.is_focused(window) && !input.read(app).is_focused(window));
        });
    }

    #[gpui::test]
    fn settings_search_opens_devices_and_releases_focus(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(1000.), px(740.)));
        cx.update(|window, app| view.update(app, |d, cx| {
            assert!(d.open_settings_modal(Machines, window, cx));
            assert!(!d.recovery_settings_visible());
        }));
        cx.run_until_parked();
        click_settings_control(cx, "settings-search-input");
        cx.simulate_input("devices");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("settings-machine-list").is_some());
        click_settings_control(cx, "settings-search-input");
        cx.simulate_input("update");
        cx.run_until_parked();
        // Mouse-down hands focus to the page even for controls without their own focus handle.
        let pane = cx.debug_bounds("settings-machine-list").unwrap();
        cx.simulate_click(pane.center(), Modifiers::default());
        cx.update(|window, app| view.update(app, |d, cx| {
            assert!(d.focus.is_focused(window));
            assert_eq!(d.settings_modal().unwrap().tab, Machines);
            d.close_settings_modal(window, cx);
            assert!(d.settings_modal().is_none());
        }));
    }
}
