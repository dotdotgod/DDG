use super::{
    DIVIDER_WIDTH, DividerHit, LayoutHost, NavDir, PANE_DIVIDER, PaneDrag, PaneRect, SIDEBAR_MAX,
    SIDEBAR_MIN, SIDEBAR_PANE_MIN_HEIGHT, SidebarSplitDrag, TabDrag, TabDragState, compute_layout,
    navigate_direction, pane_body_rect, pane_header_height, ratio_at, scaled_pane_grid,
    set_ratio_at, sidebar_max_px, sidebar_px, usable_sidebar_split_height,
};
use crate::{TabId, first_leaf, ui_scale::UiScale};
use ddg_agents_proto::host::{
    ExecutorSpec, MAX_TABS_PER_ROOM, PaneNode, SplitAxis, TabSplitParams,
};
use gpui::{prelude::*, *};
use std::rc::Rc;

pub(crate) struct TabDragPreview(pub SharedString, pub UiScale);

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

pub(crate) fn canvas_bounds<H: LayoutHost>(app: &H) -> PaneRect {
    PaneRect {
        x: 0.,
        y: 0.,
        ..app.layout_state().canvas
    }
}

pub(crate) fn pane_geometry<H: LayoutHost>(app: &H) -> (Vec<(TabId, PaneRect)>, Vec<DividerHit>) {
    if let Some(peek_tab) = app.peek_tab_id() {
        return (vec![(peek_tab.to_owned(), canvas_bounds(app))], Vec::new());
    }
    let Some(room) = app.room() else {
        return Default::default();
    };
    let Some(group) = room.projected_active_group() else {
        return Default::default();
    };
    let bounds = canvas_bounds(app);
    if let Some(id) = room.zoomed_tab_id.as_ref().filter(|id| group.contains(id)) {
        return (vec![(id.clone(), bounds)], Vec::new());
    }
    let (panes, mut dividers) = compute_layout(&group, bounds, app.ui_scale().px(PANE_DIVIDER));
    if room.active_group() != Some(&group) {
        // Projected divider paths may point at a different split in the raw layout.
        dividers.clear();
    }
    (panes, dividers)
}

pub(crate) fn can_split<H: LayoutHost>(app: &H) -> bool {
    !app.has_peek()
        && app.is_active_connected()
        && app.active_scope_available()
        && app.room().is_some_and(|room| {
            room.tabs.len() < MAX_TABS_PER_ROOM
                && room.focused_tab().is_some_and(|tab| !tab.closing)
        })
}

pub(crate) fn split_focused<H: LayoutHost>(app: &mut H, axis: SplitAxis) {
    if !can_split(app) {
        return;
    }
    let Some(room) = app.room() else {
        return;
    };
    let (Some(group), Some(anchor)) = (room.projected_active_group(), room.focused_tab_id()) else {
        return;
    };
    let divider = app.ui_scale().px(PANE_DIVIDER);
    let (panes, _) = compute_layout(&group, canvas_bounds(app), divider);
    let Some((_, mut rect)) = panes.into_iter().find(|(id, _)| id == anchor) else {
        return;
    };
    let extent = match axis {
        SplitAxis::Horizontal => &mut rect.w,
        SplitAxis::Vertical => &mut rect.h,
    };
    let avail = (*extent - divider).max(0.);
    *extent = (avail - (avail / 2.).round()).max(0.);
    let (_, font_w, font_h) = app.font_grid();
    let (cols, rows) = scaled_pane_grid(
        pane_body_rect(rect, pane_header_height(app.ui_scale(), true)),
        font_w,
        font_h,
        app.ui_scale(),
    );
    if room.repo.is_some() {
        app.start_scoped_tab_in_split(TabSplitParams {
            agent_profile: None,
            request_id: None,
            anchor_tab_id: anchor.to_owned(),
            default_size: false,
            axis,
            ratio_bp: None,
            space_cwd: None,
            title: None,
            executor: ExecutorSpec::DefaultShell,
            cols,
            rows,
        });
    } else {
        app.split_tab(app.active_host_id(), anchor.to_owned(), axis, cols, rows);
    }
}

