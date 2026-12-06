use crate::PANE_INSET;
use crate::ui_scale::UiScale;
use ddg_agents_proto::host::{MAX_SPLIT_RATIO_BP, MIN_SPLIT_RATIO_BP, PaneNode, SplitAxis, TabId};
use gpui::{Bounds, Pixels};

pub const PANE_DIVIDER: f32 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaneRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitSide {
    First,
    Second,
}

pub type SplitPath = Vec<SplitSide>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavDir {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DividerHit {
    pub path: SplitPath,
    pub axis: SplitAxis,
    pub rect: PaneRect,
    pub parent_origin: f32,
    pub parent_extent: f32,
}

pub fn compute_layout(
    node: &PaneNode,
    bounds: PaneRect,
    divider_px: f32,
) -> (Vec<(TabId, PaneRect)>, Vec<DividerHit>) {
    fn visit(
        node: &PaneNode,
        bounds: PaneRect,
        divider: f32,
        path: &mut SplitPath,
        panes: &mut Vec<(TabId, PaneRect)>,
        dividers: &mut Vec<DividerHit>,
    ) {
        match node {
            PaneNode::Leaf { tab_id } => panes.push((tab_id.clone(), bounds)),
            PaneNode::Split {
                axis,
                ratio_bp,
                first,
                second,
            } => {
                let horizontal = *axis == SplitAxis::Horizontal;
                let (origin, extent) = if horizontal {
                    (bounds.x, bounds.w)
                } else {
                    (bounds.y, bounds.h)
                };
                let avail = (extent - divider).max(0.0);
                let first_extent = (avail * (f32::from(*ratio_bp) / 10_000.0)).round();
                let along_axis = |origin, extent| {
                    if horizontal {
                        PaneRect {
                            x: origin,
                            w: extent,
                            ..bounds
                        }
                    } else {
                        PaneRect {
                            y: origin,
                            h: extent,
                            ..bounds
                        }
                    }
                };
                dividers.push(DividerHit {
                    path: path.clone(),
                    axis: *axis,
                    rect: along_axis(origin + first_extent, divider),
                    parent_origin: origin,
                    parent_extent: avail,
                });
                path.push(SplitSide::First);
                visit(
                    first,
                    along_axis(origin, first_extent),
                    divider,
                    path,
                    panes,
                    dividers,
                );
                *path.last_mut().expect("pushed split side") = SplitSide::Second;
                visit(
                    second,
                    along_axis(
                        origin + first_extent + divider,
                        (avail - first_extent).max(0.0),
                    ),
                    divider,
                    path,
                    panes,
                    dividers,
                );
                path.pop();
            }
        }
    }

    let mut panes = Vec::new();
    let mut dividers = Vec::new();
    visit(
        node,
        bounds,
        divider_px,
        &mut Vec::new(),
        &mut panes,
        &mut dividers,
    );
    (panes, dividers)
}

pub fn pane_grid(rect: PaneRect, font_w: f32, font_h: f32) -> (u16, u16) {
    (
        ((rect.w - 2.0) / font_w).floor().clamp(1.0, 500.0) as u16,
        ((rect.h - 2.0) / font_h).floor().clamp(1.0, 300.0) as u16,
    )
}

pub fn ratio_bp_from_cursor(cursor: f32, parent_origin: f32, parent_extent: f32) -> u16 {
    (((cursor - parent_origin) / parent_extent.max(1.0)) * 10_000.0)
        .round()
        .clamp(f32::from(MIN_SPLIT_RATIO_BP), f32::from(MAX_SPLIT_RATIO_BP)) as u16
}

pub fn set_ratio_at(node: &mut PaneNode, path: &[SplitSide], ratio_bp: u16) -> bool {
    let PaneNode::Split {
        first,
        second,
        ratio_bp: ratio,
        ..
    } = node
    else {
        return false;
    };
    match path.split_first() {
        None => {
            *ratio = ratio_bp.clamp(MIN_SPLIT_RATIO_BP, MAX_SPLIT_RATIO_BP);
            true
        }
        Some((side, rest)) => set_ratio_at(
            match side {
                SplitSide::First => first,
                SplitSide::Second => second,
            },
            rest,
            ratio_bp,
        ),
    }
}

pub fn ratio_at(node: &PaneNode, path: &[SplitSide]) -> Option<u16> {
    let PaneNode::Split {
        first,
        second,
        ratio_bp,
        ..
    } = node
    else {
        return None;
    };
    match path.split_first() {
        None => Some(*ratio_bp),
        Some((SplitSide::First, rest)) => ratio_at(first, rest),
        Some((SplitSide::Second, rest)) => ratio_at(second, rest),
    }
}

pub fn navigate_direction(
    panes: &[(TabId, PaneRect)],
    focused: &str,
    dir: NavDir,
) -> Option<TabId> {
    let (_, focus) = panes.iter().find(|(id, _)| id == focused)?;
    let axes = |rect: &PaneRect| match dir {
        NavDir::Left => (-rect.x - rect.w, rect.w, rect.y, rect.h),
        NavDir::Right => (rect.x, rect.w, rect.y, rect.h),
        NavDir::Up => (-rect.y - rect.h, rect.h, rect.x, rect.w),
        NavDir::Down => (rect.y, rect.h, rect.x, rect.w),
    };
    let (start, size, cross, cross_size) = axes(focus);
    panes
        .iter()
        .filter_map(|(id, rect)| {
            let (other, _, other_cross, other_size) = axes(rect);
            let gap = other - (start + size);
            if id == focused || gap < 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
                return None;
            }
            let overlap =
                (cross + cross_size).min(other_cross + other_size) - cross.max(other_cross);
            let center_distance =
                ((cross + cross_size / 2.0) - (other_cross + other_size / 2.0)).abs();
            Some((overlap <= 0.0, gap, center_distance, id))
        })
        .min_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.total_cmp(&b.1))
                .then(a.2.total_cmp(&b.2))
        })
        .map(|(_, _, _, id)| id.clone())
}

