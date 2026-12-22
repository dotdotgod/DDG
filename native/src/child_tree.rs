use super::*;

// Layout is a display fallback only; host lineage stays on TabView.
pub(super) fn split_parents(room: &RoomView) -> HashMap<String, String> {
    fn collect<'a>(node: &'a PaneNode, edges: &mut Vec<(&'a str, &'a str)>) {
        if let PaneNode::Split { first, second, .. } = node {
            edges.push((first_leaf(second), first_leaf(first)));
            collect(first, edges);
            collect(second, edges);
        }
    }

    let tabs: HashMap<_, _> = room
        .tabs
        .iter()
        .filter(|tab| !tab.closing)
        .map(|tab| (tab.id.as_str(), tab))
        .collect();
    let mut parents = HashMap::<String, String>::new();
    for group in &room.layout.groups {
        let mut edges = Vec::new();
        collect(group, &mut edges);
        'edge: for (child, fallback) in edges {
            let Some(tab) = tabs.get(child) else {
                continue;
            };
            let parent = match &tab.parent {
                Some((None, id)) if group.contains(id) => id.as_str(),
                Some(_) => continue,
                None => fallback,
            };
            if !tabs.contains_key(parent) {
                continue;
            }
            // Follow explicit links even when their pane has not been visited yet.
            let mut seen = HashSet::from([child]);
            let mut cursor = Some(parent);
            while let Some(id) = cursor {
                if !seen.insert(id) {
                    continue 'edge;
                }
                cursor = match tabs.get(id).and_then(|tab| tab.parent.as_ref()) {
                    Some((None, next)) => Some(next.as_str()),
                    Some(_) => None,
                    None => parents.get(id).map(String::as_str),
                };
            }
            parents.insert(child.to_owned(), parent.to_owned());
        }
    }
    parents
}

pub(super) fn split_anchor(room: &RoomView, id: &str) -> Option<String> {
    split_parents(room).remove(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::core::prelude::v1::test;

    fn nested_room() -> RoomView {
        let mut record = crate::tests::split_room_rec();
        let nested = crate::tests::tab_rec(4, true);
        record
            .layout
            .as_mut()
            .unwrap()
            .split_leaf(
                &record.tabs[2].id,
                SplitAxis::Vertical,
                nested.id.clone(),
                5000,
            )
            .unwrap();
        record.tabs.push(nested);
        let tabs = record
            .tabs
            .iter()
            .map(|tab| TabView::from_record(tab, (80, 24)))
            .collect();
        RoomView::from_record(&record, tabs)
    }

    #[test]
    fn nested_children_use_direct_anchors_without_changing_lineage() {
        let mut room = nested_room();
        let [root, child, nested] = [1, 2, 3].map(|i| room.tabs[i].id.clone());
        assert_eq!(
            split_parents(&room),
            HashMap::from([
                (child.clone(), root.clone()),
                (nested.clone(), child.clone())
            ])
        );
        assert!(room.tabs[3].parent.is_none());
        assert_eq!(split_anchor(&room, &root), None);
        room.tabs[3].parent = Some((None, root.clone()));
        assert_eq!(split_anchor(&room, &nested), Some(root));
        room.tabs[3].parent = Some((None, room.tabs[0].id.clone()));
        assert_eq!(split_anchor(&room, &nested), None);
        room.tabs[3].parent = Some((Some("remote".into()), child));
        assert_eq!(split_anchor(&room, &nested), None);
    }

    #[test]
    fn cycles_stale_and_closing_panes_are_not_anchors() {
        let mut room = nested_room();
        let [child, nested] = [2, 3].map(|i| room.tabs[i].id.clone());
        room.tabs[2].parent = Some((None, nested.clone()));
        assert_eq!(split_anchor(&room, &child), Some(nested.clone()));
        assert_eq!(split_anchor(&room, &nested), None);
        room.tabs[3].parent = Some((None, child.clone()));
        assert!(split_parents(&room).is_empty());
        room.tabs[2].parent = Some((None, child.clone()));
        assert_eq!(split_anchor(&room, &child), None);
        room.tabs[2].parent = None;
        room.tabs[2].closing = true;
        assert!(split_parents(&room).is_empty());
        room.tabs.remove(2);
        assert!(split_parents(&room).is_empty());
    }
}
