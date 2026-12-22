use super::*;
use crate::{Desktop, HostTransport, SettingsTab, sanitize_display_text, stable_elem_id};
use gpui::{prelude::*, *};
use std::{path::Path, rc::Rc};

mod name_input;
pub(crate) use name_input::NameInput;

const STORE: &str = "https://chromewebstore.google.com/";

pub(crate) struct Panel {
    path: PathBuf,
    config: Result<Config, String>,
    target: Target,
    history: Result<Vec<String>, String>,
    notice: Option<String>,
    name: Option<(Option<String>, Entity<NameInput>)>,
    confirm_remove: bool,
    picker: Option<Rc<()>>,
    scroll: ScrollHandle,
}

#[derive(Clone, Copy)]
enum Picker {
    Download,
    Extension,
}

impl Panel {
    pub(crate) fn load() -> Self {
        match config_path() {
            Ok(path) => Self::at(path),
            Err(error) => Self {
                config: Err(format!("Could not locate Browser settings: {error}")),
                ..Self::at(PathBuf::new())
            },
        }
    }

    pub(super) fn at(path: PathBuf) -> Self {
        Self {
            config: Config::load(&path),
            path,
            target: Target::Common,
            history: Ok(Vec::new()),
            notice: None,
            name: None,
            confirm_remove: false,
            picker: None,
            scroll: ScrollHandle::new(),
        }
    }

    pub(crate) fn leave_with_draft(&mut self) -> bool {
        self.picker = None;
        self.confirm_remove = false;
        self.name.is_some()
    }

    pub(crate) fn reveal_section(&self, label: &str) {
        let section = match label {
            "Downloads" => 1,
            "Download history" if self.target.key().is_some() => 2,
            "Extensions" if self.target.key().is_some() => 3,
            _ => 0,
        };
        self.scroll.scroll_to_top_of_item(section);
    }

    pub(crate) fn focus_name(&self, window: &mut Window, cx: &App) -> bool {
        if let Some((_, input)) = &self.name {
            input.read(cx).focus(window);
            true
        } else {
            false
        }
    }

    fn change(&mut self, edit: impl FnOnce(&mut Config, &Target) -> Result<(), String>) -> bool {
        match Config::change(&self.path, |config| edit(config, &self.target)) {
            Ok(config) => {
                self.config = Ok(config);
                self.notice = None;
                true
            }
            Err(error) => {
                self.notice = Some(error);
                false
            }
        }
    }

    fn inspect(&mut self, target: Target) {
        self.target = target;
        self.notice = None;
        self.name = None;
        self.confirm_remove = false;
        self.refresh_history();
    }

    fn refresh_history(&mut self) {
        self.history = self.target.key().map_or(Ok(Vec::new()), |key| {
            history_dir()
                .and_then(|dir| history(&dir, &key))
                .map_err(|e| format!("Could not read download history: {e}"))
        });
    }
}

fn title(text: impl Into<SharedString>) -> Div {
    let text: SharedString = text.into();
    div().font_weight(FontWeight::SEMIBOLD).child(text)
}

fn help(text: impl Into<SharedString>) -> Div {
    let text: SharedString = text.into();
    div().text_xs().text_color(rgb(0xb6bbc1)).child(text)
}

fn row() -> Div {
    div().flex().flex_wrap().items_center().gap_2()
}

fn setting_row() -> Div {
    div().flex().flex_col().gap_1().p_2().rounded_sm().bg(rgb(0x1b1e23))
}

fn problem(text: impl Into<SharedString>) -> Div {
    help(text).text_color(rgb(0xffad9a))
}

fn section() -> Div {
    div()
        .flex()
        .flex_none()
        .flex_col()
        .gap_1()
        .pt_2()
        .border_t_1()
        .border_color(rgb(0x323740))
}

impl Desktop {
    pub(crate) fn browser_name_owns_input(&self, window: &Window, cx: &App) -> bool {
        self.settings_modal()
            .filter(|settings| settings.tab == SettingsTab::Browser)
            .and_then(|settings| settings.browser.as_ref()?.name.as_ref())
            .is_some_and(|(_, input)| input.read(cx).is_focused(window))
    }

