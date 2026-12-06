mod controller;
mod drag;
mod geometry;
mod host;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use controller::canvas_bounds;
pub(crate) use controller::{
    TabDragPreview, begin_pane_drag, begin_sidebar_split_drag, can_split, cancel_tab_drag,
    drop_tab_drag, end_resize_drag, finish_pane_drag, finish_sidebar_split_drag,
    focus_direction, invalidate_tab_drag, move_pane_divider, move_sidebar_divider,
    move_sidebar_split_divider, move_tab_drag, pane_at_window_point, pane_geometry, sidebar_layout,
    split_focused, start_tab_drag, tab_drag_allowed, tab_drag_is_current, tab_drag_source,
    toggle_zoom, unsplit_focused,
};
pub(crate) use drag::{PaneDrag, SidebarSplitDrag, TabDrag, TabDragState};
use geometry::SIDEBAR_SPLIT_DEFAULT_RATIO;
pub(crate) use geometry::{
    DIVIDER_WIDTH, DividerHit, NavDir, PANE_DIVIDER, PaneRect, SIDEBAR_MAX, SIDEBAR_MIN,
    SIDEBAR_PANE_MIN_HEIGHT, SplitPath, compute_layout, effective_sidebar_split_ratio,
    navigate_direction, pane_body_rect, pane_header_height, ratio_at, ratio_bp_from_cursor,
    scaled_pane_grid, set_ratio_at, sidebar_max_px, sidebar_px, usable_sidebar_split_height,
};
pub(crate) use host::LayoutHost;

use gpui::{Bounds, Pixels, ScrollHandle};
use std::{cell::Cell, rc::Rc};

pub(crate) struct LayoutDragState {
    pub(crate) sidebar_base: f32,
    pub(crate) sidebar_drag: Option<f32>,
    pub(crate) sidebar_split_ratio: f32,
    pub(crate) sidebar_split_drag: Option<SidebarSplitDrag>,
    pub(crate) sidebar_split_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(crate) sidebar_divider_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(crate) pane_drag: Option<PaneDrag>,
    pub(crate) tab_drag: Option<TabDragState>,
    pub(crate) tab_scroll: ScrollHandle,
    pub(crate) canvas: PaneRect,
    pub(crate) viewport_grid: (u16, u16),
    pub(crate) viewport_measured: bool,
}
impl Default for LayoutDragState {
    fn default() -> Self {
        Self {
            sidebar_base: 190.,
            sidebar_drag: None,
            sidebar_split_ratio: SIDEBAR_SPLIT_DEFAULT_RATIO,
            sidebar_split_drag: None,
            sidebar_split_bounds: Rc::default(),
            sidebar_divider_bounds: Rc::default(),
            pane_drag: None,
            tab_drag: None,
            tab_scroll: ScrollHandle::new(),
            canvas: PaneRect {
                x: 0.,
                y: 0.,
                w: 1.,
                h: 1.,
            },
            viewport_grid: (80, 24),
            viewport_measured: false,
        }
    }
}
