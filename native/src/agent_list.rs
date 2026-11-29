use crate::ui_scale::UiPrefs;
use ddg_agents_proto::terminal::AgentState;
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone)]
pub struct AgentEntry {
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
        match &self.name {
            Some(name) => format!("{name} · {}", self.room_label),
            None => self.room_label.clone(),
        }
    }

    pub fn priority(&self) -> u8 {
        match self.state {
            AgentState::Blocked => 0,
            AgentState::Error => 1,
            AgentState::Working => 2,
            AgentState::Done if self.unread => 3,
            _ => 4,
        }
    }

    pub fn urgent(&self) -> u8 {
        match self.priority() {
            3 => 2,
            2 => 3,
            n => n,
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

    pub fn label(self) -> &'static str {
        match self {
            Self::NeedsAttention => "Needs Attention",
            Self::Working => "Working",
            Self::Done => "Done",
            Self::Idle => "Idle",
        }
    }

    pub fn section_key(self) -> &'static str {
        match self {
            Self::NeedsAttention => "status:needs_attention",
            Self::Working => "status:working",
            Self::Done => "status:done",
            Self::Idle => "status:idle",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentSection {
    Pinned,
    Status(StatusGroup),
}

impl AgentSection {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pinned => "Pinned",
            Self::Status(group) => group.label(),
        }
    }

    pub fn section_key(self) -> &'static str {
        match self {
            Self::Pinned => "section:pinned",
            Self::Status(group) => group.section_key(),
        }
    }
}

pub struct Row {
    pub entry: AgentEntry,
    pub section: AgentSection,
    pub depth: usize,
    pub pinned: bool,
    pub has_children: bool,
    pub descendant_urgent: Option<StatusGroup>,
    pub ancestor_has_next: Vec<bool>,
    pub is_last_sibling: bool,
}

pub fn build_agent_tree(entries: Vec<AgentEntry>, prefs: &UiPrefs) -> Vec<Row> {
    let (pinned, unpinned) = entries
        .into_iter()
        .partition(|e| prefs.pinned_agents.contains(&e.key));
    let mut rows = build_partition(pinned, true);
    rows.extend(build_partition(unpinned, false));
    rows
}

