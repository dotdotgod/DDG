use crate::ui_scale::UiPrefs;
use ddg_agents_proto::terminal::AgentState;
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone)]
pub struct AgentEntry {
    pub browser: Option<u64>,
    pub key: String,
    pub host: String,
    pub room: String,
    pub tab: String,
    pub parent: Option<String>,
    pub name: Option<String>,
    pub title: String,
    pub room_label: String,
    pub location: String,
    pub message: Option<String>,
    pub background: bool,
    pub state: AgentState,
    pub status_ms: Option<u64>,
    pub unread: bool,
    pub icon_key: String,
}

impl AgentEntry {
    pub fn sidebar_label(&self) -> String {
        self.name.as_deref().unwrap_or(&self.room_label).to_owned()
    }

    pub fn urgent(&self) -> u8 {
        match self.state {
            AgentState::Blocked => 0,
            AgentState::Error => 1,
            AgentState::Done if self.unread => 2,
            AgentState::Working => 3,
            _ => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StatusGroup {
    NeedsAttention,
    Working,
    Done,
    Idle,
}

impl StatusGroup {
    pub fn from_state(state: AgentState) -> Self {
        match state {
            AgentState::Blocked | AgentState::Error => Self::NeedsAttention,
            AgentState::Working => Self::Working,
            AgentState::Done => Self::Done,
            AgentState::Idle => Self::Idle,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentSection {
    Pinned,
    Recent,
}

impl AgentSection {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pinned => "Pinned",
            Self::Recent => "Recent",
        }
    }

    pub fn section_key(self) -> &'static str {
        match self {
            Self::Pinned => "section:pinned",
            Self::Recent => "section:recent",
        }
    }
}

pub struct Row {
    pub entry: AgentEntry,
    pub section: AgentSection,
    pub depth: usize,
    /// Whether this row belongs to the Pinned section, including inherited pins.
    pub pinned: bool,
    pub has_children: bool,
    pub descendant_urgent: Option<StatusGroup>,
    pub ancestor_has_next: Vec<bool>,
    pub is_last_sibling: bool,
}

pub fn build_agent_tree(entries: Vec<AgentEntry>, prefs: &UiPrefs) -> Vec<Row> {
    let index: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.key.as_str(), i))
        .collect();
    let mut children = vec![Vec::new(); entries.len()];
    let mut roots = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let parent = |e: &AgentEntry| e.parent.as_deref().and_then(|key| index.get(key).copied());
        let p = parent(entry);
        let mut visited = HashSet::from([i]);
        let cyclic = std::iter::successors(p, |&j| parent(&entries[j])).any(|j| !visited.insert(j));
        if let Some(p) = p.filter(|_| !cyclic) {
            children[p].push(i);
        } else {
            roots.push(i);
        }
    }

    let mut walk = roots.clone();
    let mut cursor = 0;
    while let Some(&i) = walk.get(cursor) {
        walk.extend(children[i].iter().copied());
        cursor += 1;
    }
    let mut subtree = vec![StatusGroup::Idle; entries.len()];
    let mut descendants = vec![None; entries.len()];
    for i in walk.into_iter().rev() {
        descendants[i] = children[i].iter().map(|&j| subtree[j]).min();
        let own = StatusGroup::from_state(entries[i].state);
        subtree[i] = own.min(descendants[i].unwrap_or(own));
    }