pub(crate) fn unsplit_focused<H: LayoutHost>(app: &mut H) {
    if !app.is_active_connected() || !app.active_scope_available() {
        return;
    }
    let Some(room) = app.room_mut() else {
        return;
    };
    let projected = room.projected_active_group();
    if !matches!(projected, Some(PaneNode::Split { .. }))
        || projected.as_ref() != room.active_group()
    {
        return;
    }
    let Some(id) = room.focused_tab_id().map(str::to_owned) else {
        return;
    };
    if room.layout.unsplit_tab(&id) {
        room.select_tab_by_id(&id);
        let (room_id, layout) = (room.id.clone(), room.layout.clone());
        app.set_room_layout(
            app.active_host_id(),
            room_id,
            app.catalog_seq(app.active_host_id()),
            layout,
        );
    }
}

pub(crate) fn toggle_zoom<H: LayoutHost>(app: &mut H) {
    if let Some(room) = app.room_mut().filter(|room| room.is_active_group_split()) {
        room.zoomed_tab_id = if room.zoomed_tab_id.is_some() {
            None
        } else {
            room.focused_tab_id().map(str::to_owned)
        };
    }
}

pub(crate) fn focus_direction<H: LayoutHost>(app: &mut H, dir: NavDir) {
    let bounds = canvas_bounds(app);
    let divider = app.ui_scale().px(PANE_DIVIDER);
    if let Some(room) = app.room_mut()
        && let Some(group) = room.projected_active_group()
        && let Some(id) = room.focused_tab_id()
        && let Some(target) =
            navigate_direction(&compute_layout(&group, bounds, divider).0, id, dir)
    {
        room.select_tab_by_id(&target);
        app.observe_layout_change();
    }
}

pub(crate) fn begin_pane_drag<H: LayoutHost>(
    app: &mut H,
    hit: &DividerHit,
    position: Point<Pixels>,
) {
    if !app.active_scope_available() {
        return;
    }
    if !app.is_active_connected() || hit.parent_extent <= 0. {
        return;
    }
    if !app
        .room()
        .is_some_and(|room| room.active_group() == room.projected_active_group().as_ref())
    {
        return;
    }
    app.cancel_terminal_mouse();
    let Some(room) = app.room() else {
        return;
    };
    let (canvas_origin, grab_offset) = match hit.axis {
        SplitAxis::Horizontal => (
            app.layout_state().canvas.x,
            f32::from(position.x) - app.layout_state().canvas.x - hit.rect.x,
        ),
        SplitAxis::Vertical => (
            app.layout_state().canvas.y,
            f32::from(position.y) - app.layout_state().canvas.y - hit.rect.y,
        ),
    };
    app.layout_state_mut().pane_drag = Some(PaneDrag {
        host_id: app.active_host_id().to_owned(),
        room_id: room.id.clone(),
        group_idx: room.selected_group,
        path: hit.path.clone(),
        axis: hit.axis,
        parent_origin: hit.parent_origin,
        parent_extent: hit.parent_extent,
        canvas_origin,
        grab_offset,
        dirty: false,
    });
}

pub(crate) fn move_pane_divider<H: LayoutHost>(app: &mut H, position: Point<Pixels>) -> bool {
    let Some(mut drag) = app.layout_state_mut().pane_drag.take() else {
        return false;
    };
    let ratio = drag.ratio_for_position(position);
    let Some(group) = app
        .layout_room_mut(&drag.host_id, &drag.room_id)
        .and_then(|room| room.layout.groups.get_mut(drag.group_idx))
    else {
        return false;
    };
    let changed =
        ratio_at(group, &drag.path) != Some(ratio) && set_ratio_at(group, &drag.path, ratio);
    drag.dirty |= changed;
    app.layout_state_mut().pane_drag = Some(drag);
    changed
}

pub(crate) fn finish_pane_drag<H: LayoutHost>(app: &mut H) -> bool {
    let Some(drag) = app.layout_state_mut().pane_drag.take() else {
        return false;
    };
    if drag.dirty
        && let Some(room) = app.layout_room(&drag.host_id, &drag.room_id)
    {
        app.set_room_layout(
            &drag.host_id,
            drag.room_id,
            app.catalog_seq(&drag.host_id),
            room.layout.clone(),
        );
    }
    true
}

