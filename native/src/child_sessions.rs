use super::*;

impl RoomView {
    pub(super) fn modal_child(&self) -> Option<&str> {
        let id = self.focused_tab_id.as_deref()?;
        self.tabs
            .iter()
            .any(|t| t.id == id && t.parked && !t.closing && !t.plugin_owned)
            .then_some(id)
    }

    pub(super) fn local_child_parent(&self, id: &str) -> Option<&TabView> {
        let child = self.tabs.iter().find(|t| t.id == id && !t.closing && !t.plugin_owned)?;
        let Some((None, parent)) = &child.parent else { return None };
        self.tabs.iter().find(|t| t.id == *parent && t.id != id && !t.closing
            && !t.plugin_owned && !t.parked && t.worktree_scope == child.worktree_scope)
    }

    // Keep the host layout intact, including the child's original axis and ratio.
    pub(super) fn place_child(&mut self, id: &str, parked: bool) -> bool {
        let Some(anchor) = child_tree::split_anchor(self, id)
            .or_else(|| self.local_child_parent(id).map(|tab| tab.id.clone()))
        else {
            return false;
        };
        let Some(index) = self.tabs.iter().position(|t| t.id == id && !t.closing && !t.plugin_owned) else {
            return false;
        };
        let target = if parked {
            let Some(group) = self.layout.groups.iter().find(|g| g.contains(id)) else {
                return false;
            };
            let visible =
                |t: &&TabView| !t.closing && !t.parked && t.id != id && group.contains(&t.id);
            let Some(next) = self
                .tabs
                .iter()
                .filter(visible)
                .min_by_key(|t| t.id != anchor)
                .or_else(|| self.local_child_parent(id))
            else {
                return false;
            };
            next.id.clone()
        } else {
            id.to_owned()
        };
        self.tabs[index].parked = parked;
        self.zoomed_tab_id = None;
        self.select_tab_by_id(&target)
    }
}

impl Desktop {
    pub(super) fn place_child(
        &mut self,
        id: &str,
        parked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Scoped tabs cannot move to the Host's unscoped background room. Keep
        // their original layout locally, also for hosts without placement support.
        if parked
            && let Some(machine) = self.active_machine()
            && let Some(room) = self.room()
            && let Some(tab) = room.tabs.iter().find(|tab| tab.id == id)
            && !tab.parked
            && !tab.plugin_owned
            && tab.is_running()
            && tab.worktree_scope.is_none()
            && !self.has_browser_children(machine, tab)
            && !room
                .tabs
                .iter()
                .any(|t| matches!(&t.parent, Some((None, p)) if p == id))
            && let Some((None, parent)) = &tab.parent
            && room
                .tabs
                .iter()
                .any(|t| &t.id == parent && t.is_running() && t.worktree_scope.is_none())
            && child_tree::split_anchor(room, id).as_ref() == Some(parent)
            && self.supports_child_placement(&self.active_host_id)
        {
            self.bridge.move_tab(
                &self.active_host_id,
                id.into(),
                SessionMoveTarget::BackgroundChild {
                    parent_id: parent.clone(),
                    expected_run_generation: tab.run_generation,
                },
            );
            return;
        }
        if !self.room_mut().is_some_and(|r| r.place_child(id, parked)) {
            return;
        }
        self.agent_ui.invalidate();
        self.cancel_terminal_mouse();
        self.focus.focus(window);
        self.record_focus_control();
        self.ensure_selected_attached();
        self.advance_focus_control();
        cx.notify();
    }

    pub(super) fn relayout_child(&mut self, id: &str, split: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_active_connected() || !self.active_scope_available() || self.peek.is_some() {
            return;
        }
        let Some(room) = self.room_mut() else { return };
        let Some(tab) = room.tabs.iter().find(|t| t.id == id && !t.closing && !t.plugin_owned) else { return };
        let Some(group) = room.layout.groups.iter().find(|g| g.contains(id)) else { return };
        let mut layout = room.layout.clone();
        let changed = if split && matches!(group, PaneNode::Leaf { .. }) {
            let Some(parent) = room.local_child_parent(id) else { return };
            layout.remove_tab(id) && layout.split_leaf(
                &parent.id, SplitAxis::Horizontal, id.to_owned(), ddg_agents_proto::host::DEFAULT_SPLIT_RATIO_BP,
            ).unwrap_or(false)
        } else if !split && child_tree::split_anchor(room, id).is_some() {
            layout.unsplit_tab(id)
        } else {
            false
        };
        let room_id = room.id.clone();
        if changed {
            room.layout = layout.clone();
        } else if !tab.parked {
            return;
        }
        if let Some(tab) = room.tabs.iter_mut().find(|t| t.id == id) {
            tab.parked = false;
        }
        room.zoomed_tab_id = None;
        room.select_tab_by_id(id);
        if changed {
            let host = &self.active_host_id;
            self.bridge.set_room_layout(host, room_id, layout::LayoutHost::catalog_seq(self, host), layout);
        }
        self.agent_ui.invalidate();
        self.cancel_terminal_mouse();
        self.focus.focus(window);
        self.record_focus_control();
        self.ensure_selected_attached();
        self.advance_focus_control();
        cx.notify();
    }

    pub(super) fn supports_child_placement(&self, host: &str) -> bool {
        self.bridge.client(host).is_some_and(|client| {
            client.supports_feature(ddg_agents_proto::host::FEATURE_CHILD_PLACEMENT_V1)
        })
    }