    let mut roots: Vec<_> = roots
        .into_iter()
        .map(|i| {
            let entry = &entries[i];
            let section = if entry.parent.is_none() && prefs.pinned_agents.contains(&entry.key) {
                AgentSection::Pinned
            } else {
                AgentSection::Recent
            };
            (i, section)
        })
        .collect();
    let sidebar_order = |i: usize| {
        let entry = &entries[i];
        // Sidebar priority is independent of keyboard jump priority.
        let bucket = match entry.state {
            AgentState::Done if entry.unread => 0,
            AgentState::Blocked => 1,
            AgentState::Error => 2,
            AgentState::Working => 3,
            AgentState::Done | AgentState::Idle => 4,
        };
        (bucket, std::cmp::Reverse(entry.status_ms), &entry.key)
    };
    roots.sort_by_key(|&(i, section)| (section, sidebar_order(i)));
    for siblings in &mut children {
        siblings.sort_by_key(|&i| sidebar_order(i));
    }
    let mut stack: Vec<_> = roots
        .iter()
        .enumerate()
        .rev()
        .map(|(n, &(i, section))| {
            let last = roots.get(n + 1).is_none_or(|&(_, next)| next != section);
            (i, section, Vec::new(), last)
        })
        .collect();
    let mut rows = Vec::with_capacity(entries.len());
    while let Some((i, section, mut ancestors, last)) = stack.pop() {
        rows.push(Row {
            entry: entries[i].clone(),
            section,
            depth: ancestors.len(),
            pinned: section == AgentSection::Pinned,
            has_children: !children[i].is_empty(),
            descendant_urgent: descendants[i],
            ancestor_has_next: ancestors.clone(),
            is_last_sibling: last,
        });
        ancestors.push(!last);
        stack.extend(
            children[i]
                .iter()
                .enumerate()
                .rev()
                .map(|(n, &child)| {
                    (child, section, ancestors.clone(), n + 1 == children[i].len())
                }),
        );
    }
    rows
}

pub enum VisibleAgentItem<'a> {
    GroupHeader {
        section: AgentSection,
        collapsed: bool,
    },
    Agent(&'a Row),
}

pub fn visible_agent_items<'a>(
    rows: &'a [Row],
    collapsed_sections: &BTreeSet<String>,
    collapsed_parents: &HashSet<String>,
) -> Vec<VisibleAgentItem<'a>> {
    let mut items = Vec::new();
    for section_rows in rows.chunk_by(|a, b| a.section == b.section) {
        let section = section_rows[0].section;
        let collapsed = collapsed_sections.contains(section.section_key());
        items.push(VisibleAgentItem::GroupHeader { section, collapsed });
        if collapsed {
            continue;
        }
        let mut hidden_below = usize::MAX;
        for row in section_rows {
            if row.depth <= hidden_below {
                items.push(VisibleAgentItem::Agent(row));
                hidden_below = if collapsed_parents.contains(&row.entry.key) {
                    row.depth
                } else {
                    usize::MAX
                };
            }
        }
    }
    items
}