    fn browser_panel_mut(&mut self) -> Option<&mut Panel> {
        self.settings_modal_mut()
            .filter(|s| s.tab == SettingsTab::Browser)?
            .browser
            .as_mut()
    }

    fn local_browser_room(&self) -> Option<(Target, String)> {
        let machine = self.machine(&self.active_host_id)?;
        let room_id = self.active_room_id.as_ref()?;
        if !matches!(machine.profile.transport, HostTransport::Local { .. }) {
            return None;
        }
        let room = machine
            .rooms
            .iter()
            .find(|room| &room.id == room_id && room.is_selectable())?;
        Some((Target::workspace(&room.id), room.label()))
    }

    fn pick_browser_folder(&mut self, picker: Picker, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.browser_panel_mut().filter(|p| p.picker.is_none()) else {
            return;
        };
        let token = Rc::new(());
        panel.picker = Some(token.clone());
        let target = panel.target.clone();
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                match picker {
                    Picker::Download => "Choose a download folder",
                    Picker::Extension => "Choose an unpacked extension folder",
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |desktop, cx| {
            let result = picked.await.ok().and_then(Result::ok)
                .ok_or_else(|| "Could not open the folder chooser.".to_string());
            let chosen = match result {
                Ok(Some(mut paths)) => paths.pop().map(Ok),
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            };
            let edit = match chosen {
                Some(Ok(path)) => Some(cx.background_executor().spawn(async move {
                    match picker {
                        Picker::Download => selected_folder(path).map(Chosen::Download),
                        Picker::Extension => Extension::inspect(path).map(Chosen::Extension),
                    }
                }).await),
                Some(Err(error)) => Some(Err(error)),
                None => None,
            };
            let _ = cx.update(|window, app| desktop.update(app, |this, cx| {
                let local = this.local_browser_room();
                let Some(panel) = this.browser_panel_mut()
                    .filter(|p| p.picker.as_ref().is_some_and(|p| Rc::ptr_eq(p, &token))) else { return; };
                panel.picker = None;
                if panel.target == target && target_available(&target, local.as_ref()) {
                    match edit {
                        Some(Ok(Chosen::Download(path))) => { panel.change(move |config, target| {
                            config.prefs_mut(target)?.folder = Some(path);
                            Ok(())
                        }); }
                        Some(Ok(Chosen::Extension(extension))) => { panel.change(move |config, target| {
                            let extensions = &mut config.profile_mut(target)?.extensions;
                            if extensions.iter().any(|e| e.folder == extension.folder) {
                                return Err("This extension folder is already registered for this profile.".into());
                            }
                            extensions.push(extension);
                            Ok(())
                        }); }
                        Some(Err(error)) => panel.notice = Some(error),
                        None => {}
                    }
                }
                if !this.settings_search_owns_input(window, cx) && !this.browser_name_owns_input(window, cx) {
                    this.focus.focus(window);
                }
                cx.notify();
            }));
        }).detach();
    }

