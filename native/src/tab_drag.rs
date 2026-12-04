use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TabDrag {
    pub host_id: String,
    pub conn_id: u64,
    pub room_id: RoomId,
    pub scope: Option<WorktreeScope>,
    pub primary_tab_id: TabId,
    pub label: SharedString,
}

pub(super) struct TabDragState {
    pub source: TabDrag,
    // Don't reinterpret the target if a catalog update changes the visible order mid-drag.
    painted_ids: Rc<Vec<String>>,
    pub insert_before_vis: Option<usize>,
    invalidated: bool,
}

pub(super) struct TabDragPreview(pub SharedString, pub UiScale);

impl Render for TabDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .bg(rgb(0x2d333d))
            .border_1()
            .border_color(rgb(0x526075))
            .rounded_sm()
            .px_2()
            .py_0p5()
            .opacity(0.92)
            .text_size(px(self.1.px(13.)))
            .max_w(px(self.1.px(135.)))
            .truncate()
            .child(self.0.clone())
    }
}

impl Desktop {
    pub(super) fn tab_drag_allowed(&self) -> bool {
        self.show_tab_controls()
            && self.active_scope_available()
            && self.pane_drag.is_none()
            && self.sidebar_drag.is_none()
            && self.sidebar_split_drag.is_none()
            && self.active_overlay.is_none()
            && self.plugin_tui_overlay.is_none()
    }

    pub(super) fn tab_drag_source(
        &self,
        drag: &TabDrag,
    ) -> Option<(Vec<(usize, PaneNode)>, usize)> {
        let room = self.room()?;
        if !self.tab_drag_allowed()
            || self.active_host_id != drag.host_id
            || self.connection_id(&drag.host_id) != Some(drag.conn_id)
            || room.id != drag.room_id
            || room.active_scope != drag.scope
            || room.is_tab_closing(&drag.primary_tab_id)
        {
            return None;
        }
        let groups = room.projected_groups();
        if groups.len() <= 1 {
            return None;
        }
        let mut sources = groups
            .iter()
            .enumerate()
            .filter_map(|(i, (_, group))| (first_leaf(group) == drag.primary_tab_id).then_some(i));
        let src = sources.next()?;
        sources.next().is_none().then_some((groups, src))
    }

    fn tab_drag_index(&self, drag: &TabDrag, painted_ids: &[String]) -> Option<usize> {
        let (groups, src) = self.tab_drag_source(drag)?;
        groups
            .iter()
            .map(|(_, group)| first_leaf(group))
            .eq(painted_ids.iter().map(String::as_str))
            .then_some(src)
    }

    fn tab_insert_slot(&self, pos: Point<Pixels>, src: usize, count: usize) -> Option<usize> {
        if !self.tab_scroll.bounds().contains(&pos) {
            return None;
        }
        // ScrollHandle has GPUI's prepainted bounds, before applying the scroll offset.
        let x = pos.x - self.tab_scroll.offset().x;
        let mut before = count;
        for i in 0..count {
            if x < self.tab_scroll.bounds_for_item(i)?.center().x {
                before = i;
                break;
            }
        }
        (!(src..=src + 1).contains(&before)).then_some(before)
    }

    pub(super) fn start_tab_drag(
        &mut self,
        drag: &TabDrag,
        painted_ids: Rc<Vec<String>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // GPUI only publishes the typed drag after this callback (after capture on the first move).
        self.tab_drag = Some(TabDragState {
            source: drag.clone(),
            insert_before_vis: self.tab_drag_index(drag, &painted_ids).and_then(|src| {
                self.tab_insert_slot(window.mouse_position(), src, painted_ids.len())
            }),
            painted_ids,
            invalidated: false,
        });
        cx.notify();
    }

    pub(super) fn move_tab_drag(
        &mut self,
        event: &DragMoveEvent<TabDrag>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.tab_drag.as_ref() else {
            return;
        };
        let drag = event.drag(cx);
        if !state.invalidated
            && let Some(src) = self.tab_drag_index(drag, &state.painted_ids)
        {
            let before = self.tab_insert_slot(event.event.position, src, state.painted_ids.len());
            if state.insert_before_vis != before {
                self.tab_drag.as_mut().unwrap().insert_before_vis = before;
                cx.notify();
            }
        } else {
            self.cancel_tab_drag(window, cx);
        }
    }

    pub(super) fn drop_tab_drag(
        &mut self,
        drag: &TabDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.tab_drag.take() {
            // Mouse-up can land somewhere other than the last mouse-move point.
            if !state.invalidated
                && state.source == *drag
                && let Some(src) = self.tab_drag_index(drag, &state.painted_ids)
                && let Some(before) =
                    self.tab_insert_slot(window.mouse_position(), src, state.painted_ids.len())
            {
                self.insert_tab_group(drag, before);
            }
            cx.notify();
        }
    }

    pub(super) fn cancel_tab_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.tab_drag.take().is_none() {
            return false;
        }
        cx.stop_active_drag(window);
        cx.notify();
        true
    }

    pub(super) fn tab_drag_is_current(&self, state: &TabDragState) -> bool {
        !state.invalidated
            && self
                .tab_drag_index(&state.source, &state.painted_ids)
                .is_some()
    }

    pub(super) fn invalidate_tab_drag(&mut self) {
        if let Some(drag) = self.tab_drag.as_mut() {
            drag.invalidated = true;
            drag.insert_before_vis = None;
        }
    }
}