    pub(super) fn child_placement_buttons(&self, id: &str, split: bool, modal: bool, cx: &mut Context<Self>) -> Div {
        let hide = id.to_owned();
        let mode = id.to_owned();
        let close = id.to_owned();
        let label = if split && !modal { "Workspace tab" } else { "Split with parent" };
        div().flex().flex_none().items_center()
            .child(widgets::action_button(cx, stable_elem_id("child-background", &[id]), "−",
                move |this, window, cx| this.place_child(&hide, true, window, cx),
            ).tooltip(|_, cx| cx.new(|_| AgentTooltip("Background".into(), 120.)).into()))
            .child(widgets::action_button(cx, stable_elem_id("child-placement", &[id]),
                if split && !modal { "▢" } else { "⇥" },
                move |this, window, cx| this.relayout_child(&mode, !split || modal, window, cx),
            ).tooltip(move |_, cx| cx.new(|_| AgentTooltip(label.into(), 120.)).into()))
            .when(!split && !modal, |row| row.child(widgets::action_button(
                cx, stable_elem_id("child-modal", &[id]), "▢", {
                    let id = id.to_owned();
                    move |this, window, cx| {
                        if let Some(room) = this.room_mut().filter(|room| room.local_child_parent(&id).is_some())
                            && let Some(child) = room.tabs.iter_mut().find(|tab| tab.id == id)
                        {
                            child.parked = true;
                            this.focus_pane(&id, window);
                            this.agent_ui.invalidate();
                            this.sync_terminal_interaction(Some(window), cx);
                        }
                    }
                },
            ).tooltip(|_, cx| cx.new(|_| AgentTooltip("Modal".into(), 120.)).into())))
            .when(modal, |row| row
                .child(widgets::action_button(cx, stable_elem_id("child-workspace-tab", &[id]), "▢", {
                    let id = id.to_owned();
                    move |this, window, cx| this.relayout_child(&id, false, window, cx)
                }).tooltip(|_, cx| cx.new(|_| AgentTooltip("Workspace tab".into(), 120.)).into()))
                .child(widgets::action_button(cx, stable_elem_id("child-end", &[id]), "×", move |this, window, cx| {
                    if this.room().and_then(RoomView::modal_child) == Some(close.as_str()) {
                        this.run_tab_action(TabAction::Close, window, cx);
                    }
                }).tooltip(|_, cx| cx.new(|_| AgentTooltip("End session".into(), 120.)).into())))
    }

    pub(super) fn dismiss_visible_child_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.room().and_then(RoomView::modal_child).map(str::to_owned) {
            self.place_child(&id, true, window, cx);
        }
    }

    pub(super) fn child_modal_open(&self) -> bool {
        self.peek.is_none() && self.room().and_then(RoomView::modal_child).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::core::prelude::v1::test;

    #[test]
    fn assigned_child_can_minimize_and_reopen_without_changing_lineage() {
        let parent = crate::tests::tab_rec(1, true);
        let mut child = crate::tests::tab_rec(2, true);
        child.parent_session_id = Some(parent.id.clone());
        let record = crate::tests::room_rec(1, vec![parent.clone(), child.clone()]);
        let tabs = record.tabs.iter().map(|t| TabView::from_record(t, (80, 24))).collect();
        let mut room = RoomView::from_record(&record, tabs);
        let layout = room.layout.clone();
        assert_eq!(room.projected_groups().len(), 2);
        assert!(room.place_child(&child.id, true));
        assert_eq!(room.projected_groups().len(), 1);
        assert_eq!(room.focused_tab_id(), Some(parent.id.as_str()));
        assert!(room.select_tab_by_id(&child.id));
        assert_eq!(room.modal_child(), Some(child.id.as_str()));
        assert!(room.place_child(&child.id, false));
        assert!(room.modal_child().is_none());
        assert_eq!(room.projected_groups().len(), 2);
        assert_eq!(room.layout, layout);
        assert_eq!(room.tabs[1].parent, Some((None, parent.id)));
        assert_eq!(room.tabs[1].run_generation, child.run_generation);
    }

    #[test]
    fn parking_keeps_split_identity_and_restores_nested_layout() {
        let mut record = crate::tests::split_room_rec();
        let anchor = record.tabs[1].id.clone();
        let child = record.tabs[2].id.clone();
        let nested = crate::tests::tab_rec(4, true);
        let id = nested.id.clone();
        record.tabs.push(nested);
        record
            .layout
            .as_mut()
            .unwrap()
            .split_leaf(&child, SplitAxis::Vertical, id.clone(), 4300)
            .unwrap();
        let tabs = record
            .tabs
            .iter()
            .map(|t| TabView::from_record(t, (80, 24)))
            .collect();
        let mut room = RoomView::from_record(&record, tabs);
        let original = room.layout.clone();
        assert!(room.select_tab_by_id(&id));
        assert_eq!(
            child_tree::split_anchor(&room, &id).as_deref(),
            Some(child.as_str())
        );
        assert_eq!(
            child_tree::split_anchor(&room, &child).as_deref(),
            Some(anchor.as_str())
        );
        assert!(!room.place_child(&anchor, true));
        assert!(room.place_child(&id, true));
        assert_eq!(room.focused_tab_id(), Some(child.as_str()));
        assert!(!room.visible_tab_ids().contains(&id));
        assert!(room.select_tab_by_id(&id));
        assert_eq!(room.modal_child(), Some(id.as_str()));
        assert_eq!(room.visible_tab_ids(), [id.clone()]);
        assert!(room.place_child(&id, false));
        assert_eq!(room.visible_tab_ids(), [anchor, child, id]);
        assert_eq!(room.layout, original);
    }
}
