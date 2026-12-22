use super::*;

// Header, Terminal and Browser rows, then the agent list heading.
const FIRST_PROFILE_ROW: usize = 4;

#[derive(PartialEq, Eq)]
pub(super) struct SplitAnchor {
    pub(super) room: String,
    pub(super) parent: service_browser_ui::BrowserActionParent,
}

impl SplitAnchor {
    pub(super) fn capture(desktop: &Desktop) -> Option<Self> {
        let room = desktop.room()?;
        Some(Self {
            room: room.id.clone(),
            parent: service_browser_ui::BrowserActionParent::capture(
                desktop.active_machine()?, room.focused_tab()?,
            )?,
        })
    }
}

pub(super) struct SplitPicker {
    pub(super) anchor: SplitAnchor,
    pub(super) axis: SplitAxis,
    pub(super) profiles: Vec<(String, String)>,
    selected_profile: Option<usize>,
    scroll: ScrollHandle,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Cancel,
    Terminal,
    Browser,
    Agent(String),
}

impl SplitPicker {
    pub(super) fn new(
        anchor: SplitAnchor,
        axis: SplitAxis,
        profiles: Vec<(String, String)>,
    ) -> Self {
        Self {
            anchor,
            axis,
            profiles,
            selected_profile: None,
            scroll: ScrollHandle::new(),
        }
    }

    pub(super) fn key(&mut self, key: &str) -> Option<Choice> {
        match key {
            "escape" => Some(Choice::Cancel),
            "t" | "T" => Some(Choice::Terminal),
            "b" | "B" => Some(Choice::Browser),
            "enter" => match self.selected_profile {
                None => Some(Choice::Terminal),
                Some(i) => self
                    .profiles
                    .get(i)
                    .map(|(id, _)| Choice::Agent(id.clone())),
            },
            "a" | "A" if self.selected_profile.is_none() => {
                self.select_profile(0);
                None
            }
            "up" | "down" => {
                if let Some(i) = self.selected_profile
                    && !self.profiles.is_empty()
                {
                    let len = self.profiles.len();
                    let index = if key == "up" { (i + len - 1) % len } else { (i + 1) % len };
                    self.select_profile(index);
                }
                None
            }
            _ => None,
        }
    }

    fn select_profile(&mut self, index: usize) {
        self.selected_profile = Some(index);
        self.scroll.scroll_to_item(if self.profiles.is_empty() {
            FIRST_PROFILE_ROW - 1
        } else {
            FIRST_PROFILE_ROW + index
        });
    }
}

fn picker_row(
    cx: &mut Context<Desktop>,
    id: impl Into<ElementId>,
    label: impl IntoElement,
    hint: Option<&'static str>,
    selected: bool,
    action: impl Fn(&mut Desktop, &mut Window, &mut Context<Desktop>) + 'static,
) -> Stateful<Div> {
    widgets::action_button_with_style(
        cx,
        id,
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().min_w_0().truncate().child(label))
            .children(hint.map(|hint| {
                div()
                    .ml_auto()
                    .flex_none()
                    .text_xs()
                    .text_color(rgb(0xa3a8b0))
                    .child(hint)
            })),
        true,
        |row| {
            row.flex_none()
                .px_2()
                .py_1()
                .text_sm()
                .when(selected, |row| row.bg(rgb(0x394354)))
                .hover(|row| row.bg(rgb(0x3e444e)))
                .active(|row| row.bg(rgb(0x4b5463)))
        },
        action,
    )
}