pub(crate) fn begin_sidebar_split_drag<H: LayoutHost>(app: &mut H, position: Point<Pixels>) {
    if app.has_blocking_overlay() {
        return;
    }
    let Some(divider) = app.layout_state().sidebar_divider_bounds.get() else {
        return;
    };
    let usable =
        usable_sidebar_split_height(app.layout_state().sidebar_split_bounds.get(), Some(divider));
    if usable <= 2. * app.ui_scale().px(SIDEBAR_PANE_MIN_HEIGHT) {
        return;
    }
    app.cancel_terminal_mouse();
    app.layout_state_mut().sidebar_drag = None;
    finish_pane_drag(app);
    let y = f32::from(position.y);
    app.layout_state_mut().sidebar_split_drag = Some(SidebarSplitDrag {
        grab_offset: y - f32::from(divider.top()),
        start_y: y,
        moved: false,
    });
}

pub(crate) fn move_sidebar_split_divider<H: LayoutHost>(
    app: &mut H,
    position: Point<Pixels>,
) -> bool {
    let min_pane_px = app.ui_scale().px(SIDEBAR_PANE_MIN_HEIGHT);
    app.layout_state_mut()
        .move_sidebar_split(f32::from(position.y), min_pane_px)
}

pub(crate) fn finish_sidebar_split_drag<H: LayoutHost>(app: &mut H) -> bool {
    app.layout_state_mut().sidebar_split_drag.take().is_some()
}

pub(crate) fn end_resize_drag<H: LayoutHost>(
    app: &mut H,
    event: &MouseUpEvent,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    app.terminal_mouse_up(event, window, cx);
    if event.button == MouseButton::Left {
        app.layout_state_mut().sidebar_drag = None;
        let split_ended = finish_sidebar_split_drag(app);
        if finish_pane_drag(app) || split_ended {
            cx.notify();
        }
    }
}

pub(crate) fn sidebar_layout<H: LayoutHost>(app: &H, viewport_width: f32) -> (f32, f32) {
    let sidebar = sidebar_px(
        app.layout_state().sidebar_base,
        app.ui_scale(),
        viewport_width,
    );
    let divider = app
        .ui_scale()
        .px(DIVIDER_WIDTH)
        .min((viewport_width - sidebar - 1.).max(0.));
    (sidebar, divider)
}

pub(crate) fn tab_drag_allowed<H: LayoutHost>(app: &H) -> bool {
    app.show_tab_controls()
        && app.active_scope_available()
        && app.layout_state().pane_drag.is_none()
        && app.layout_state().sidebar_drag.is_none()
        && app.layout_state().sidebar_split_drag.is_none()
        && !app.has_blocking_overlay()
        && !app.has_plugin_tui()
}