pub fn format_relative_age(status_ms: u64, now_ms: u64) -> Option<String> {
    let minutes = now_ms.checked_sub(status_ms)? / 60_000;
    (status_ms != 0).then(|| match minutes {
        0 => "<1m".into(),
        1..=59 => format!("{minutes}m"),
        60..=1439 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, state: AgentState, parent: Option<&str>) -> AgentEntry {
        AgentEntry {
            browser: None,
            key: key.into(),
            host: "local".into(),
            room: "room".into(),
            tab: key.into(),
            parent: parent.map(str::to_owned),
            name: None,
            title: key.into(),
            room_label: "Room".into(),
            location: String::new(),
            message: None,
            background: false,
            state,
            status_ms: None,
            unread: true,
            icon_key: String::new(),
        }
    }

    #[test]
    fn sidebar_label_uses_alias_or_falls_back_to_room() {
        let mut row = entry("agent", AgentState::Idle, None);
        assert_eq!(row.sidebar_label(), "Room");
        row.name = Some("a".into());
        assert_eq!(row.sidebar_label(), "a");
    }

    #[test]
    fn families_keep_their_tree_and_sort_by_own_status_and_time() {
        use AgentState::*;
        let mut child = entry("child", Blocked, Some("root"));
        child.host = "a-remote".into();
        child.room = "elsewhere".into();
        let mut read_done = entry("done", Done, None);
        read_done.unread = false;
        let mut entries = vec![
            entry("root", Working, None),
            child,
            entry("grandchild", Done, Some("child")),
            entry("sibling", Blocked, Some("root")),
            entry("working", Working, None),
            read_done,
            entry("idle", Idle, None),
        ];
        for (e, ms) in entries.iter_mut().zip([1, 2, 100, 30, 90, 80, 0]) {
            e.status_ms = Some(ms);
        }
        let rows = build_agent_tree(entries, &UiPrefs::default());
        let keys: Vec<_> = rows.iter().map(|r| r.entry.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "working",
                "root",
                "sibling",
                "child",
                "grandchild",
                "done",
                "idle"
            ]
        );
        assert_eq!(rows[1].entry.state, Working);
        assert_eq!(rows[1].descendant_urgent, Some(StatusGroup::NeedsAttention));
        assert_eq!(rows[3].entry.state, Blocked);
        assert!(!rows[3].pinned && rows[3].has_children && rows[3].is_last_sibling);
        assert_eq!(rows[3].descendant_urgent, Some(StatusGroup::Done));
        assert_eq!(rows[4].ancestor_has_next, [true, false]);
        assert!(rows[4].is_last_sibling);
        let items = visible_agent_items(
            &rows,
            &BTreeSet::from(["status:done".into(), "group:local:room".into()]),
            &HashSet::from(["child".into()]),
        );
        let mut headers = Vec::new();
        let mut keys = Vec::new();
        for item in items {
            match item {
                VisibleAgentItem::GroupHeader { section, collapsed } => {
                    headers.push((section, collapsed));
                }
                VisibleAgentItem::Agent(row) => keys.push(row.entry.key.as_str()),
            }
        }
        assert_eq!(keys, ["working", "root", "sibling", "child", "done", "idle"]);
        assert_eq!(headers, [(AgentSection::Recent, false)]);
        assert!(matches!(
            visible_agent_items(&rows[1..5], &BTreeSet::new(), &HashSet::from(["root".into()])).as_slice(),
            [
                VisibleAgentItem::GroupHeader {
                    section: AgentSection::Recent, collapsed: false
                },
                VisibleAgentItem::Agent(row)
            ] if row.has_children && row.entry.key == "root"
        ));
    }

    fn keys(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.entry.key.as_str()).collect()
    }

    #[test]
    fn pinned_section_precedes_recent_and_handles_empty_and_all_pinned() {
        use AgentSection::{Pinned, Recent};
        use AgentState::*;
        let mut entries = vec![
            entry("p-idle", Idle, None),
            entry("p-work", Working, None),
            entry("p-done", Done, None),
            entry("blocked", Blocked, None),
            entry("working", Working, None),
            entry("done", Done, None),
            entry("idle", Idle, None),
        ];
        let expected = [Recent];
        let check = |entries: &[AgentEntry], prefs: &UiPrefs, sections: &[AgentSection]| {
            let rows = build_agent_tree(entries.to_vec(), prefs);
            let mut headers = Vec::new();
            let mut visible = Vec::new();
            for item in visible_agent_items(&rows, &prefs.collapsed_sections, &HashSet::new()) {
                match item {
                    VisibleAgentItem::GroupHeader {
                        section,
                        collapsed: false,
                    } => headers.push(section),
                    VisibleAgentItem::GroupHeader {
                        collapsed: true, ..
                    } => panic!("unexpected collapse"),
                    VisibleAgentItem::Agent(row) => visible.push(row.entry.key.as_str()),
                }
            }
            assert_eq!(headers, sections);
            visible.sort_unstable();
            let mut expected: Vec<_> = entries.iter().map(|e| e.key.as_str()).collect();
            expected.sort_unstable();
            assert_eq!(visible, expected);
            rows
        };
        let mut prefs = UiPrefs::default();
        check(&entries, &prefs, &expected);
        prefs.pinned_agents = ["p-idle", "p-work", "p-done", "stale"]
            .map(str::to_owned)
            .into();
        let sections = [vec![Pinned], expected.to_vec()].concat();
        check(&entries, &prefs, &sections);
        entries[1].state = Done;
        let rows = check(&entries, &prefs, &sections);
        let changed = rows.iter().find(|r| r.entry.key == "p-work").unwrap();
        assert_eq!((changed.section, changed.entry.state), (Pinned, Done));
        prefs.pinned_agents = entries.iter().map(|e| e.key.clone()).collect();
        check(&entries, &prefs, &[Pinned]);
        prefs.pinned_agents = vec!["stale".into(), "p-idle".into()];
        check(&entries, &prefs, &sections);
        prefs.pinned_agents.pop();
        check(&entries, &prefs, &expected);
        check(&[], &prefs, &[]);
    }

    #[test]
    fn pinned_section_uses_status_then_recency_then_key() {
        use AgentState::*;
        let mut entries: Vec<_> = [
            ("idle", Idle, 90),
            ("checked", Done, 80),
            ("unread", Done, 10),
            ("working", Working, 70),
            ("error", Error, 60),
            ("blocked-b", Blocked, 50),
            ("blocked-a", Blocked, 50),
            ("blocked-new", Blocked, 55),
        ]
        .into_iter()
        .map(|(key, state, ms)| {
            let mut e = entry(key, state, None);
            e.unread = key != "checked";
            e.status_ms = Some(ms);
            e
        })
        .collect();
        let prefs = UiPrefs {
            pinned_agents: entries.iter().map(|e| e.key.clone()).collect(),
            ..UiPrefs::default()
        };
        entries.extend([
            entry("root", Working, None),
            entry("alpha", Blocked, Some("root")),
            entry("omega", Idle, Some("root")),
        ]);
        let rows = build_agent_tree(entries, &prefs);
        let (pinned, recent) = rows.split_at(8);
        assert_eq!(
            keys(pinned),
            [
                "unread", "blocked-new", "blocked-a", "blocked-b", "error", "working", "idle",
                "checked",
            ]
        );
        assert!(pinned.iter().all(|r| r.section == AgentSection::Pinned));
        assert_eq!(keys(recent), ["root", "alpha", "omega"]);
    }

    #[test]
    fn pinning_a_root_moves_its_family_without_breaking_the_tree() {
        use AgentSection::{Pinned, Recent};
        use AgentState::*;
        use StatusGroup::NeedsAttention;
        let mut entries = vec![
            entry("R", Working, None),
            entry("C", Blocked, Some("R")),
            entry("G", Done, Some("C")),
            entry("S", Idle, Some("R")),
            entry("T", Blocked, None),
        ];
        let mut prefs = UiPrefs::default();
        entries[4].status_ms = Some(10);
        let family = [
            ("R", None, true, Some(NeedsAttention), &[][..], true),
            (
                "C",
                Some("R"),
                true,
                Some(StatusGroup::Done),
                &[false][..],
                false,
            ),
            ("G", Some("C"), false, None, &[false, true][..], true),
            ("S", Some("R"), false, None, &[false][..], true),
        ];
        for (pins, pinned) in [
            (&[][..], false),
            (&["C", "G"][..], false),
            (&["R"][..], true),
            (&["R", "C", "G"][..], true),
            (&["C", "G"][..], false),
        ] {
            prefs.pinned_agents = pins.iter().map(|s| (*s).into()).collect();
            let rows = build_agent_tree(entries.clone(), &prefs);
            let (family_rows, other) = if pinned {
                assert_eq!(keys(&rows), ["R", "C", "G", "S", "T"]);
                (&rows[..4], &rows[4])
            } else {
                assert_eq!(keys(&rows), ["T", "R", "C", "G", "S"]);
                (&rows[1..], &rows[0])
            };
            assert_eq!(other.section, Recent);
            assert!(!other.pinned);
            assert_eq!(other.is_last_sibling, pinned);
            let section = if pinned {
                Pinned
            } else {
                Recent
            };
            for (row, (key, parent, children, urgent, guides, last)) in
                family_rows.iter().zip(family)
            {
                assert_eq!(row.entry.key, key);
                assert_eq!(row.entry.parent.as_deref(), parent);
                assert_eq!(row.section, section, "{pins:?}: {key}");
                assert_eq!(row.pinned, pinned);
                assert_eq!(row.depth, guides.len());
                assert_eq!(row.ancestor_has_next, guides);
                assert_eq!(row.is_last_sibling, last);
                assert_eq!(row.has_children, children);
                assert_eq!(row.descendant_urgent, urgent);
            }
        }

        prefs.pinned_agents = vec!["R".into()];
        entries.push(entry("late", Error, Some("R")));
        let rows = build_agent_tree(entries, &prefs);
        assert_eq!(keys(&rows), ["R", "C", "G", "late", "S", "T"]);
        assert_eq!(
            (rows[3].section, rows[3].pinned, rows[3].depth),
            (Pinned, true, 1)
        );
        let visible = |sections, parents| {
            visible_agent_items(&rows, &sections, &parents)
                .into_iter()
                .filter_map(|item| match item {
                    VisibleAgentItem::Agent(r) => Some(r.entry.key.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            visible(BTreeSet::new(), HashSet::from(["R".into()])),
            ["R", "T"]
        );
        assert_eq!(
            visible(BTreeSet::from(["section:pinned".into()]), HashSet::new()),
            ["T"]
        );
        assert_eq!(
            visible(BTreeSet::new(), HashSet::new()),
            ["R", "C", "G", "late", "S", "T"]
        );
    }

    #[test]
    fn relative_age_uses_report_timestamp_and_unit_boundaries() {
        assert_eq!(format_relative_age(0, 100), None);
        assert_eq!(format_relative_age(101, 100), None);
        for (seconds, label) in [
            (0, "<1m"),
            (59, "<1m"),
            (60, "1m"),
            (3599, "59m"),
            (3600, "1h"),
            (86_399, "23h"),
            (86_400, "1d"),
            (172_800, "2d"),
        ] {
            assert_eq!(
                format_relative_age(1, 1 + seconds * 1000).as_deref(),
                Some(label)
            );
        }
    }

    #[test]
    fn timestamp_ties_urgency_and_cycles() {
        use AgentState::*;
        let entries = vec![
            entry("i", Idle, None),
            entry("w", Working, None),
            entry("b", Blocked, None),
            entry("e", Error, None),
            entry("d", Done, None),
            entry("c", Idle, Some("b")),
        ];
        let mut prefs = UiPrefs::default();
        let keys = |rows: &[Row]| rows.iter().map(|r| r.entry.key.clone()).collect::<Vec<_>>();
        let rows = build_agent_tree(entries.clone(), &prefs);
        assert_eq!(keys(&rows), ["d", "b", "c", "e", "w", "i"]);
        let mut urgent: Vec<_> = rows.iter().filter(|row| row.entry.urgent() < 4).collect();
        urgent.sort_by_key(|row| row.entry.urgent());
        assert_eq!(
            urgent.iter().map(|r| r.entry.key.as_str()).collect::<Vec<_>>(),
            ["b", "e", "d", "w"]
        );
        prefs.pinned_agents.push("b".into());
        let rows = build_agent_tree(entries, &prefs);
        assert_eq!(keys(&rows), ["b", "c", "d", "e", "w", "i"]);
        assert_eq!(rows[1].section, AgentSection::Pinned);
        assert_eq!(rows[1].entry.parent.as_deref(), Some("b"));
        prefs.pinned_agents = ["a", "b", "orphan"].map(str::to_owned).into();
        let rows = build_agent_tree(
            vec![
                entry("a", Idle, Some("b")),
                entry("b", Idle, Some("a")),
                entry("orphan", Idle, Some("missing")),
            ],
            &prefs,
        );
        assert_eq!(keys(&rows), ["a", "b", "orphan"]);
        assert!(rows.iter().all(|r| r.depth == 0
            && !r.pinned
            && r.section == AgentSection::Recent));
    }
}