pub(crate) const SIDEBAR_MIN: f32 = 136.;
pub(crate) const SIDEBAR_MAX: f32 = 357.;
pub(crate) const SIDEBAR_SPLIT_DEFAULT_RATIO: f32 = 0.6;
pub(crate) const SIDEBAR_SPLIT_FALLBACK_MIN_RATIO: f32 = 0.1;
pub(crate) const SIDEBAR_SPLIT_FALLBACK_MAX_RATIO: f32 = 0.9;
pub(crate) const SIDEBAR_PANE_MIN_HEIGHT: f32 = 48.;
pub(crate) const DIVIDER_WIDTH: f32 = 5.;
pub(crate) const PANE_HEADER_HEIGHT: f32 = 19.;

pub(crate) fn usable_sidebar_split_height(
    split: Option<Bounds<Pixels>>,
    divider: Option<Bounds<Pixels>>,
) -> f32 {
    match (split, divider) {
        (Some(split), Some(divider)) => f32::from(split.size.height - divider.size.height).max(0.),
        _ => 0.,
    }
}

pub(crate) fn sidebar_split_bounds_ratio(usable_height: f32, min_pane_px: f32) -> (f32, f32) {
    if !usable_height.is_finite() || usable_height <= 0. {
        return (
            SIDEBAR_SPLIT_FALLBACK_MIN_RATIO,
            SIDEBAR_SPLIT_FALLBACK_MAX_RATIO,
        );
    }
    let min_px = if min_pane_px.is_finite() {
        min_pane_px.max(0.)
    } else {
        0.
    };
    if usable_height <= 2. * min_px {
        return (0.5, 0.5);
    }
    let min = (min_px / usable_height).clamp(0., 0.5);
    (min, 1. - min)
}

pub(crate) fn effective_sidebar_split_ratio(
    stored_ratio: f32,
    usable_height: f32,
    min_pane_px: f32,
) -> f32 {
    let ratio = if stored_ratio.is_finite() {
        stored_ratio
    } else {
        SIDEBAR_SPLIT_DEFAULT_RATIO
    };
    let (min, max) = sidebar_split_bounds_ratio(usable_height, min_pane_px);
    ratio.clamp(min, max)
}

pub(crate) fn sidebar_max_px(viewport_width: f32) -> f32 {
    (viewport_width * 0.55).round()
}

pub(crate) fn sidebar_px(base: f32, scale: UiScale, viewport_width: f32) -> f32 {
    let width = scale
        .px(base)
        .clamp(scale.px(SIDEBAR_MIN), scale.px(SIDEBAR_MAX));
    // The viewport cap takes precedence over the scaled minimum in narrow windows.
    width.min(sidebar_max_px(viewport_width))
}

pub(crate) fn pane_header_height(scale: UiScale, split: bool) -> f32 {
    if split {
        scale.px(PANE_HEADER_HEIGHT)
    } else {
        0.
    }
}

pub(crate) fn pane_body_rect(rect: PaneRect, header_h: f32) -> PaneRect {
    PaneRect {
        y: rect.y + header_h,
        h: (rect.h - header_h).max(0.),
        ..rect
    }
}

pub(crate) fn scaled_pane_grid(
    rect: PaneRect,
    width: f32,
    height: f32,
    scale: UiScale,
) -> (u16, u16) {
    // pane_grid already subtracts the two base insets.
    let extra_inset = 2. * (scale.px(PANE_INSET) - PANE_INSET);
    pane_grid(
        PaneRect {
            w: rect.w - extra_inset,
            h: rect.h - extra_inset,
            ..rect
        },
        width,
        height,
    )
}