fn build_partition(mut entries: Vec<AgentEntry>, is_pinned: bool) -> Vec<Row> {
    if entries.is_empty() {
        return Vec::new();
    }
    entries.sort_by(|a, b| {
        a.priority()
            .cmp(&b.priority())
            .then_with(|| a.key.cmp(&b.key))
    });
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

    if !is_pinned {
        roots.sort_by_key(|&i| subtree[i]); // Stable: retain sibling sort within each section.
    }
    let mut stack: Vec<_> = roots
        .iter()
        .enumerate()
        .rev()
        .map(|(n, &i)| {
            let section = if is_pinned {
                AgentSection::Pinned
            } else {
                AgentSection::Status(subtree[i])
            };
            let last = roots
                .get(n + 1)
                .is_none_or(|&j| !is_pinned && subtree[j] != subtree[i]);
            (i, section, Vec::new(), last)
        })
        .collect();
    let mut rows = Vec::with_capacity(entries.len());
    while let Some((i, section, mut ancestors, last)) = stack.pop() {
        rows.push(Row {
            entry: entries[i].clone(),
            section,
            depth: ancestors.len(),
            pinned: is_pinned,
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
    fn sidebar_label_puts_alias_before_room() {
        let mut row = entry("agent", AgentState::Idle, None);
        assert_eq!(row.sidebar_label(), "Room");
        row.name = Some("a".into());
        assert_eq!(row.sidebar_label(), "a · Room");
        row.name = Some("Room".into());
        assert_eq!(row.sidebar_label(), "Room · Room");
    }

    #[test]
    fn families_keep_their_tree_and_sort_only_within_status_and_siblings() {
        use AgentState::*;
        let mut child = entry("child", Blocked, Some("root"));
        child.host = "a-remote".into();
        child.room = "elsewhere".into();
        let mut read_done = entry("done", Done, None);
        read_done.unread = false;
        let entries = vec![
            entry("root", Working, None),
            child,
            entry("grandchild", Done, Some("child")),
            entry("sibling", Error, Some("root")),
            entry("working", Working, None),
            read_done,
            entry("idle", Idle, None),
        ];
        let rows = build_agent_tree(entries, &UiPrefs::default());
        let keys: Vec<_> = rows.iter().map(|r| r.entry.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "root",
                "child",
                "grandchild",
                "sibling",
                "working",
                "done",
                "idle"
            ]
        );
        assert_eq!(rows[0].entry.state, Working);
        assert_eq!(rows[0].descendant_urgent, Some(StatusGroup::NeedsAttention));
        assert_eq!(rows[1].entry.state, Blocked);
        assert!(!rows[1].pinned && rows[1].has_children && !rows[1].is_last_sibling);
        assert_eq!(rows[1].descendant_urgent, Some(StatusGroup::Done));
        assert_eq!(rows[2].ancestor_has_next, [false, true]);
        assert!(rows[2].is_last_sibling);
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
        assert_eq!(keys, ["root", "child", "sibling", "working", "idle"]);
        assert_eq!(
            headers,
            [
                (AgentSection::Status(StatusGroup::NeedsAttention), false),
                (AgentSection::Status(StatusGroup::Working), false),
                (AgentSection::Status(StatusGroup::Done), true),
                (AgentSection::Status(StatusGroup::Idle), false),
            ]
        );
        assert!(matches!(
            visible_agent_items(&rows[..4], &BTreeSet::new(), &HashSet::from(["root".into()])).as_slice(),
            [
                VisibleAgentItem::GroupHeader {
                    section: AgentSection::Status(StatusGroup::NeedsAttention), collapsed: false
                },
                VisibleAgentItem::Agent(row)
            ] if row.has_children && row.entry.key == "root"
        ));
    }

    fn keys(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.entry.key.as_str()).collect()
    }

    #[test]
    fn pinned_section_precedes_all_status_sections_and_handles_empty_and_all_pinned() {
        use AgentSection::{Pinned, Status};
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
        let expected = [
            StatusGroup::NeedsAttention,
            StatusGroup::Working,
            StatusGroup::Done,
            StatusGroup::Idle,
        ]
        .map(Status);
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
    fn pinned_section_uses_priority_without_status_splitting() {
        use AgentState::*;
        let mut entries: Vec<_> = [
            ("a", Idle, "a", "a"),
            ("d", Done, "b", "a"),
            ("u", Done, "a", "b"),
            ("w", Working, "a", "b"),
            ("e", Error, "a", "a"),
            ("b", Blocked, "b", "b"),
        ]
        .into_iter()
        .map(|(key, state, host, room)| {
            let mut e = entry(key, state, None);
            e.host = host.into();
            e.room = room.into();
            e.unread = key != "d";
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
        assert_eq!(keys(&rows[..6]), ["b", "e", "w", "u", "a", "d"]);
        assert!(rows[..6].iter().all(|r| r.section == AgentSection::Pinned));
        assert_eq!(keys(&rows[6..]), ["root", "alpha", "omega"]);
    }

    #[test]
    fn mixed_family_pinning_partitions_explicitly_pinned_rows_and_restores_tree_on_unpin() {
        use AgentSection::{Pinned, Status};
        use StatusGroup::{Done, Idle, NeedsAttention, Working};
        let entries = vec![
            entry("R", AgentState::Working, None),
            entry("C", AgentState::Blocked, Some("R")),
            entry("G", AgentState::Done, Some("C")),
            entry("S", AgentState::Idle, Some("R")),
        ];
        let mut prefs = UiPrefs::default();
        let leaf = |key, section| (key, section, false, None, &[][..], true);
        let original = [
            (
                "R",
                Status(NeedsAttention),
                true,
                Some(NeedsAttention),
                &[][..],
                true,
            ),
            (
                "C",
                Status(NeedsAttention),
                true,
                Some(Done),
                &[false][..],
                false,
            ),
            (
                "G",
                Status(NeedsAttention),
                false,
                None,
                &[false, true][..],
                true,
            ),
            ("S", Status(NeedsAttention), false, None, &[false][..], true),
        ];
        let child_only = [
            leaf("C", Pinned),
            ("R", Status(Working), true, Some(Idle), &[][..], true),
            ("S", Status(Working), false, None, &[false][..], true),
            leaf("G", Status(Done)),
        ];
        let cases = [
            (&[][..], original),
            (&["C"][..], child_only),
            (
                &["R"][..],
                [
                    leaf("R", Pinned),
                    ("C", Status(NeedsAttention), true, Some(Done), &[][..], true),
                    ("G", Status(NeedsAttention), false, None, &[false][..], true),
                    leaf("S", Status(Idle)),
                ],
            ),
            (
                &["R", "C"][..],
                [
                    ("R", Pinned, true, Some(NeedsAttention), &[][..], true),
                    ("C", Pinned, false, None, &[false][..], true),
                    leaf("G", Status(Done)),
                    leaf("S", Status(Idle)),
                ],
            ),
            (
                &["R", "G"][..],
                [
                    ("R", Pinned, false, None, &[][..], false),
                    leaf("G", Pinned),
                    leaf("C", Status(NeedsAttention)),
                    leaf("S", Status(Idle)),
                ],
            ),
            (&["C"][..], child_only),
            (&[][..], original),
        ];
        for (pins, expected) in cases {
            prefs.pinned_agents = pins.iter().map(|s| (*s).into()).collect();
            let rows = build_agent_tree(entries.clone(), &prefs);
            assert_eq!(rows.len(), expected.len());
            for (row, (key, section, children, urgent, guides, last)) in rows.iter().zip(expected) {
                assert_eq!(row.entry.key, key);
                assert_eq!(
                    row.entry.parent,
                    entries.iter().find(|e| e.key == key).unwrap().parent
                );
                assert_eq!(row.section, section, "{pins:?}: {key}");
                assert_eq!(row.pinned, pins.contains(&key));
                assert_eq!(row.depth, guides.len());
                assert_eq!(row.ancestor_has_next, guides);
                assert_eq!(row.is_last_sibling, last);
                assert_eq!(row.has_children, children);
                assert_eq!(row.descendant_urgent, urgent);
            }
        }
        prefs.pinned_agents = vec!["R".into(), "C".into()];
        let rows = build_agent_tree(entries, &prefs);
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
            ["R", "G", "S"]
        );
        assert_eq!(
            visible(BTreeSet::from(["status:done".into()]), HashSet::new()),
            ["R", "C", "S"]
        );
        assert_eq!(
            visible(BTreeSet::from(["section:pinned".into()]), HashSet::new()),
            ["G", "S"]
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
    fn priority_urgent_and_cycles() {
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
        assert_eq!(keys(&rows), ["b", "c", "e", "w", "d", "i"]);
        let mut urgent: Vec<_> = rows.iter().filter(|row| row.entry.urgent() < 4).collect();
        urgent.sort_by_key(|row| row.entry.urgent());
        assert_eq!(
            urgent.iter().map(|r| r.entry.key.as_str()).collect::<Vec<_>>(),
            ["b", "e", "d", "w"]
        );
        prefs.pinned_agents.push("b".into());
        let rows = build_agent_tree(entries, &prefs);
        assert_eq!(keys(&rows), ["b", "e", "w", "d", "c", "i"]);
        assert_eq!(rows[0].section, AgentSection::Pinned);
        assert_eq!(rows[4].entry.parent.as_deref(), Some("b"));
        prefs.pinned_agents.clear();
        let rows = build_agent_tree(
            vec![
                entry("a", Idle, Some("b")),
                entry("b", Idle, Some("a")),
                entry("orphan", Idle, Some("missing")),
            ],
            &prefs,
        );
        assert_eq!(keys(&rows), ["a", "b", "orphan"]);
        assert!(rows.iter().all(|r| r.depth == 0));
    }
}
