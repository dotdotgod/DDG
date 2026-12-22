use crate::ui_scale::UiScale;
use ddg_agents_proto::host::MAX_TABS_PER_ROOM;
use ddg_agents_transport::agent::AgentsConfig;
use gpui::{Bounds, Keystroke, Modifiers, Pixels, Size, point, px, size};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabAddMenuItemId {
    Terminal,
    Agent(String),
    MoreLaunchOptions,
    PluginCommands,
    Browser,
    AgentSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabAddMenuRow {
    pub id: TabAddMenuItemId,
    pub enabled: bool,
    pub digit: Option<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TabAddMenuCommand {
    None,
    Close,
    Activate(TabAddMenuItemId),
}

#[derive(Debug)]
pub struct TabAddMenu {
    pub host_id: String,
    pub room_id: String,
    pub connection: (String, u64),
    pub selected: Option<TabAddMenuItemId>,
    pub presented_rows: Vec<TabAddMenuRow>,
}

pub fn menu_rows(
    agents: &AgentsConfig,
    agent_error: bool,
    connected: bool,
    tab_count: usize,
) -> Vec<TabAddMenuRow> {
    use TabAddMenuItemId::*;
    let enabled = connected && tab_count < MAX_TABS_PER_ROOM;
    let mut rows = vec![TabAddMenuRow {
        id: Terminal,
        enabled,
        digit: None,
    }];
    if !agent_error {
        let default = agents.default_agent_id.as_deref();
        let profiles = agents.agents.iter();
        rows.extend(
            profiles
                .clone()
                .filter(|p| Some(p.id.as_str()) == default)
                .chain(profiles.filter(|p| Some(p.id.as_str()) != default))
                .enumerate()
                .map(|(i, p)| TabAddMenuRow {
                    id: Agent(p.id.clone()),
                    enabled,
                    digit: (enabled && i < 9).then_some((i + 1) as u8),
                }),
        );
    }
    rows.extend([MoreLaunchOptions, AgentSettings].map(|id| TabAddMenuRow {
        id,
        enabled: true,
        digit: None,
    }));
    rows
}

impl TabAddMenu {
    pub fn open(
        host_id: String,
        room_id: String,
        connection: (String, u64),
        rows: &[TabAddMenuRow],
    ) -> Self {
        let mut menu = Self {
            host_id,
            room_id,
            connection,
            selected: None,
            presented_rows: Vec::new(),
        };
        menu.normalize_selection(rows);
        menu
    }

    fn normalize_selection(&mut self, rows: &[TabAddMenuRow]) {
        if !rows
            .iter()
            .any(|row| row.enabled && Some(&row.id) == self.selected.as_ref())
        {
            self.selected = rows
                .iter()
                .find(|row| row.enabled)
                .map(|row| row.id.clone());
        }
    }

    pub fn present(&mut self, rows: Vec<TabAddMenuRow>) {
        self.normalize_selection(&rows);
        self.presented_rows = rows;
    }

    pub fn key(
        &mut self,
        key: &Keystroke,
        held: bool,
        live: Vec<TabAddMenuRow>,
    ) -> TabAddMenuCommand {
        use TabAddMenuCommand::*;
        if key.modifiers != Modifiers::default() {
            return None;
        }
        match key.key.as_str() {
            "escape" if !held => Close,
            "up" | "down" | "home" | "end"
                if !held || matches!(key.key.as_str(), "up" | "down") =>
            {
                self.normalize_selection(&live);
                let rows: Vec<_> = live.iter().filter(|row| row.enabled).collect();
                if let Some(i) = rows
                    .iter()
                    .position(|row| Some(&row.id) == self.selected.as_ref())
                {
                    let len = rows.len();
                    let next = match key.key.as_str() {
                        "up" => (i + len - 1) % len,
                        "down" => (i + 1) % len,
                        "home" => 0,
                        _ => len - 1,
                    };
                    self.selected = Some(rows[next].id.clone());
                }
                None
            }
            input if !held => {
                let digit = match input.as_bytes() {
                    [n @ b'1'..=b'9'] => Some(n - b'0'),
                    _ => Option::None,
                };
                if input != "enter" && digit.is_none() {
                    return None;
                }
                let id = self
                    .presented_rows
                    .iter()
                    .find(|row| {
                        row.enabled
                            && if digit.is_some() {
                                row.digit == digit
                            } else {
                                Some(&row.id) == self.selected.as_ref()
                            }
                    })
                    .filter(|shown| {
                        live.iter().any(|row| {
                            row.id == shown.id
                                && row.enabled
                                && (digit.is_none() || row.digit == digit)
                        })
                    })
                    .map(|row| row.id.clone());
                if let Some(id) = id {
                    Activate(id)
                } else {
                    self.present(live);
                    None
                }
            }
            _ => None,
        }
    }
}

pub struct PopoverLayout {
    pub panel: Bounds<Pixels>,
    pub agent_list_h: Pixels,
}

pub fn compute_popover_origin(
    anchor: Option<Bounds<Pixels>>,
    viewport: Size<Pixels>,
    scale: UiScale,
    tab_bar_h: f32,
    fixed_h: f32,
    list_h: f32,
) -> PopoverLayout {
    let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
    let mx = scale.px(8.).min(vw / 2.);
    let my = scale.px(8.).min(vh / 2.);
    let gap = scale.px(4.);
    let w = scale.px(252.).min(vw - 2. * mx);
    let right = (vw - w - mx).max(mx);
    let x = anchor.map_or(right, |a| (f32::from(a.right()) - w).clamp(mx, right));
    let top = anchor.map_or(tab_bar_h, |a| f32::from(a.bottom())) + gap;
    let max_list = list_h.min(scale.px(240.));
    let min_list = max_list
        .min(scale.px(72.))
        .min((vh - 2. * my - fixed_h).max(0.));
    let list = (vh - top - my - fixed_h).clamp(min_list, max_list);
    // If the fixed sections don't fit, the whole panel scrolls instead.
    let h = (fixed_h + list).min(vh - 2. * my);
    let y = top.clamp(my, (vh - h - my).max(my));
    PopoverLayout {
        panel: Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        },
        agent_list_h: px(if h < fixed_h {
            max_list.min((h - 2. * (scale.px(4.) + 1.)).max(0.))
        } else {
            list
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TabAddMenuCommand::{Activate, Close};
    use TabAddMenuItemId::*;
    use ddg_agents_transport::agent::AgentProfile;

    fn config(count: usize) -> AgentsConfig {
        AgentsConfig {
            default_agent_id: count.checked_sub(1).map(|i| i.to_string()),
            agents: (0..count)
                .map(|i| AgentProfile {
                    id: i.to_string(),
                    label: i.to_string(),
                    argv: vec!["agent".into()],
                    default_cwd: None,
                    env: Default::default(),
                    icon: None,
                    host_overrides: Default::default(),
                })
                .collect(),
            ..AgentsConfig::default()
        }
    }

    fn open(rows: &[TabAddMenuRow]) -> TabAddMenu {
        let mut menu = TabAddMenu::open(
            "local".into(),
            "room".into(),
            ("host".into(), 1),
            rows,
        );
        menu.present(rows.to_vec());
        menu
    }

    fn key(menu: &mut TabAddMenu, key: &str, rows: &[TabAddMenuRow]) -> TabAddMenuCommand {
        menu.key(&Keystroke::parse(key).unwrap(), false, rows.to_vec())
    }

    #[test]
    fn ut_menu_01_rows() {
        for n in [0usize, 1, 9, 10, 128] {
            let rows = menu_rows(&config(n), false, true, 1);
            assert_eq!(rows.len(), n + 3);
            let ids = (0..n).rev().take(1).chain(0..n.saturating_sub(1));
            for (i, (row, id)) in rows[1..1 + n].iter().zip(ids).enumerate() {
                assert_eq!(row.id, Agent(id.to_string()));
                assert_eq!(row.digit, (i < 9).then_some(i as u8 + 1));
            }
            assert_eq!(rows[0].id, Terminal);
            assert_eq!(rows[n + 1].id, MoreLaunchOptions);
            assert_eq!(rows[n + 2].id, AgentSettings);
        }
    }

    #[test]
    fn ut_menu_02_availability() {
        for (connected, count, enabled) in [(true, 15, true), (true, 16, false), (false, 1, false)]
        {
            for (profiles, error) in [(1, false), (0, false), (1, true)] {
                let rows = menu_rows(&config(profiles), error, connected, count);
                assert_eq!(rows.len(), 3 + if error { 0 } else { profiles });
                let (direct, footer) = rows.split_at(rows.len() - 2);
                assert!(direct.iter().all(|row| row.enabled == enabled));
                assert_eq!(
                    rows.iter().filter_map(|row| row.digit).count(),
                    usize::from(enabled && profiles == 1 && !error)
                );
                assert!(footer.iter().all(|row| row.enabled && row.digit.is_none()));
            }
        }
    }

    #[test]
    fn ut_menu_03_navigation() {
        let rows = menu_rows(&config(2), false, false, 1);
        let mut menu = open(&rows);
        assert_eq!(menu.selected, Some(MoreLaunchOptions));
        for (input, selected) in [
            ("up", AgentSettings),
            ("down", MoreLaunchOptions),
            ("end", AgentSettings),
            ("home", MoreLaunchOptions),
        ] {
            assert_eq!(key(&mut menu, input, &rows), TabAddMenuCommand::None);
            assert_eq!(menu.selected, Some(selected));
        }
        assert_eq!(key(&mut menu, "enter", &rows), Activate(MoreLaunchOptions));
        assert_eq!(key(&mut menu, "escape", &rows), Close);
    }

    #[test]
    fn ut_menu_04_digits() {
        let rows = menu_rows(&config(1), false, true, 1);
        let mut menu = open(&rows);
        assert_eq!(key(&mut menu, "1", &rows), Activate(Agent("0".into())));
        for input in ["0", "2", "shift-1", "alt-1", "ctrl-1"] {
            assert_eq!(key(&mut menu, input, &rows), TabAddMenuCommand::None);
        }
        let offline = menu_rows(&config(1), false, false, 1);
        assert_eq!(key(&mut menu, "1", &offline), TabAddMenuCommand::None);
        assert_eq!(key(&mut menu, "1", &offline), TabAddMenuCommand::None);
    }

    #[test]
    fn ut_menu_05_stale_rows() {
        let mut config = config(3);
        let initial = menu_rows(&config, false, true, 1);
        let mut menu = open(&initial);
        key(&mut menu, "down", &initial);
        config.default_agent_id = Some("0".into());
        let reordered = menu_rows(&config, false, true, 1);
        assert_eq!(key(&mut menu, "1", &reordered), TabAddMenuCommand::None);
        assert_eq!(menu.selected, Some(Agent("2".into())));
        assert_eq!(
            key(&mut menu, "enter", &reordered),
            Activate(Agent("2".into()))
        );
        config.agents.pop();
        let deleted = menu_rows(&config, false, true, 1);
        assert_eq!(key(&mut menu, "enter", &deleted), TabAddMenuCommand::None);
        assert_eq!(menu.selected, Some(Terminal));
        assert_eq!(key(&mut menu, "enter", &deleted), Activate(Terminal));
        let full = menu_rows(&config, false, true, 16);
        assert_eq!(key(&mut menu, "enter", &full), TabAddMenuCommand::None);
        assert_eq!(menu.selected, Some(MoreLaunchOptions));
    }

    #[test]
    fn ut_menu_06_layout() {
        let anchor = Bounds {
            origin: point(px(600.), px(18.)),
            size: size(px(20.), px(20.)),
        };
        for pct in [50, 100, 200] {
            let scale = UiScale::from_percent(pct);
            let fixed = scale.px(110.);
            let normal = compute_popover_origin(
                Some(anchor),
                size(px(850.), px(1000.)),
                scale,
                40.,
                fixed,
                1000.,
            );
            assert_eq!(normal.panel.right(), anchor.right());
            assert_eq!(normal.panel.top(), anchor.bottom() + px(scale.px(4.)));
            assert_eq!(normal.agent_list_h, px(scale.px(240.)));
            let low = compute_popover_origin(
                Some(anchor),
                size(px(850.), px(45. + fixed + scale.px(72.))),
                scale,
                40.,
                fixed,
                1000.,
            );
            assert!(low.agent_list_h < normal.agent_list_h);
            assert!(low.panel.top() <= normal.panel.top());
            for a in [Some(anchor), None] {
                let tiny =
                    compute_popover_origin(a, size(px(100.), px(44.)), scale, 40., fixed, 1000.);
                assert_eq!(tiny.panel.left(), px(scale.px(8.)));
                assert_eq!(tiny.panel.right(), px(100. - scale.px(8.)));
                assert!(tiny.panel.bottom() <= px(44. - scale.px(8.)));
            }
            let fallback =
                compute_popover_origin(None, size(px(850.), px(1000.)), scale, 40., fixed, 1000.);
            assert_eq!(fallback.panel.top(), px(40. + scale.px(4.)));
            assert_eq!(fallback.panel.right(), px(850. - scale.px(8.)));
        }
    }
}