    pub(crate) fn open_browser_settings_panel(
        &self,
        panel: &Panel,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let body = div().id("settings-browser-scroll").debug_selector(|| "settings-browser-scroll".into())
            .min_h_0().min_w_0().flex_1().overflow_y_scroll().track_scroll(&panel.scroll)
            .pr_1().flex().flex_col().gap_2();
        let config = match &panel.config {
            Ok(config) => config,
            Err(error) => {
                return body.child(setting_row().child(problem(error.clone())).child(row().child(Self::action_button(
                    cx,
                    "browser-retry",
                    "Reload settings",
                    |this, _, _| {
                        if let Some(panel) = this.browser_panel_mut() {
                            *panel = Panel::load();
                        }
                    },
                ))));
            }
        };
        let local = self.local_browser_room();
        let mut choices = row();
        for (target, label) in [
            (Target::Common, "Common defaults"),
            (Target::Default, "Default"),
            (Target::Incognito, "Incognito"),
        ] {
            choices = choices.child(Self::browser_profile_choice(
                panel,
                target,
                label.into(),
                cx,
            ));
        }
        if let Some((target, _)) = &local {
            choices = choices.child(Self::browser_profile_choice(
                panel,
                target.clone(),
                "Workspace".into(),
                cx,
            ));
        }
        for (id, custom) in &config.custom {
            choices = choices.child(Self::browser_profile_choice(
                panel,
                Target::Custom(id.clone()),
                format!("Custom: {}", custom.name),
                cx,
            ));
        }
        let selected = match &config.selected {
            Selection::Default => "Default".into(),
            Selection::Workspace => "Workspace (each local room has its own profile)".into(),
            Selection::Custom(id) => format!("Custom: {}", config.custom[id].name),
            Selection::Incognito => "Incognito".into(),
        };
        let mut profiles = div().flex().flex_col().gap_2().flex_none()
            .child(setting_row()
                .debug_selector(|| "browser-launch-profile".into())
                .child(row().justify_between().child(title("New browsers")).child(div().text_color(rgb(0x8db7ff)).child(selected)))
                .child(help("Only new local Fast browsers outside worktrees use this profile. Requires CEF on Apple silicon debug builds.")))
            .child(title("Profiles"))
            .child(choices)
            .when(local.is_none(), |d| d.child(help("Open a local room to edit its Workspace profile.")))
            .child(row().child(Self::action_button_with_style(
                cx,
                "browser-custom-add",
                "Create custom profile…",
                panel.name.is_none(),
                |b| {
                    Self::primary_action(b.debug_selector(|| "browser-custom-add".into()), panel.name.is_none())
                },
                |this, window, cx| this.begin_browser_name(None, String::new(), window, cx),
            )));
        if let Some((_, input)) = &panel.name {
            let input = input.clone();
            profiles = profiles.child(
                section()
                    .child(title(if panel.name.as_ref().is_some_and(|(id, _)| id.is_some()) {
                        "Rename custom profile"
                    } else {
                        "New custom profile"
                    }))
                    .child(help("Save or cancel before switching profiles."))
                    .child(input.clone())
                    .child(
                        row()
                            .child(Self::action_button_with_style(
                                cx,
                                "browser-name-save",
                                "Save name",
                                true,
                                |b| {
                                    b.debug_selector(|| "browser-name-save".into())
                                        .hover(|s| s.bg(rgb(0x394354)))
                                },
                                |this, window, cx| this.save_browser_name(window, cx),
                            ))
                            .child(Self::action_button(
                                cx,
                                "browser-name-cancel",
                                "Cancel",
                                |this, window, _| {
                                    if let Some(panel) = this.browser_panel_mut() {
                                        panel.name = None;
                                        panel.notice = None;
                                    }
                                    this.focus.focus(window);
                                },
                            )),
                    ),
            );
        }
        if let Some(message) = &panel.notice {
            profiles = profiles.child(problem(message.clone()));
        }
        let target = &panel.target;
        if !target_available(target, local.as_ref()) {
            return body.child(profiles.child(problem("The Workspace room changed. Select the current room’s Workspace profile to continue.")));
        }
        let label = match target {
            Target::Common => "Common defaults".into(),
            Target::Default => "Default profile".into(),
            Target::Workspace(_) => format!(
                "Workspace: {}",
                local.as_ref().expect("local room checked").1
            ),
            Target::Custom(id) => format!("Custom: {}", config.custom[id].name),
            Target::Incognito => "Incognito".into(),
        };
        let mut profile = section().child(title(format!("Editing: {label}")));
        if let Some(selection) = target.selection() {
            if selection != config.selected {
                profile = profile.child(row().child(Self::action_button(
                    cx,
                    "browser-use-profile",
                    "Use for new browsers",
                    move |this, _, _| {
                        if let Some(panel) = this.browser_panel_mut() {
                            panel.change(|config, _| {
                                config.selected = selection.clone();
                                Ok(())
                            });
                        }
                    },
                )));
            }
        } else {
            profile = profile.child(help("Profiles inherit these values unless overridden. Select a persistent profile above to see download history and extensions."));
        }
        if *target == Target::Incognito {
            profile = profile.child(help("No download history or registered extensions. Downloaded files stay on disk."));
        }
        if let Target::Custom(id) = target {
            let id = id.clone();
            let name = config.custom[&id].name.clone();
            profile = profile.child(
                row()
                    .child(Self::action_button_with_style(
                        cx,
                        "browser-custom-rename",
                        "Rename…",
                        panel.name.is_none(),
                        |b| b.when(panel.name.is_none(), |b| b.hover(|s| s.bg(rgb(0x394354))))
                            .when(panel.name.is_some(), |b| b.text_color(rgb(0x9298a0))),
                        move |this, window, cx| {
                            this.begin_browser_name(Some(id.clone()), name.clone(), window, cx);
                        },
                    ))
                    .child(Self::action_button_with_style(
                        cx,
                        "browser-custom-remove",
                        "Remove profile…",
                        panel.name.is_none(),
                        |b| b.when(panel.name.is_none(), |b| b.hover(|s| s.bg(rgb(0x394354))))
                            .when(panel.name.is_some(), |b| b.text_color(rgb(0x9298a0))),
                        |this, _, _| {
                            if let Some(panel) = this.browser_panel_mut().filter(|p| p.name.is_none()) {
                                panel.confirm_remove = true;
                            }
                        },
                    )),
            );
            if panel.confirm_remove {
                profile = profile.child(help("Remove this profile from settings? Its browser data and downloads stay on disk."))
                    .child(row().child(Self::action_button(cx, "browser-custom-confirm", "Remove from settings", |this, _, _| {
                        if let Some(panel) = this.browser_panel_mut() && panel.change(|config, target| {
                            if let Target::Custom(id) = target {
                                config.custom.remove(id);
                                if config.selected == Selection::Custom(id.clone()) { config.selected = Selection::Incognito; }
                            }
                            Ok(())
                        }) { panel.inspect(Target::Common); }
                    })).child(Self::action_button(cx, "browser-custom-cancel", "Cancel", |this, _, _| {
                        if let Some(panel) = this.browser_panel_mut() { panel.confirm_remove = false; }
                    })));
            }
        }
        body.child(profiles.child(profile))
            .child(Self::browser_downloads(panel, config, cx))
            .when(target.key().is_some(), |body| {
                body.child(Self::browser_history(panel, cx))
                    .child(Self::browser_extensions(panel, config, cx))
            })
    }