impl Desktop {
    pub(super) fn split_picker_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        let Some(ActiveOverlay::SplitPicker(picker)) = self.active_overlay.as_ref() else {
            return None;
        };
        let bounds = self.split_picker_bounds()?;
        let scale = self.scale.current;
        let gutter = px(scale.px(8.));
        let width = px(scale.px(256.)).min((bounds.size.width - gutter * 2.).max(px(0.)));
        let center = bounds.center();
        let selected = picker.selected_profile;
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .px_2()
            .gap_2()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("New split"),
            )
            .child(widgets::action_button(
                cx,
                "split-picker-cancel",
                "Cancel · Esc",
                |this, window, cx| this.finish_split(Choice::Cancel, window, cx),
            ));
        let terminal = picker_row(
            cx,
            "split-picker-terminal",
            "Terminal",
            Some(if selected.is_none() { "T / Enter" } else { "T" }),
            selected.is_none(),
            |this, window, cx| this.finish_split(Choice::Terminal, window, cx),
        );
        let browser = picker_row(
            cx,
            "split-picker-browser",
            "Browser",
            Some("B"),
            false,
            |this, window, cx| this.finish_split(Choice::Browser, window, cx),
        )
        .debug_selector(|| "split-picker-browser".into());
        let mut panel = div()
            .id("split-picker-panel")
            .w_full()
            .max_h_full()
            .flex()
            .flex_col()
            .gap_1()
            .overflow_hidden()
            .overflow_y_scroll()
            .track_scroll(&picker.scroll)
            .rounded_md()
            .border_1()
            .border_color(rgb(0x464a52))
            .bg(rgb(0x252525))
            .text_color(rgb(0xf2f2f2))
            .text_sm()
            .p_1()
            .child(header)
            .child(terminal)
            .child(browser);
        if let Some(selected) = selected {
            panel = panel.child(
                div()
                    .flex_none()
                    .px_2()
                    .pt_1()
                    .text_xs()
                    .text_color(rgb(0xa3a8b0))
                    .child(if picker.profiles.is_empty() {
                        "No saved agents"
                    } else {
                        "Choose an agent"
                    }),
            );
            for (i, (id, label)) in picker.profiles.iter().enumerate() {
                let id = id.clone();
                panel = panel.child(picker_row(
                    cx,
                    ("split-picker-profile", i),
                    sanitize_display_text(label, DISPLAY_TEXT_LIMIT),
                    (i == selected).then_some("Enter"),
                    i == selected,
                    move |this, window, cx| {
                        this.finish_split(Choice::Agent(id.clone()), window, cx)
                    },
                ));
            }
        } else {
            panel = panel.child(picker_row(
                cx,
                "split-picker-agent",
                "Agent…",
                Some("A"),
                false,
                |this, _, _| {
                    if let Some(ActiveOverlay::SplitPicker(picker)) = this.active_overlay.as_mut() {
                        picker.key("a");
                    }
                },
            ));
        }
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .absolute()
                        .left(center.x - width * 0.5)
                        .top(bounds.top() + gutter)
                        .w(width)
                        .h((bounds.size.height - gutter * 2.).max(px(0.)))
                        .flex()
                        .items_center()
                        .child(panel),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::core::prelude::v1::test;

    fn picker(cx: &mut TestAppContext, profiles: &[(&str, &str)]) -> SplitPicker {
        let (view, cx) = crate::tests::headless::desktop(cx);
        SplitPicker::new(
            cx.update(|_, app| SplitAnchor::capture(view.read(app)).unwrap()),
            SplitAxis::Horizontal,
            profiles
                .iter()
                .map(|(id, label)| ((*id).into(), (*label).into()))
                .collect(),
        )
    }

    #[gpui::test]
    fn enter_defaults_to_terminal_and_escape_cancels(cx: &mut TestAppContext) {
        let mut picker = picker(cx, &[]);
        assert_eq!(picker.key("enter"), Some(Choice::Terminal));
        assert_eq!(picker.key("t"), Some(Choice::Terminal));
        assert_eq!(picker.key("escape"), Some(Choice::Cancel));
    }

    #[gpui::test]
    fn b_is_the_only_browser_shortcut_before_and_after_entering_agent_list(cx: &mut TestAppContext) {
        let mut picker = picker(cx, &[("first", "First")]);
        assert_eq!(picker.key("b"), Some(Choice::Browser));
        assert_eq!(picker.key("e"), None);
        assert_eq!(picker.key("a"), None);
        assert_eq!(picker.key("B"), Some(Choice::Browser));
        assert_eq!(picker.key("E"), None);
        assert_eq!(picker.key("enter"), Some(Choice::Agent("first".into())));
    }

    #[gpui::test]
    fn clicking_browser_dispatches_browser_instead_of_a_terminal_split(cx: &mut TestAppContext) {
        let (view, cx) = crate::tests::headless::desktop(cx);
        cx.run_until_parked();
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                // Exercise the Browser dispatch without starting a browser process.
                d.room_mut().unwrap().focused_tab_mut().unwrap().runtime =
                    TabRuntimeState::StoppedAfterReboot;
                d.split_focused(SplitAxis::Horizontal);
                assert!(d.split_picker_bounds().is_some());
                cx.notify();
            });
        });
        cx.run_until_parked();
        let browser = cx.debug_bounds("split-picker-browser").unwrap();
        cx.simulate_click(browser.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert!(d.active_overlay.is_none());
            assert!(d.test_launch_requests.is_empty());
            assert_eq!(d.notice.as_deref(), Some("Browser needs a running parent session"));
        });
    }

    #[gpui::test]
    fn arrows_wrap_and_enter_returns_the_selected_profile_id(cx: &mut TestAppContext) {
        let mut picker = picker(cx, &[("first", "First"), ("second", "Second")]);
        assert_eq!(picker.key("a"), None);
        assert_eq!(picker.key("enter"), Some(Choice::Agent("first".into())));
        assert_eq!(picker.key("up"), None);
        assert_eq!(picker.key("enter"), Some(Choice::Agent("second".into())));
        assert_eq!(picker.key("down"), None);
        assert_eq!(picker.key("enter"), Some(Choice::Agent("first".into())));
    }

    #[gpui::test]
    fn empty_agent_list_keeps_cancel_and_terminal_available(cx: &mut TestAppContext) {
        let mut picker = picker(cx, &[]);
        assert_eq!(picker.key("a"), None);
        assert_eq!(picker.key("down"), None);
        assert_eq!(picker.key("up"), None);
        assert_eq!(picker.key("enter"), None);
        assert_eq!(picker.key("t"), Some(Choice::Terminal));
        assert_eq!(picker.key("escape"), Some(Choice::Cancel));
    }
}
