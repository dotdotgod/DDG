use super::geometry::{effective_sidebar_split_ratio, usable_sidebar_split_height};
use super::{SplitPath, ratio_at, ratio_bp_from_cursor, set_ratio_at};
use crate::{RoomId, TabId, WorktreeScope};
use ddg_agents_proto::host::{RoomLayout, SplitAxis};
use gpui::{Pixels, Point, SharedString};
use std::rc::Rc;
#[derive(Clone, Copy, Debug)]
pub(crate) struct SidebarSplitDrag {
    pub(crate) grab_offset: f32,
    pub(crate) start_y: f32,
    pub(crate) moved: bool,
}
pub(crate) struct PaneDrag {
    pub(crate) host_id: String,
    pub(crate) room_id: RoomId,
    pub(crate) group_idx: usize,
    pub(crate) path: SplitPath,
    pub(crate) axis: SplitAxis,
    pub(crate) parent_origin: f32,
    pub(crate) parent_extent: f32,
    pub(crate) canvas_origin: f32,
    pub(crate) grab_offset: f32,
    pub(crate) dirty: bool,
}

impl PaneDrag {
    pub(crate) fn ratio_for_position(&self, position: Point<Pixels>) -> u16 {
        let cursor = f32::from(match self.axis {
            SplitAxis::Horizontal => position.x,
            SplitAxis::Vertical => position.y,
        }) - self.canvas_origin
            - self.grab_offset;
        ratio_bp_from_cursor(cursor, self.parent_origin, self.parent_extent)
    }

    pub(crate) fn preserve_preview(&self, previous: &RoomLayout, next: &mut RoomLayout) -> bool {
        let Some((old, new)) = previous
            .groups
            .get(self.group_idx)
            .zip(next.groups.get_mut(self.group_idx))
        else {
            return false;
        };
        let Some(ratio) = ratio_at(old, &self.path) else {
            return false;
        };
        let mut preview = new.clone();
        // Preserve the local ratio only while the dragged divider still represents the same split.
        if !set_ratio_at(&mut preview, &self.path, ratio) || preview != *old {
            return false;
        }
        if self.dirty {
            *new = preview;
        }
        true
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabDrag {
    pub host_id: String,
    pub conn_id: u64,
    pub room_id: RoomId,
    pub scope: Option<WorktreeScope>,
    pub primary_tab_id: TabId,
    pub label: SharedString,
}

pub(crate) struct TabDragState {
    pub source: TabDrag,
    // Don't reinterpret the target if a catalog update changes the visible order mid-drag.
    pub(super) painted_ids: Rc<Vec<String>>,
    pub insert_before_vis: Option<usize>,
    pub(super) invalidated: bool,
}

impl super::LayoutDragState {
    pub(super) fn move_sidebar_split(&mut self, y: f32, min_pane_px: f32) -> bool {
        let (Some(mut drag), Some(split)) =
            (self.sidebar_split_drag, self.sidebar_split_bounds.get())
        else {
            return false;
        };
        let usable = usable_sidebar_split_height(Some(split), self.sidebar_divider_bounds.get());
        if usable <= 2. * min_pane_px || !drag.moved && (y - drag.start_y).abs() < 0.5 {
            return false;
        }
        drag.moved = true;
        self.sidebar_split_drag = Some(drag);
        let prev_effective =
            effective_sidebar_split_ratio(self.sidebar_split_ratio, usable, min_pane_px);
        let new_rooms_h = y - drag.grab_offset - f32::from(split.top());
        let next = effective_sidebar_split_ratio(new_rooms_h / usable, usable, min_pane_px);
        if (next - prev_effective).abs() < 1e-6 {
            return false;
        }
        self.sidebar_split_ratio = next;
        true
    }
}