    fn browser_profile_choice(
        panel: &Panel,
        target: Target,
        label: String,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = panel.target == target;
        let id = match &target {
            Target::Common => "common",
            Target::Default => "default",
            Target::Incognito => "incognito",
            Target::Workspace(_) => "workspace",
            Target::Custom(id) => id,
        };
        let enabled = !selected && panel.name.is_none();
        let selector = format!("browser-profile:{id}");
        Self::action_button_with_style(
            cx,
            stable_elem_id("browser-profile", &[id]),
            div().truncate().child(label),
            enabled,
            |b| b.debug_selector(move || selector).max_w_full().min_w_0().px_2().py_1()
                .when(selected, |b| b.bg(rgb(0x30456b)).text_color(rgb(0xdef0ff)).font_weight(FontWeight::SEMIBOLD))
                .when(enabled, |b| b.bg(rgb(0x1b1e23)).hover(|s| s.bg(rgb(0x394354))))
                .when(!selected && !enabled, |b| b.text_color(rgb(0x9298a0))),
            move |this, window, _| {
                if let Some(panel) = this.browser_panel_mut().filter(|p| p.name.is_none() && p.target != target) {
                    panel.inspect(target.clone());
                    this.focus.focus(window);
                }
            },
        )
    }

    fn begin_browser_name(
        &mut self,
        id: Option<String>,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.browser_panel_mut().filter(|p| p.name.is_none()) else { return; };
        let focus = cx.focus_handle();
        let input = cx.new(|_| NameInput::new(name, focus.clone()));
        panel.notice = None;
        panel.confirm_remove = false;
        panel.name = Some((id, input));
        focus.focus(window);
    }

