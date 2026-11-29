use super::*;
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FindTarget {
    pub host: String,
    pub tab: String,
    pub run: u64,
    pub surface: u64,
    pub channel: Option<u32>,
}

#[derive(Default)]
struct Edit {
    text: String,
    selection: Range<usize>, // UTF-8, always on scalar boundaries
    marked: Option<Range<usize>>,
}

fn utf16_range(text: &str, range: Range<usize>) -> Range<usize> {
    let mut units = 0;
    let mut start = text.len();
    for (i, c) in text.char_indices() {
        let next = units + c.len_utf16();
        if range.start < next && start == text.len() {
            start = i;
        }
        if range.end.max(range.start) <= units {
            return start..i;
        }
        if range.start == range.end && start != text.len() {
            return start..start;
        }
        units = next;
    }
    start..text.len()
}

fn as_utf16(text: &str, bytes: Range<usize>) -> Range<usize> {
    let start = text[..bytes.start].encode_utf16().count();
    start..start + text[bytes].encode_utf16().count()
}

impl Edit {
    fn replace(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        mark: Option<Option<Range<usize>>>,
    ) {
        let bytes = range
            .map(|r| utf16_range(&self.text, r))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection.clone());
        let capacity = 1024
            - self.text[..bytes.start].chars().count()
            - self.text[bytes.end..].chars().count();
        let insert: String = text
            .chars()
            .take_while(|c| !matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'))
            .filter(|c| !c.is_control())
            .take(capacity)
            .collect();
        let start = bytes.start;
        let end = start + insert.len();
        self.text.replace_range(bytes, &insert);
        self.marked = mark
            .is_some()
            .then_some(start..end)
            .filter(|r| !r.is_empty());
        self.selection = mark.flatten().map_or(end..end, |range| {
            let bytes = utf16_range(&insert, range);
            start + bytes.start..start + bytes.end
        });
    }

    fn edit_key(&mut self, key: &str, extend: bool, anchor: &mut Option<usize>) {
        let start = self.selection.start;
        let end = self.selection.end;
        let caret = if *anchor == Some(end) { start } else { end };
        let prev = |at| {
            self.text[..at]
                .char_indices()
                .next_back()
                .map_or(0, |(i, _)| i)
        };
        let next = |at| at + self.text[at..].chars().next().map_or(0, char::len_utf8);
        let pos = match key {
            "left" if extend => prev(caret),
            "right" if extend => next(caret),
            "left" => {
                if start == end {
                    prev(start)
                } else {
                    start
                }
            }
            "right" => {
                if start == end {
                    next(end)
                } else {
                    end
                }
            }
            "home" => 0,
            "end" => self.text.len(),
            "backspace" | "delete" => {
                let range = if start != end {
                    start..end
                } else if key == "backspace" {
                    prev(start)..start
                } else {
                    end..next(end)
                };
                let pos = range.start;
                self.text.replace_range(range, "");
                pos
            }
            _ => return,
        };
        if extend && matches!(key, "left" | "right" | "home" | "end") {
            let fixed = *anchor.get_or_insert(start);
            self.selection = fixed.min(pos)..fixed.max(pos);
        } else {
            *anchor = None;
            self.selection = pos..pos;
        }
    }
}

struct InputGeometry {
    bounds: Bounds<Pixels>,
    origin: Point<Pixels>,
    line: ShapedLine,
}

pub(super) struct FindTextInput {
    desktop: WeakEntity<Desktop>,
    target: FindTarget,
    edit: Edit,
    committed: String,
    anchor: Option<usize>,
    preedit_selection: Option<Range<usize>>,
    geometry: Option<InputGeometry>,
}

impl FindTextInput {
    pub fn new(desktop: WeakEntity<Desktop>, target: FindTarget) -> Self {
        Self {
            desktop,
            target,
            edit: Edit::default(),
            committed: String::new(),
            anchor: None,
            preedit_selection: None,
            geometry: None,
        }
    }

    pub fn has_marked(&self) -> bool {
        self.edit.marked.is_some()
    }

    pub fn select_all(&mut self) {
        self.anchor = None;
        self.edit.selection = 0..self.edit.text.len();
    }