pub(crate) fn tab_drag_source<H: LayoutHost>(
    app: &H,
    drag: &TabDrag,
) -> Option<(Vec<(usize, PaneNode)>, usize)> {
    let room = app.room()?;
    if !tab_drag_allowed(app)
        || app.active_host_id() != drag.host_id
        || app.connection_id(&drag.host_id) != Some(drag.conn_id)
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

fn tab_drag_index<H: LayoutHost>(app: &H, drag: &TabDrag, painted_ids: &[String]) -> Option<usize> {
    let (groups, src) = tab_drag_source(app, drag)?;
    groups
        .iter()
        .map(|(_, group)| first_leaf(group))
        .eq(painted_ids.iter().map(String::as_str))
        .then_some(src)
}

fn tab_insert_slot<H: LayoutHost>(
    app: &H,
    pos: Point<Pixels>,
    src: usize,
    count: usize,
) -> Option<usize> {
    if !app.layout_state().tab_scroll.bounds().contains(&pos) {
        return None;
    }
    // ScrollHandle has GPUI's prepainted bounds, before applying the scroll offset.
    let x = pos.x - app.layout_state().tab_scroll.offset().x;
    let mut before = count;
    for i in 0..count {
        if x < app.layout_state().tab_scroll.bounds_for_item(i)?.center().x {
            before = i;
            break;
        }
    }
    (!(src..=src + 1).contains(&before)).then_some(before)
}

pub(crate) fn start_tab_drag<H: LayoutHost>(
    app: &mut H,
    drag: &TabDrag,
    painted_ids: Rc<Vec<String>>,
    window: &Window,
    cx: &mut Context<H>,
) {
    // GPUI only publishes the typed drag after this callback (after capture on the first move).
    app.layout_state_mut().tab_drag = Some(TabDragState {
        source: drag.clone(),
        insert_before_vis: tab_drag_index(app, drag, &painted_ids)
            .and_then(|src| tab_insert_slot(app, window.mouse_position(), src, painted_ids.len())),
        painted_ids,
        invalidated: false,
    });
    cx.notify();
}

pub(crate) fn move_tab_drag<H: LayoutHost>(
    app: &mut H,
    event: &DragMoveEvent<TabDrag>,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    let Some(state) = app.layout_state().tab_drag.as_ref() else {
        return;
    };
    let drag = event.drag(cx);
    if !state.invalidated
        && let Some(src) = tab_drag_index(app, drag, &state.painted_ids)
    {
        let before = tab_insert_slot(app, event.event.position, src, state.painted_ids.len());
        if state.insert_before_vis != before {
            app.layout_state_mut()
                .tab_drag
                .as_mut()
                .unwrap()
                .insert_before_vis = before;
            cx.notify();
        }
    } else {
        cancel_tab_drag(app, window, cx);
    }
}

pub(crate) fn drop_tab_drag<H: LayoutHost>(
    app: &mut H,
    drag: &TabDrag,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    if let Some(state) = app.layout_state_mut().tab_drag.take() {
        // Mouse-up can land somewhere other than the last mouse-move point.
        if !state.invalidated
            && state.source == *drag
            && let Some(src) = tab_drag_index(app, drag, &state.painted_ids)
            && let Some(before) =
                tab_insert_slot(app, window.mouse_position(), src, state.painted_ids.len())
        {
            app.insert_tab_group(drag, before);
        }
        cx.notify();
    }
}

pub(crate) fn cancel_tab_drag<H: LayoutHost>(
    app: &mut H,
    window: &mut Window,
    cx: &mut Context<H>,
) -> bool {
    if app.layout_state_mut().tab_drag.take().is_none() {
        return false;
    }
    cx.stop_active_drag(window);
    cx.notify();
    true
}

pub(crate) fn tab_drag_is_current<H: LayoutHost>(app: &H, state: &TabDragState) -> bool {
    !state.invalidated && tab_drag_index(app, &state.source, &state.painted_ids).is_some()
}

pub(crate) fn invalidate_tab_drag<H: LayoutHost>(app: &mut H) {
    if let Some(drag) = app.layout_state_mut().tab_drag.as_mut() {
        drag.invalidated = true;
        drag.insert_before_vis = None;
    }
}

pub(crate) fn move_sidebar_divider<H: LayoutHost>(
    app: &mut H,
    x: f32,
    viewport_width: f32,
    rendered: f32,
) -> bool {
    let scale = app.ui_scale();
    let state = app.layout_state_mut();
    let Some(offset) = state.sidebar_drag else {
        return false;
    };
    let new_px = (x - offset).min(sidebar_max_px(viewport_width));
    let base = (new_px / scale.factor()).clamp(SIDEBAR_MIN, SIDEBAR_MAX);
    if base == state.sidebar_base {
        return false;
    }
    state.sidebar_base = base;
    sidebar_px(base, scale, viewport_width) != rendered
}

pub(crate) fn pane_at_window_point<H: LayoutHost>(app: &H, x: f32, y: f32) -> Option<TabId> {
    if !app.layout_state().viewport_measured {
        return None;
    }
    let (x, y) = (
        x - app.layout_state().canvas.x,
        y - app.layout_state().canvas.y,
    );
    let contains = |r: PaneRect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
    if !contains(canvas_bounds(app)) {
        return None;
    }
    pane_geometry(app)
        .0
        .into_iter()
        .find_map(|(id, rect)| contains(rect).then_some(id))
}
