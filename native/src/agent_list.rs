use crate::ui_scale::{AgentSortMode, UiPrefs};
use ddg_agents_proto::terminal::AgentState;
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone)]
pub struct AgentEntry {
    pub key: String,
    pub host: String,
    pub room: String,
    pub tab: String,
    pub parent: Option<String>,
    pub title: String,
    pub location: String,
    pub message: Option<String>,
    pub background: bool,
    pub state: AgentState,
    pub status_ms: Option<u64>,
    pub unread: bool,
    pub icon_key: String,
}

impl AgentEntry {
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
    let mut rows = build_partition(pinned, prefs, true);
    rows.extend(build_partition(unpinned, prefs, false));
    rows
}

fn build_partition(mut entries: Vec<AgentEntry>, prefs: &UiPrefs, is_pinned: bool) -> Vec<Row> {
    if entries.is_empty() {
        return Vec::new();
    }
    entries.sort_by(|a, b| {
        let order = match prefs.agent_sort {
            AgentSortMode::Priority => a.priority().cmp(&b.priority()),
            AgentSortMode::Grouped => (&a.host, &a.room).cmp(&(&b.host, &b.room)),
            AgentSortMode::Manual => {
                let index = |e: &AgentEntry| {
                    prefs
                        .manual_agent_order
                        .iter()
                        .position(|key| *key == e.key)
                        .unwrap_or(usize::MAX)
                };
                index(a).cmp(&index(b))
            }
        };
        order.then_with(|| a.key.cmp(&b.key))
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

pub fn move_subtree(rows: &[Row], index: usize, down: bool, prefs: &mut UiPrefs) -> bool {
    let Some(row) = rows.get(index) else {
        return false;
    };
    let depth = row.depth;
    let end = |start: usize| {
        (start + 1..rows.len())
            .find(|&i| rows[i].depth <= depth)
            .unwrap_or(rows.len())
    };
    let after = end(index);
    let neighbor = if down {
        (after < rows.len()).then_some(after)
    } else {
        (0..index).rev().find(|&i| rows[i].depth <= depth)
    };
    let Some(other) =
        neighbor.filter(|&i| rows[i].depth == depth && rows[i].section == row.section)
    else {
        return false;
    };
    let mut order: Vec<_> = rows.iter().map(|r| r.entry.key.clone()).collect();
    if down {
        order[index..end(other)].rotate_left(after - index);
    } else {
        order[other..after].rotate_right(after - index);
    }
    order.extend(
        prefs
            .manual_agent_order
            .iter()
            .filter(|key| !rows.iter().any(|r| &r.entry.key == *key))
            .cloned(),
    );
    order.truncate(512);
    prefs.manual_agent_order = order;
    prefs.agent_sort = AgentSortMode::Manual;
    true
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
            title: key.into(),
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
        let mut prefs = UiPrefs::default();
        for mode in [
            AgentSortMode::Priority,
            AgentSortMode::Grouped,
            AgentSortMode::Manual,
        ] {
            prefs.agent_sort = mode;
            let rows = build_agent_tree(entries.clone(), &prefs);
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
            assert!(!move_subtree(&rows, 0, true, &mut prefs));
            assert!(!move_subtree(&rows, 2, true, &mut prefs));
        }

        let rows = build_agent_tree(entries.clone(), &prefs);
        assert!(move_subtree(&rows, 1, true, &mut prefs));
        let rows = build_agent_tree(entries, &prefs);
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
        assert_eq!(keys, ["root", "sibling", "child", "working", "idle"]);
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
    fn pinned_section_sorts_identically_across_priority_grouped_and_manual_without_status_splitting()
     {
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
        let mut prefs = UiPrefs {
            pinned_agents: entries.iter().map(|e| e.key.clone()).collect(),
            manual_agent_order: ["d", "a", "w", "b"].map(str::to_owned).into(),
            ..UiPrefs::default()
        };
        entries.extend([
            entry("root", Working, None),
            entry("alpha", Blocked, Some("root")),
            entry("omega", Idle, Some("root")),
        ]);
        for (mode, order) in [
            (AgentSortMode::Priority, ["b", "e", "w", "u", "a", "d"]),
            (AgentSortMode::Grouped, ["a", "e", "u", "w", "d", "b"]),
            (AgentSortMode::Manual, ["d", "a", "w", "b", "e", "u"]),
        ] {
            prefs.agent_sort = mode;
            let rows = build_agent_tree(entries.clone(), &prefs);
            assert_eq!(keys(&rows[..6]), order);
            assert!(rows[..6].iter().all(|r| r.section == AgentSection::Pinned));
            assert_eq!(keys(&rows[6..]), ["root", "alpha", "omega"]);
        }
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
    fn move_subtree_reorders_mixed_status_pinned_roots_and_respects_section_and_parent_boundaries()
    {
        use AgentState::*;
        let entries = vec![
            entry("work", Working, None),
            entry("done", Done, None),
            entry("first", Blocked, Some("work")),
            entry("leaf", Idle, Some("first")),
            entry("second", Idle, Some("work")),
            entry("other", Idle, Some("done")),
            entry("blocked", Blocked, None),
            entry("idle", Idle, None),
        ];
        let mut prefs = UiPrefs {
            pinned_agents: ["done", "second", "first", "work", "leaf", "other"]
                .map(str::to_owned)
                .into(),
            manual_agent_order: vec!["disconnected".into()],
            ..UiPrefs::default()
        };
        let rows = build_agent_tree(entries.clone(), &prefs);
        assert_eq!(
            keys(&rows),
            [
                "work", "first", "leaf", "second", "done", "other", "blocked", "idle"
            ]
        );
        let unchanged = prefs.clone();
        for (index, down) in [
            (0, false),
            (7, true),
            (4, true),
            (6, false),
            (6, true),
            (7, false),
            (3, true),
            (5, false),
        ] {
            assert!(!move_subtree(&rows, index, down, &mut prefs));
            assert_eq!(prefs, unchanged);
        }
        assert!(move_subtree(&rows, 0, true, &mut prefs));
        assert_eq!(prefs.agent_sort, AgentSortMode::Manual);
        let rows = build_agent_tree(entries.clone(), &prefs);
        assert_eq!(
            keys(&rows),
            [
                "done", "other", "work", "first", "leaf", "second", "blocked", "idle"
            ]
        );
        assert!(move_subtree(&rows, 5, false, &mut prefs));
        let order = [
            "done", "other", "work", "second", "first", "leaf", "blocked", "idle",
        ];
        assert_eq!(keys(&build_agent_tree(entries, &prefs)), order);
        assert_eq!(
            prefs.manual_agent_order,
            [order.as_slice(), &["disconnected"]].concat()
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
    fn priority_urgent_manual_and_cycles() {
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
        assert_eq!(
            rows.iter()
                .min_by_key(|row| row.entry.urgent())
                .unwrap()
                .entry
                .key,
            "b"
        );
        assert!(move_subtree(&rows, 0, true, &mut prefs));
        assert_eq!(prefs.agent_sort, AgentSortMode::Manual);
        assert_eq!(
            keys(&build_agent_tree(entries.clone(), &prefs)),
            ["e", "b", "c", "w", "d", "i"]
        );
        prefs.pinned_agents.push("b".into());
        let rows = build_agent_tree(entries, &prefs);
        assert_eq!(keys(&rows), ["b", "e", "w", "d", "c", "i"]);
        assert_eq!(rows[0].section, AgentSection::Pinned);
        assert_eq!(rows[4].entry.parent.as_deref(), Some("b"));
        assert!(!move_subtree(&rows, 0, true, &mut prefs));
        prefs.agent_sort = AgentSortMode::Grouped;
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