    pub fn edit_key(&mut self, key: &Keystroke, cx: &mut Context<Self>) -> bool {
        let m = key.modifiers;
        let command = m.platform == cfg!(target_os = "macos")
            && m.control != m.platform
            && !m.shift
            && !m.alt
            && !m.function;
        if command && matches!(key.key.as_str(), "a" | "c" | "v" | "x") {
            let input = self;
            match key.key.as_str() {
                "a" => input.select_all(),
                "c" | "x" if !input.edit.selection.is_empty() => {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        input.edit.text[input.edit.selection.clone()].to_owned(),
                    ));
                    if key.key == "x" {
                        input.anchor = None;
                        input.edit.replace(None, "", None);
                    }
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        input.anchor = None;
                        input.edit.replace(None, &text, None);
                    }
                }
                _ => {}
            }
            true
        } else if !m.control
            && !m.platform
            && !m.alt
            && !m.function
            && matches!(
                key.key.as_str(),
                "backspace" | "delete" | "left" | "right" | "home" | "end"
            )
        {
            self.edit.edit_key(&key.key, m.shift, &mut self.anchor);
            true
        } else {
            false
        }
    }

    pub fn take_query_change(&mut self) -> Option<String> {
        if !self.has_marked() && self.committed != self.edit.text {
            self.committed.clone_from(&self.edit.text);
            return Some(self.committed.clone());
        }
        None
    }

    fn active(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.desktop.upgrade().is_some_and(|desktop| {
            desktop
                .read(cx)
                .is_active_find_input(cx.entity_id(), &self.target, window)
        })
    }

    fn update(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Self, &mut Context<Desktop>),
    ) {
        let entity = cx.entity_id();
        let desktop = self.desktop.clone();
        let _ = desktop.update(cx, |desktop, cx| {
            if !desktop.is_active_find_input(entity, &self.target, window) {
                return;
            }
            edit(self, cx);
            if let Some(query) = self.take_query_change() {
                desktop.on_find_query_changed(&query, window, cx);
            }
            cx.notify();
        });
    }

    pub fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let placeholder = self.edit.text.is_empty();
        let label: SharedString = if placeholder {
            "Find in terminal".into()
        } else {
            self.edit.text.clone().into()
        };
        let style = window.text_style();
        let line = window.text_system().shape_line(
            label.clone(),
            style.font_size.to_pixels(window.rem_size()),
            &[TextRun {
                len: label.len(),
                font: style.font(),
                color: rgb(if placeholder { 0xabb0b7 } else { 0xffffff }).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        );
        let caret = if self.anchor == Some(self.edit.selection.end) {
            self.edit.selection.start
        } else {
            self.edit.selection.end
        };
        let x = line.x_for_index(caret);
        let origin = point(
            bounds.left() - (x + px(1.) - bounds.size.width).max(px(0.)),
            bounds.top(),
        );
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            let rect = |range: Range<usize>, top, height| {
                let start = line.x_for_index(range.start);
                let end = line.x_for_index(range.end);
                Bounds::new(
                    point(origin.x + start.min(end), top),
                    size((end - start).abs().max(px(1.)), height),
                )
            };
            if !self.edit.selection.is_empty() {
                window.paint_quad(fill(
                    rect(
                        self.edit.selection.clone(),
                        bounds.top(),
                        bounds.size.height,
                    ),
                    rgb(0x2f4f7a),
                ));
            }
            let _ = line.paint(origin, bounds.size.height, window, cx);
            if let Some(marked) = &self.edit.marked {
                window.paint_quad(fill(
                    rect(marked.clone(), bounds.bottom() - px(2.), px(1.)),
                    rgb(0xffc95c),
                ));
            }
            if self.edit.selection.is_empty() {
                window.paint_quad(fill(
                    rect(
                        caret..caret,
                        bounds.top() + px(3.),
                        (bounds.size.height - px(6.)).max(px(0.)),
                    ),
                    rgb(0xffffff),
                ));
            }
        });
        self.geometry = Some(InputGeometry {
            bounds,
            origin,
            line,
        });
    }

    fn byte_index_at(&self, position: Point<Pixels>) -> Option<usize> {
        let geometry = self.geometry.as_ref()?;
        if !geometry.bounds.contains(&position) {
            return None;
        }
        let index = geometry
            .line
            .closest_index_for_x(position.x - geometry.origin.x);
        Some(if self.edit.text.is_char_boundary(index) {
            index
        } else {
            self.edit.text.len()
        })
    }

    pub fn click(&mut self, position: Point<Pixels>) {
        if !self.has_marked()
            && let Some(i) = self.byte_index_at(position)
        {
            self.edit.selection = i..i;
            self.anchor = None;
        }
    }
}

impl EntityInputHandler for FindTextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if !self.active(window, cx) {
            return None;
        }
        let bytes = utf16_range(&self.edit.text, range);
        *actual = Some(as_utf16(&self.edit.text, bytes.clone()));
        Some(self.edit.text[bytes].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if !self.active(window, cx) {
            return None;
        }
        Some(UTF16Selection {
            range: as_utf16(&self.edit.text, self.edit.selection.clone()),
            reversed: self.anchor == Some(self.edit.selection.end),
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if !self.active(window, cx) {
            return None;
        }
        Some(as_utf16(&self.edit.text, self.edit.marked.clone()?))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update(window, cx, |input, _| {
            input.preedit_selection = None;
            input.edit.marked = None;
        });
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update(window, cx, |input, _| {
            input.anchor = None;
            input.preedit_selection = None;
            input.edit.replace(range, text, None);
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update(window, cx, |input, _| {
            input.anchor = None;
            input
                .preedit_selection
                .get_or_insert_with(|| input.edit.selection.clone());
            input.edit.replace(range, text, Some(selection));
            if !input.has_marked() {
                input.edit.text.clone_from(&input.committed);
                input.edit.selection = input.preedit_selection.take().unwrap_or_default();
            }
        });
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.active(window, cx).then_some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        if !self.active(window, cx) {
            return None;
        }
        Some(
            self.edit.text[..self.byte_index_at(point)?]
                .encode_utf16()
                .count(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Edit, utf16_range};

    #[test]
    fn utf16_replacements_marking_and_single_line_limits() {
        let mut edit = Edit::default();
        edit.replace(None, "한🙂글", None);
        assert_eq!(utf16_range(&edit.text, 1..3), 3..7);
        assert_eq!(utf16_range(&edit.text, 2..2), 3..3);
        edit.replace(Some(2..3), "😀", Some(Some(1..1)));
        assert_eq!(edit.text, "한😀글");
        assert_eq!(edit.marked, Some(3..7));
        assert_eq!(edit.selection, 3..3);
        edit.replace(None, "자\t료\r\nignored", None);
        assert_eq!(edit.text, "한자료글");
        assert!(edit.marked.is_none());
        edit.replace(None, &"🙂".repeat(2048), None);
        assert_eq!(edit.text.chars().count(), 1024);
        assert!(edit.text.ends_with('글'));
    }
}
