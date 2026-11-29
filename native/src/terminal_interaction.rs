use ddg_agents_proto::host::TabId;
use ddg_agents_proto::terminal::ControlMode;
use ddg_agents_vt::Vt;
use ddg_agents_vt::terminal::{
    MouseAction, MouseButton as VtButton, MouseInput, MouseModes, PasteError, Scrollbar, SelectionKind,
};
use gpui::{Bounds, Keystroke, Modifiers, MouseButton, NavigationDirection, Pixels, Point};
use std::time::Duration;

#[derive(Default)]
pub(super) struct ScrollAccumulator {
    remainder_px: f32,
    route: Option<WheelRoute>,
}

impl ScrollAccumulator {
    pub(super) fn reset(&mut self) {
        self.remainder_px = 0.;
    }

    pub(super) fn set_route(&mut self, route: WheelRoute) {
        if self.route != Some(route) {
            self.reset();
            self.route = Some(route);
        }
    }

    pub(super) fn rows(&mut self, delta_y_px: f32, cell_h: f32) -> isize {
        if !delta_y_px.is_finite() || !cell_h.is_finite() || cell_h <= 0. {
            self.reset();
            return 0;
        }
        if delta_y_px == 0. {
            return 0;
        }
        if self.remainder_px.is_sign_negative() != delta_y_px.is_sign_negative() {
            self.reset();
        }
        let total = self.remainder_px + delta_y_px;
        if !total.is_finite() {
            self.reset();
            return 0;
        }
        self.remainder_px = total % cell_h;
        ((total / cell_h).trunc() as isize).saturating_neg()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Viewport {
    pub(super) visible_rows: u16,
    pub(super) max_local: u16,
    pub(super) first_visible_row: u16,
    pub(super) vt_history: u64,
    pub(super) effective_from_bottom: u16,
    pub(super) scrollbar: Scrollbar,
}

impl Viewport {
    pub(super) fn new(
        vt_rows: u16,
        bar: Scrollbar,
        bounds: Option<Bounds<Pixels>>,
        cell_h: f32,
        local: u16,
    ) -> Self {
        let visible_rows = bounds
            .map(|b| f32::from(b.size.height))
            .filter(|h| h.is_finite() && *h > 0. && cell_h.is_finite() && cell_h > 0.)
            .map_or(vt_rows, |h| ((h / cell_h) as u16).max(1).min(vt_rows));
        let max_local = vt_rows - visible_rows;
        let vt_history = history_rows(bar);
        let effective_from_bottom = if vt_history > 0 {
            max_local
        } else {
            local.min(max_local)
        };
        let first_visible_row = max_local - effective_from_bottom;
        Self {
            visible_rows,
            max_local,
            first_visible_row,
            vt_history,
            effective_from_bottom,
            scrollbar: Scrollbar {
                total: bar.total.max(u64::from(vt_rows)),
                offset: bar.offset.saturating_add(u64::from(first_visible_row)),
                len: u64::from(visible_rows),
            },
        }
    }

    pub(super) fn ensure_vt_row_visible(self, local: &mut u16, row: u16, top_margin: u16) -> bool {
        if self.visible_rows == 0 {
            return false;
        }
        let margin = top_margin.min(self.visible_rows - 1);
        let first = self.first_visible_row;
        let new_first = first.clamp(
            row.saturating_sub(self.visible_rows - 1),
            row.saturating_sub(margin),
        ).min(self.max_local);
        *local = self.max_local - new_first;
        new_first != first
    }

    pub(super) fn history(self) -> u64 {
        self.vt_history.saturating_add(u64::from(self.effective_from_bottom))
    }

    pub(super) fn hit(
        self,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        (cell_w, cell_h): (f32, f32),
        cols: u16,
    ) -> Option<CellHit> {
        let mut bounds = bounds;
        bounds.size.height = bounds
            .size
            .height
            .min(gpui::px(f32::from(self.visible_rows) * cell_h));
        let mut hit = hit_test_cell(bounds, position, cell_w, cell_h, cols, self.visible_rows)?;
        hit.row += self.first_visible_row;
        Some(hit)
    }

    pub(super) fn scroll(self, vt: &mut Vt, local: &mut u16, delta: isize) -> bool {
        if delta == 0 {
            return false;
        }
        let offset = vt.scrollbar().offset;
        let from_bottom = self.effective_from_bottom;
        if delta < 0 {
            let local_delta = delta.unsigned_abs().min(usize::from(self.max_local - from_bottom));
            *local = from_bottom + local_delta as u16;
            if !vt.alt_screen() {
                vt.scroll(delta + local_delta as isize);
            }
        } else if delta > 0 {
            if !vt.alt_screen() && self.vt_history > 0 {
                vt.scroll((delta as u64).min(self.vt_history) as isize);
            }
            let consumed = vt.scrollbar().offset.saturating_sub(offset);
            let remaining = (delta as u64).saturating_sub(consumed);
            *local = from_bottom.saturating_sub(remaining.min(u64::from(from_bottom)) as u16);
        }
        vt.scrollbar().offset != offset || *local != from_bottom
    }

    pub(super) fn scroll_shortcut(
        self,
        vt: &mut Vt,
        local: &mut u16,
        shortcut: TerminalShortcut,
    ) -> bool {
        let page = self.visible_rows as isize;
        match shortcut {
            TerminalShortcut::ScrollPageUp => self.scroll(vt, local, -page),
            TerminalShortcut::ScrollPageDown => self.scroll(vt, local, page),
            TerminalShortcut::ScrollTop | TerminalShortcut::ScrollBottom => {
                let top = shortcut == TerminalShortcut::ScrollTop;
                *local = if top { self.max_local } else { 0 };
                let offset = vt.scrollbar().offset;
                if !vt.alt_screen() {
                    if top {
                        vt.scroll_to_top();
                    } else {
                        vt.scroll_to_bottom();
                    }
                }
                *local != self.effective_from_bottom || offset != vt.scrollbar().offset
            }
            TerminalShortcut::Copy | TerminalShortcut::Paste => false,
        }
    }
}

pub(super) fn is_find_shortcut(key: &gpui::Keystroke, mac: bool) -> bool {
    let m = key.modifiers;
    key.key.eq_ignore_ascii_case("f") && !m.alt && !m.function
        && if mac { m.platform && !m.control && !m.shift } else { m.control && m.shift && !m.platform }
}

pub(super) fn history_rows(bar: Scrollbar) -> u64 {
    bar.total.saturating_sub(bar.offset.saturating_add(bar.len))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CellHit {
    pub(super) col: u16,
    pub(super) row: u16,
    pub(super) vertical_outside: isize,
}

fn relative_position(bounds: Bounds<Pixels>, position: Point<Pixels>) -> Option<(f32, f32)> {
    let x = f32::from(position.x - bounds.origin.x);
    let y = f32::from(position.y - bounds.origin.y);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    (x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0. && h > 0.)
        .then_some((x, y))
}

pub(super) fn hit_test_cell(
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    cell_w: f32,
    cell_h: f32,
    cols: u16,
    rows: u16,
) -> Option<CellHit> {
    if cols == 0
        || rows == 0
        || !cell_w.is_finite()
        || !cell_h.is_finite()
        || cell_w <= 0.
        || cell_h <= 0.
    {
        return None;
    }
    let (x, y) = relative_position(bounds, position)?;
    let vertical_outside = if y < 0. {
        -1
    } else if y >= f32::from(bounds.size.height) {
        1
    } else {
        0
    };
    Some(CellHit {
        col: ((x / cell_w) as u16).min(cols - 1),
        row: ((y / cell_h) as u16).min(rows - 1),
        vertical_outside,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PointerRoute {
    App,
    Local,
}

pub(super) fn pointer_route(can_report: bool, tracking: bool, shift: bool) -> PointerRoute {
    if can_report && tracking && !shift {
        PointerRoute::App
    } else {
        PointerRoute::Local
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WheelRoute {
    App,
    Alternate,
    Local,
    Ignore,
}

pub(super) fn wheel_route(can_report: bool, vt: &Vt, shift: bool, local_alt: bool) -> WheelRoute {
    let tracking = vt.mouse_tracking();
    if pointer_route(can_report, tracking, shift) == PointerRoute::App {
        WheelRoute::App
    } else if !vt.alt_screen() || local_alt {
        WheelRoute::Local
    } else if can_report && !tracking && !shift && vt.alt_scroll() {
        WheelRoute::Alternate
    } else {
        WheelRoute::Ignore
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct MouseTarget {
    pub(super) host_id: String,
    pub(super) tab_id: TabId,
    pub(super) run_generation: u64,
    pub(super) channel: Option<u32>,
    pub(super) mode: ControlMode,
    pub(super) running: bool,
    pub(super) connected: bool,
    pub(super) can_report: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct GestureModes {
    alt: bool,
    tracking: bool,
    mouse: MouseModes,
}

impl GestureModes {
    pub(super) fn read(vt: &Vt) -> Self {
        Self {
            alt: vt.alt_screen(),
            tracking: vt.mouse_tracking(),
            mouse: vt.mouse_modes(),
        }
    }
}

pub(super) const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

pub(super) enum TerminalMouseState {
    Selecting {
        target: MouseTarget,
        modes: GestureModes,
        anchor_px: Point<Pixels>,
        anchor_cell: (u16, u16),
        active: bool,
        click_count: usize,
        last_cell: (u16, u16),
    },
    AppMouse {
        target: MouseTarget,
        modes: GestureModes,
        button: MouseButton,
    },
}

impl TerminalMouseState {
    pub(super) fn target(&self) -> &MouseTarget {
        match self {
            Self::Selecting { target, .. } | Self::AppMouse { target, .. } => target,
        }
    }

    pub(super) fn matches(&self, target: &MouseTarget, vt: &Vt) -> bool {
        let modes = match self {
            Self::Selecting { modes, .. } | Self::AppMouse { modes, .. } => modes,
        };
        self.target() == target && *modes == GestureModes::read(vt)
    }

    pub(super) fn start_selection(
        target: MouseTarget,
        vt: &mut Vt,
        position: Point<Pixels>,
        hit: CellHit,
        click_count: usize,
    ) -> Self {
        let kind = match click_count {
            0 | 1 => SelectionKind::Cell,
            2 => SelectionKind::Word,
            _ => SelectionKind::Line,
        };
        vt.select_start(hit.col, hit.row, kind);
        Self::Selecting {
            target,
            modes: GestureModes::read(vt),
            anchor_px: position,
            anchor_cell: (hit.col, hit.row),
            active: false,
            click_count,
            last_cell: (hit.col, hit.row),
        }
    }

    pub(super) fn update_selection(
        &mut self,
        vt: &mut Vt,
        position: Point<Pixels>,
        hit: CellHit,
    ) -> bool {
        let Self::Selecting {
            anchor_px,
            anchor_cell,
            active,
            click_count,
            last_cell,
            ..
        } = self
        else {
            return false;
        };
        let cell = (hit.col, hit.row);
        // A stationary single click stays unselected even if the body moved.
        let still_clicking =
            !*active && *click_count < 2 && (position == *anchor_px || cell == *anchor_cell);
        if still_clicking || cell == *last_cell || !vt.select_update(hit.col, hit.row) {
            return false;
        }
        *last_cell = cell;
        *active = true;
        true
    }

    pub(super) fn autoscroll(
        &mut self,
        vt: &mut Vt,
        hit: CellHit,
        viewport: Viewport,
        local: &mut u16,
    ) -> bool {
        let Self::Selecting {
            active, last_cell, ..
        } = self
        else {
            return false;
        };
        if !viewport.scroll(vt, local, hit.vertical_outside.signum()) {
            return false;
        }
        let first = if history_rows(vt.scrollbar()) > 0 {
            0
        } else {
            viewport.max_local - *local
        };
        let row = if hit.vertical_outside < 0 {
            first
        } else {
            first + viewport.visible_rows - 1
        };
        if vt.select_update(hit.col, row) {
            *last_cell = (hit.col, row);
            *active = true;
        }
        true
    }
}

fn vt_button(button: MouseButton) -> VtButton {
    match button {
        MouseButton::Left => VtButton::Left,
        MouseButton::Right => VtButton::Right,
        MouseButton::Middle => VtButton::Middle,
        MouseButton::Navigate(NavigationDirection::Back) => VtButton::Eight,
        MouseButton::Navigate(NavigationDirection::Forward) => VtButton::Nine,
    }
}

fn mouse_input(
    vt: &Vt,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    grid: (f32, f32),
    mods: Modifiers,
    action: MouseAction,
    button: Option<VtButton>,
) -> Option<MouseInput> {
    let (cols, rows) = vt.size();
    let hit = hit_test_cell(bounds, position, grid.0, grid.1, cols, rows)?;
    let (x, y) = relative_position(bounds, position)?;
    let cell_size = (grid.0.ceil() as u32, grid.1.ceil() as u32);
    // Scale subcell pixels into the encoder's integer cell grid, so a
    // fractional font advance doesn't drift into adjacent reported columns.
    let axis = |pos: f32, size: f32, cell: u16, encoded: u32| {
        let fraction = (pos / size - f32::from(cell)).clamp(0., 0.999);
        (f32::from(cell) + fraction) * encoded as f32
    };
    Some(MouseInput {
        action,
        button,
        any_button_pressed: button.is_some() && action != MouseAction::Release,
        shift: mods.shift,
        ctrl: mods.control,
        alt: mods.alt,
        position: (
            axis(x, grid.0, hit.col, cell_size.0),
            axis(y, grid.1, hit.row, cell_size.1),
        ),
        cell_size,
    })
}

pub(super) fn encode_mouse(
    vt: &mut Vt,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    grid: (f32, f32),
    mods: Modifiers,
    action: MouseAction,
    button: Option<MouseButton>,
) -> Option<Vec<u8>> {
    let input = mouse_input(
        vt,
        bounds,
        position,
        grid,
        mods,
        action,
        button.map(vt_button),
    )?;
    vt.encode_mouse(input)
}

pub(super) fn encode_wheel(
    vt: &mut Vt,
    route: WheelRoute,
    rows: isize,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    grid: (f32, f32),
    mods: Modifiers,
) -> Vec<u8> {
    if rows == 0 {
        return Vec::new();
    }
    let up = rows < 0;
    let packet = match route {
        WheelRoute::App => mouse_input(
            vt,
            bounds,
            position,
            grid,
            mods,
            MouseAction::Press,
            Some(if up {
                VtButton::WheelUp
            } else {
                VtButton::WheelDown
            }),
        )
        .and_then(|input| vt.encode_mouse(input)),
        WheelRoute::Alternate => vt.key(
            if up { "up" } else { "down" },
            false,
            mods.control,
            mods.alt,
        ),
        WheelRoute::Local | WheelRoute::Ignore => None,
    };
    // shortcut: cap pathological wheel events to keep one GPUI dispatch bounded;
    // queue/chunk the excess if a platform ever delivers legitimate >256-row events.
    packet.map_or_else(Vec::new, |packet| {
        packet.repeat(rows.unsigned_abs().min(256))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TerminalShortcut {
    Copy,
    Paste,
    ScrollPageUp,
    ScrollPageDown,
    ScrollTop,
    ScrollBottom,
}

impl TerminalShortcut {
    pub(super) fn from_keystroke(key: &Keystroke, mac: bool) -> Option<Self> {
        let m = key.modifiers;
        if m.alt || m.function {
            return None;
        }
        if (mac && m.platform && !m.control && !m.shift)
            || (!mac && !m.platform && m.control && m.shift)
        {
            return match key.key.as_str() {
                "c" => Some(Self::Copy),
                "v" => Some(Self::Paste),
                _ => None,
            };
        }
        if !m.shift || m.control || m.platform {
            return None;
        }
        match key.key.as_str() {
            "pageup" => Some(Self::ScrollPageUp),
            "pagedown" => Some(Self::ScrollPageDown),
            "home" => Some(Self::ScrollTop),
            "end" => Some(Self::ScrollBottom),
            _ => None,
        }
    }
}

pub(super) fn copy_selection(vt: &Vt, write: impl FnOnce(String)) -> bool {
    let Some(text) = vt.selected_text() else {
        return false;
    };
    write(text);
    true
}

pub(super) fn return_to_bottom(vt: &mut Vt, local: &mut u16) -> bool {
    let had_selection = vt.has_selection();
    if had_selection {
        vt.clear_selection();
    }
    let scrolled = std::mem::take(local) > 0;
    let history = !vt.alt_screen() && history_rows(vt.scrollbar()) > 0;
    if !vt.alt_screen() {
        vt.scroll_to_bottom();
    }
    had_selection || scrolled || history
}

pub(super) type InputTarget = (String, TabId, u64, u32);

// Retain only sanitized PTY bytes, never expose them in banner data or Debug.
pub(super) struct PendingPaste {
    target: InputTarget,
    bytes: Vec<u8>,
    pub(super) line_count: usize,
    pub(super) byte_len: usize,
}

impl PendingPaste {
    pub(super) fn matches(&self, target: Option<&InputTarget>, bracketed: bool) -> bool {
        !bracketed && target == Some(&self.target)
    }

    pub(super) fn into_bytes(
        self,
        target: Option<&InputTarget>,
        bracketed: bool,
    ) -> Option<Vec<u8>> {
        self.matches(target, bracketed).then_some(self.bytes)
    }
}

pub(super) enum Paste {
    Ready(Vec<u8>),
    Confirm(PendingPaste),
}

/// No valid focused control target (including any Peek) means zero clipboard reads.
pub(super) fn prepare_paste(
    target: Option<InputTarget>,
    vt: &Vt,
    read: impl FnOnce() -> Option<String>,
) -> Result<Option<Paste>, PasteError> {
    let Some(target) = target else {
        return Ok(None);
    };
    let Some(text) = read() else {
        return Ok(None);
    };
    let bytes = vt.encode_paste(&text)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if !vt.bracketed_paste() {
        // The VT normalized CR/LF/CRLF to one CR for each submitted newline.
        let breaks = bytes.iter().filter(|&&b| b == b'\r').count();
        if breaks > 0 {
            return Ok(Some(Paste::Confirm(PendingPaste {
                target,
                bytes,
                line_count: breaks + 1,
                byte_len: text.len(),
            })));
        }
    }
    Ok(Some(Paste::Ready(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    fn body() -> Bounds<Pixels> {
        Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(160.), px(40.)),
        }
    }

    fn mouse_target() -> MouseTarget {
        MouseTarget {
            host_id: "host".into(),
            tab_id: "tab".into(),
            run_generation: 1,
            channel: Some(2),
            mode: ControlMode::Control,
            running: true,
            connected: true,
            can_report: true,
        }
    }

    #[test]
    fn fractional_wheel_rows_reset_on_direction_change() {
        let mut scroll = ScrollAccumulator::default();
        assert_eq!(scroll.rows(4., 10.), 0);
        assert_eq!(scroll.rows(4., 10.), 0);
        assert_eq!(scroll.rows(4., 10.), -1);
        assert_eq!(scroll.rows(-8., 10.), 0);
        assert_eq!(scroll.rows(-2., 10.), 1);
        assert_eq!(scroll.rows(f32::NAN, 10.), 0);
        assert_eq!(scroll.rows(1., 0.), 0);
        scroll.set_route(WheelRoute::Local);
        assert_eq!(scroll.rows(8., 10.), 0);
        scroll.set_route(WheelRoute::App);
        assert_eq!(scroll.rows(2., 10.), 0);
    }

    #[test]
    fn hit_test_uses_body_origin_clamps_and_reports_vertical_exit() {
        let hit = |x, y| hit_test_cell(body(), point(px(x), px(y)), 8., 10., 20, 4);
        assert_eq!(
            hit(19., 30.),
            Some(CellHit {
                col: 1,
                row: 1,
                vertical_outside: 0
            })
        );
        assert_eq!(
            hit(3., 0.),
            Some(CellHit {
                col: 0,
                row: 0,
                vertical_outside: -1
            })
        );
        assert_eq!(
            hit(200., 60.),
            Some(CellHit {
                col: 19,
                row: 3,
                vertical_outside: 1
            })
        );
        assert_eq!(hit(f32::INFINITY, 30.), None);
    }

    #[test]
    fn cropped_viewport_scrolls_locally_then_crosses_into_history_and_back() {
        let mut vt = Vt::new(20, 40).unwrap();
        vt.write("line\r\n".repeat(60).as_bytes());
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(160.), px(244.)));
        let viewport = |vt: &Vt, local| Viewport::new(40, vt.scrollbar(), Some(bounds), 10., local);
        let start = vt.scrollbar();
        let mut local = 0;
        let live = viewport(&vt, local);
        assert_eq!((live.first_visible_row, live.visible_rows), (16, 24));
        assert_eq!(live.scrollbar.offset, start.offset + 16);
        assert_eq!(live.scrollbar.len, 24);
        assert_eq!(live.scrollbar.total, start.total);
        let hit = live.hit(bounds, point(px(1.), px(243.)), (8., 10.), 20).unwrap();
        assert_eq!((hit.row, hit.vertical_outside), (39, 1));
        assert_eq!(Viewport::new(40, start, Some(bounds), f32::NAN, 0).visible_rows, 40);

        assert!(live.scroll(&mut vt, &mut local, -17));
        let scrolled = viewport(&vt, local);
        assert_eq!((local, scrolled.vt_history, scrolled.history()), (16, 1, 17));
        assert_eq!(scrolled.first_visible_row, 0);
        assert!(scrolled.scroll(&mut vt, &mut local, 2));
        assert_eq!(vt.scrollbar().offset, start.offset);
        assert_eq!((local, viewport(&vt, local).first_visible_row), (15, 1));
        assert!(viewport(&vt, local).scroll(&mut vt, &mut local, 16));
        assert_eq!(viewport(&vt, local).history(), 0);
    }

    #[test]
    fn routing_does_not_send_on_readonly_shift_or_disabled_alternate_scroll() {
        let mut vt = Vt::new(20, 4).unwrap();
        let position = point(px(29.), px(31.));
        let mods = Modifiers::default();
        let grid = (8.5, 10.);
        assert_eq!(wheel_route(true, &vt, false, false), WheelRoute::Local);
        vt.write(b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(wheel_route(false, &vt, false, false), WheelRoute::Local);
        assert_eq!(wheel_route(true, &vt, true, false), WheelRoute::Local);
        assert!(matches!(
            pointer_route(false, true, false),
            PointerRoute::Local
        ));
        assert!(matches!(
            pointer_route(true, true, true),
            PointerRoute::Local
        ));
        assert_eq!(wheel_route(true, &vt, false, false), WheelRoute::App);
        assert_eq!(
            encode_mouse(
                &mut vt,
                body(),
                position,
                grid,
                mods,
                MouseAction::Press,
                Some(MouseButton::Left)
            )
            .as_deref(),
            Some(&b"\x1b[<0;3;2M"[..])
        );
        assert_eq!(
            encode_mouse(
                &mut vt,
                body(),
                point(px(500.), px(-20.)),
                grid,
                mods,
                MouseAction::Release,
                Some(MouseButton::Left)
            )
            .as_deref(),
            Some(&b"\x1b[<0;20;1m"[..])
        );
        assert_eq!(
            encode_wheel(&mut vt, WheelRoute::App, -2, body(), position, grid, mods),
            b"\x1b[<64;3;2M\x1b[<64;3;2M"
        );
        vt.write(b"\x1b[?1002l\x1b[?1049h\x1b[?1007l");
        assert_eq!(wheel_route(true, &vt, false, false), WheelRoute::Ignore);
        assert_eq!(wheel_route(false, &vt, false, true), WheelRoute::Local);
        vt.write(b"\x1b[?1007h\x1b[?1h");
        assert_eq!(wheel_route(false, &vt, false, false), WheelRoute::Ignore);
        assert_eq!(wheel_route(true, &vt, true, false), WheelRoute::Ignore);
        assert_eq!(wheel_route(true, &vt, false, false), WheelRoute::Alternate);
        assert_eq!(
            encode_wheel(
                &mut vt,
                WheelRoute::Alternate,
                2,
                body(),
                position,
                grid,
                mods
            ),
            b"\x1bOB\x1bOB"
        );
    }

    #[test]
    fn gestures_cannot_continue_across_target_permission_or_mode_changes() {
        let mut vt = Vt::new(20, 4).unwrap();
        let target = mouse_target();
        vt.write(b"\x1b[?1002h\x1b[?1006h");
        let gesture = TerminalMouseState::AppMouse {
            target: target.clone(),
            modes: GestureModes::read(&vt),
            button: MouseButton::Left,
        };
        assert!(gesture.matches(&target, &vt));
        assert!(!gesture.matches(
            &MouseTarget {
                run_generation: 2,
                ..target.clone()
            },
            &vt
        ));
        assert!(!gesture.matches(
            &MouseTarget {
                channel: Some(9),
                ..target.clone()
            },
            &vt
        ));
        assert!(!gesture.matches(
            &MouseTarget {
                can_report: false,
                mode: ControlMode::Readonly,
                ..target.clone()
            },
            &vt
        ));
        vt.write(b"\x1b[?1002l\x1b[?1003h");
        assert!(!gesture.matches(&target, &vt));
        vt.write(b"\x1b[?1003l\x1b[?1002h\x1b[?1049h");
        assert!(!gesture.matches(&target, &vt));
    }

    #[test]
    fn local_selection_copies_on_request_and_extends_into_history() {
        let mut vt = Vt::new(20, 2).unwrap();
        vt.write("history\r\n한글 word\r\nlast".as_bytes());
        let target = MouseTarget {
            mode: ControlMode::Readonly,
            can_report: false,
            ..mouse_target()
        };
        let mut copied = None;
        assert!(!copy_selection(&vt, |_| panic!(
            "empty selection must not touch clipboard"
        )));
        let hit = CellHit {
            col: 5,
            row: 0,
            vertical_outside: 0,
        };
        let mut gesture =
            TerminalMouseState::start_selection(target.clone(), &mut vt, body().origin, hit, 2);
        assert!(gesture.matches(&target, &vt));
        assert!(!gesture.matches(
            &MouseTarget {
                running: false,
                ..target.clone()
            },
            &vt
        ));
        assert!(!gesture.matches(
            &MouseTarget {
                connected: false,
                ..target.clone()
            },
            &vt
        ));
        assert!(copy_selection(&vt, |text| copied = Some(text)));
        assert_eq!(copied.as_deref(), Some("word"));
        assert!(!gesture.update_selection(&mut vt, body().origin, hit));
        let mut local = 0;
        let viewport = Viewport::new(vt.size().1, vt.scrollbar(), None, 10., local);
        assert!(gesture.autoscroll(
            &mut vt,
            CellHit {
                col: 0,
                vertical_outside: -1,
                ..hit
            },
            viewport,
            &mut local,
        ));
        assert_eq!(vt.scrollbar().offset, 0);
        assert!(vt.selected_text().unwrap().starts_with("history\n"));
        let viewport = Viewport::new(vt.size().1, vt.scrollbar(), None, 10., local);
        assert!(!gesture.autoscroll(
            &mut vt,
            CellHit {
                vertical_outside: -1,
                ..hit
            },
            viewport,
            &mut local,
        ));
        assert!(return_to_bottom(&mut vt, &mut local));
        assert!(!return_to_bottom(&mut vt, &mut local));
        let mut gesture =
            TerminalMouseState::start_selection(target, &mut vt, body().origin, hit, 1);
        assert!(!vt.has_selection());
        let moved = CellHit { col: 8, ..hit };
        assert!(!gesture.update_selection(&mut vt, body().origin, moved));
        assert!(gesture.update_selection(&mut vt, point(px(80.), px(21.)), moved));
        assert!(vt.has_selection());
    }

    #[test]
    fn find_shortcuts_are_exact_and_ctrl_f_is_never_captured() {
        for (mac, valid) in [(true, "cmd-f"), (false, "ctrl-shift-f")] {
            assert!(is_find_shortcut(&Keystroke::parse(valid).unwrap(), mac));
            for invalid in ["ctrl-f", "cmd-shift-f", "alt-f", "ctrl-alt-shift-f", "cmd-ctrl-f", "f"] {
                assert!(!is_find_shortcut(&Keystroke::parse(invalid).unwrap(), mac), "{mac}: {invalid}");
            }
            let mut fn_key = Keystroke::parse(valid).unwrap();
            fn_key.modifiers.function = true;
            assert!(!is_find_shortcut(&fn_key, mac));
            assert!(!is_find_shortcut(&Keystroke::parse(valid).unwrap(), !mac));
        }
    }

    #[test]
    fn find_adjusts_readonly_crop_for_hit_and_top_overlay() {
        let bar = Scrollbar { total: 24, offset: 0, len: 24 };
        let mut local = 0;
        let viewport = |local| Viewport::new(24, bar, Some(body()), 10., local);
        assert!(viewport(local).ensure_vt_row_visible(&mut local, 8, 2));
        assert_eq!(viewport(local).first_visible_row, 6);
        assert!(viewport(local).ensure_vt_row_visible(&mut local, 14, 2));
        assert_eq!(viewport(local).first_visible_row, 11);
        assert!(!viewport(local).ensure_vt_row_visible(&mut local, 13, 2));
        assert!(viewport(local).ensure_vt_row_visible(&mut local, 0, 2));
        assert_eq!(viewport(local).first_visible_row, 0, "no earlier rows to scroll into");
    }

    #[test]
    fn only_explicit_platform_shortcuts_are_intercepted() {
        let shortcut =
            |key: &str, mac| TerminalShortcut::from_keystroke(&Keystroke::parse(key).unwrap(), mac);
        assert_eq!(shortcut("cmd-c", true), Some(TerminalShortcut::Copy));
        assert_eq!(shortcut("cmd-v", true), Some(TerminalShortcut::Paste));
        assert_eq!(
            shortcut("ctrl-shift-c", false),
            Some(TerminalShortcut::Copy)
        );
        assert_eq!(
            shortcut("ctrl-shift-v", false),
            Some(TerminalShortcut::Paste)
        );
        for mac in [false, true] {
            assert_eq!(shortcut("ctrl-c", mac), None);
            assert_eq!(shortcut("ctrl-v", mac), None);
            assert_eq!(
                shortcut("shift-pageup", mac),
                Some(TerminalShortcut::ScrollPageUp)
            );
        }
    }

    #[test]
    fn denied_paste_never_evaluates_clipboard_reader() {
        let vt = Vt::new(20, 4).unwrap();
        // The caller passes no InputTarget for both permission denial and Peek.
        assert!(
            prepare_paste(None, &vt, || panic!("unauthorized clipboard read"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn multiline_paste_requires_same_target_and_mode_at_confirmation() {
        let mut vt = Vt::new(20, 4).unwrap();
        let target = (String::from("host"), TabId::from("tab"), 1, 2);
        assert!(
            matches!(prepare_paste(Some(target.clone()), &vt, || Some("safe".into())), Ok(Some(Paste::Ready(bytes))) if bytes == b"safe")
        );
        let pending = |vt: &Vt| {
            let Some(Paste::Confirm(pending)) =
                prepare_paste(Some(target.clone()), vt, || Some("한\r\nb\rc\n".into())).unwrap()
            else {
                panic!("unbracketed multiline paste must be pending");
            };
            pending
        };
        let paste = pending(&vt);
        assert_eq!((paste.line_count, paste.byte_len), (4, 9));
        assert!(paste.matches(Some(&target), false));
        assert!(
            paste
                .into_bytes(Some(&target), false)
                .is_some_and(|bytes| bytes == "한\rb\rc\r".as_bytes())
        );
        assert!(pending(&vt).into_bytes(None, false).is_none());
        let changed = (target.0.clone(), target.1.clone(), target.2 + 1, target.3);
        assert!(pending(&vt).into_bytes(Some(&changed), false).is_none());
        let paste = pending(&vt);
        vt.write(b"\x1b[?2004h");
        assert!(
            paste
                .into_bytes(Some(&target), vt.bracketed_paste())
                .is_none()
        );
        assert!(
            matches!(prepare_paste(Some(target.clone()), &vt, || Some("a\nb".into())), Ok(Some(Paste::Ready(bytes))) if bytes == b"\x1b[200~a\nb\x1b[201~")
        );
        assert!(matches!(
            prepare_paste(Some(target.clone()), &vt, || Some("\x1b[201~".into())),
            Err(PasteError::Unsafe)
        ));
        assert!(matches!(
            prepare_paste(Some(target), &vt, || Some("a".repeat(64 * 1024 + 1))),
            Err(PasteError::TooLarge)
        ));
    }
}