    fn save_browser_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.browser_panel_mut() else {
            return;
        };
        let Some((id, input)) = &panel.name else {
            return;
        };
        let name = input.read(cx).value().to_owned();
        let create = id.is_none();
        let id = match id.clone() {
            Some(id) => id,
            None => {
                let mut nonce = [0; 32];
                if let Err(error) = ddg_agents_proto::id::fill_csprng(&mut nonce) {
                    panel.notice = Some(format!("Could not create a profile ID: {error}"));
                    return;
                }
                key(b"custom-id", &nonce)
            }
        };
        if panel.change(|config, _| config.name_custom(&id, &name, create)) {
            panel.inspect(Target::Custom(id));
            self.focus.focus(window);
        }
    }

    fn browser_downloads(panel: &Panel, config: &Config, cx: &mut Context<Self>) -> Div {
        let target = &panel.target;
        let common = *target == Target::Common;
        let fallback = if common {
            "System default"
        } else {
            "Inherited from Common defaults"
        };
        let reset_label = if common {
            "Use system default"
        } else {
            "Inherit common default"
        };
        let (ask, ask_set) = config.ask(target);
        let mut folder = setting_row().child(title("Download folder"));
        let folder_set = match config.folder(target) {
            Ok((path, set)) => {
                folder = folder
                    .child(div().text_xs().child(display_path(&path)))
                    .child(help(if set { "Set here" } else { fallback }));
                set
            }
            Err(error) => {
                folder = folder.child(problem(error));
                false
            }
        };
        let folder = folder.child(
                row()
                    .child(Self::action_button_with_style(
                        cx,
                        "browser-download-folder",
                        "Choose folder…",
                        panel.picker.is_none(),
                        |b| b.when(panel.picker.is_none(), |b| b.hover(|s| s.bg(rgb(0x394354))))
                            .when(panel.picker.is_some(), |b| b.text_color(rgb(0x9298a0))),
                        |this, window, cx| this.pick_browser_folder(Picker::Download, window, cx),
                    ))
                    .when(folder_set, |r| {
                        r.child(Self::action_button(
                            cx,
                            "browser-folder-reset",
                            reset_label,
                            |this, _, _| {
                                if let Some(panel) = this.browser_panel_mut() {
                                    panel.change(|config, target| {
                                        config.prefs_mut(target)?.folder = None;
                                        Ok(())
                                    });
                                }
                            },
                        ))
                    }),
            );
        let prompt = setting_row()
            .child(title("Ask where to save each file"))
            .child(help(if ask_set { "Set here" } else { fallback }))
            .child(row()
                    .children([true, false].into_iter().map(|value| {
                        Self::action_button_with_style(
                            cx,
                            if value {
                                "browser-ask-on"
                            } else {
                                "browser-ask-off"
                            },
                            if value {
                                "Ask each time"
                            } else {
                                "Save to folder"
                            },
                            true,
                            |b| Self::segmented_choice(b, ask == value, true, 0x394354),
                            move |this, _, _| {
                                if let Some(panel) = this.browser_panel_mut() {
                                    panel.change(|config, target| {
                                        config.prefs_mut(target)?.ask = Some(value);
                                        Ok(())
                                    });
                                }
                            },
                        )
                    }))
                    .when(ask_set, |r| {
                        r.child(Self::action_button(
                            cx,
                            "browser-ask-reset",
                            reset_label,
                            |this, _, _| {
                                if let Some(panel) = this.browser_panel_mut() {
                                    panel.change(|config, target| {
                                        config.prefs_mut(target)?.ask = None;
                                        Ok(())
                                    });
                                }
                            },
                        ))
                    })
            );
        section().debug_selector(|| "browser-downloads".into()).child(title("Downloads"))
            .when(panel.picker.is_some(), |d| d.child(help("Waiting for folder selection…")))
            .child(folder).child(prompt)
    }

    fn browser_history(panel: &Panel, cx: &mut Context<Self>) -> Div {
        let mut section = section().child(
            row()
                .child(title("Download history"))
                .child(Self::action_button(
                    cx,
                    "browser-history-refresh",
                    "Refresh",
                    |this, _, _| {
                        if let Some(panel) = this.browser_panel_mut() {
                            panel.refresh_history();
                        }
                    },
                ))
                .when(!matches!(&panel.history, Ok(h) if h.is_empty()), |r| {
                    r.child(Self::action_button(
                        cx,
                        "browser-history-clear",
                        "Clear history",
                        |this, _, _| {
                            if let Some(panel) = this.browser_panel_mut()
                                && let Some(key) = panel.target.key()
                            {
                                panel.notice = history_dir()
                                    .and_then(|dir| clear_history(&dir, &key))
                                    .err()
                                    .map(|e| format!("Could not clear download history: {e}"));
                                panel.refresh_history();
                            }
                        },
                    ))
                }),
        );
        section = section.child(help("Clearing history does not delete downloaded files."));
        match &panel.history {
            Err(error) => section.child(problem(error.clone())),
            Ok(history) if history.is_empty() => section.child(help("No completed downloads.")),
            Ok(history) => section.children(
                history
                    .iter()
                    .map(|path| help(display_path(Path::new(path)))),
            ),
        }
    }

    fn browser_extensions(panel: &Panel, config: &Config, cx: &mut Context<Self>) -> Div {
        let mut section = section().child(title("Extensions"))
            .child(help("Register folders for this profile. This CEF build cannot activate extensions."))
            .child(row().child(Self::action_button_with_style(cx, "browser-extension-add", "Register unpacked MV3 folder…",
                panel.picker.is_none(), |b| b.when(panel.picker.is_none(), |b| b.hover(|s| s.bg(rgb(0x394354))))
                    .when(panel.picker.is_some(), |b| b.text_color(rgb(0x9298a0))),
                |this, window, cx| this.pick_browser_folder(Picker::Extension, window, cx)))
            .child(Self::action_button(cx, "browser-extension-store", "Open Chrome Web Store", |_, _, cx| cx.open_url(STORE))));
        if let Some(profile) = config.profile(&panel.target) {
            for extension in &profile.extensions {
                let folder = extension.folder.clone();
                let id = stable_elem_id(
                    "browser-extension-remove",
                    &[folder.to_str().expect("validated UTF-8 path")],
                );
                section = section
                    .child(
                        row()
                            .child(sanitize_display_text(&extension.name, 120))
                            .child(help(format!(
                                "{} · Registered, not active",
                                extension.version
                            )))
                            .child(Self::action_button(
                                cx,
                                id,
                                "Remove registration",
                                move |this, _, _| {
                                    if let Some(panel) = this.browser_panel_mut() {
                                        panel.change(|config, target| {
                                            config
                                                .profile_mut(target)?
                                                .extensions
                                                .retain(|e| e.folder != folder);
                                            Ok(())
                                        });
                                    }
                                },
                            )),
                    )
                    .child(help(display_path(&extension.folder)));
            }
        }
        section
    }
}

enum Chosen {
    Download(PathBuf),
    Extension(Extension),
}

fn target_available(target: &Target, local: Option<&(Target, String)>) -> bool {
    !matches!(target, Target::Workspace(_)) || local.is_some_and(|(current, _)| current == target)
}

pub(super) fn display_path(path: &Path) -> String {
    use std::fmt::Write;
    let path = path.to_str().expect("validated UTF-8 path");
    let mut label = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '\\' => label.push_str("\\\\"),
            c if c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                let _ = write!(label, "\\u{{{:x}}}", c as u32);
            }
            c => label.push(c),
        }
    }
    label
}
