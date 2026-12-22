use gpui::{prelude::*, *};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

pub(crate) struct NameInput {
    id: &'static str,
    placeholder: &'static str,
    text: String,
    marked: Option<Range<usize>>,
    anchor: usize,
    caret: usize,
    focus: FocusHandle,
    geometry: Option<(Bounds<Pixels>, Point<Pixels>, ShapedLine)>,
}

// IME offsets count UTF-16 units; editor offsets are UTF-8 scalar boundaries.
fn byte_offset(text: &str, offset: usize, round_up: bool) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if offset == units {
            return index;
        }
        units += ch.len_utf16();
        if offset < units {
            return index + if round_up { ch.len_utf8() } else { 0 };
        }
    }
    text.len()
}

fn byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = byte_offset(text, range.start, false);
    let end = if range.start >= range.end {
        start
    } else {
        byte_offset(text, range.end, true)
    };
    start..end
}

fn utf16_range(text: &str, bytes: Range<usize>) -> Range<usize> {
    let start = text[..bytes.start].encode_utf16().count();
    start..start + text[bytes].encode_utf16().count()
}

impl NameInput {
    pub fn new(text: String, focus: FocusHandle) -> Self {
        Self::with_label(text, focus, "browser-name-input", "Profile name")
    }

    pub(crate) fn with_label(
        text: String,
        focus: FocusHandle,
        id: &'static str,
        placeholder: &'static str,
    ) -> Self {
        Self {
            id,
            placeholder,
            caret: text.len(),
            text,
            marked: None,
            anchor: 0,
            focus,
            geometry: None,
        }
    }

    pub fn value(&self) -> &str {
        &self.text
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    pub(crate) fn focus(&self, window: &mut Window) {
        self.focus.focus(window);
    }

    pub(crate) fn is_composing(&self) -> bool {
        self.marked.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.replace(Some(0..self.text.encode_utf16().count()), "");
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    fn replace(&mut self, range: Option<Range<usize>>, value: &str) -> Range<usize> {
        let range = range
            .map(|r| byte_range(&self.text, r))
            .or_else(|| self.marked.take())
            .unwrap_or_else(|| self.selection());
        let kept =
            self.text[..range.start].chars().count() + self.text[range.end..].chars().count();
        let insert = crate::sanitize_display_text(value, 80usize.saturating_sub(kept));
        self.text.replace_range(range.clone(), &insert);
        self.marked = None;
        self.caret = range.start + insert.len();
        self.anchor = self.caret;
        range.start..self.caret
    }

    fn key(&mut self, key: &Keystroke, cx: &mut Context<Self>) -> bool {
        if self.marked.is_some() {
            return false;
        }
        let m = key.modifiers;
        let command = m.platform == cfg!(target_os = "macos")
            && m.platform != m.control
            && !m.alt
            && !m.shift;
        let selection = self.selection();
        if command {
            match key.key.as_str() {
                "a" => {
                    self.anchor = 0;
                    self.caret = self.text.len();
                }
                "c" | "x" => {
                    if !selection.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            self.text[selection].to_owned(),
                        ));
                        if key.key == "x" {
                            self.replace(None, "");
                        }
                    }
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.replace(None, &text);
                    }
                }
                _ => return false,
            }
        } else if !(m.alt || m.platform || m.control) {
            let prev = || {
                self.text
                    .grapheme_indices(true)
                    .map(|(i, _)| i)
                    .take_while(|&i| i < self.caret)
                    .last()
                    .unwrap_or(0)
            };
            let next = || {
                self.text
                    .grapheme_indices(true)
                    .map(|(i, _)| i)
                    .find(|&i| i > self.caret)
                    .unwrap_or(self.text.len())
            };
            let at = match key.key.as_str() {
                "left" if m.shift || selection.is_empty() => prev(),
                "right" if m.shift || selection.is_empty() => next(),
                "left" => selection.start,
                "right" => selection.end,
                "home" => 0,
                "end" => self.text.len(),
                "backspace" | "delete" => {
                    if selection.is_empty() {
                        self.anchor = if key.key == "backspace" {
                            prev()
                        } else {
                            next()
                        };
                    }
                    self.replace(None, "");
                    return true;
                }
                _ => return false,
            };
            self.caret = at;
            if !m.shift {
                self.anchor = at;
            }
        } else {
            return false;
        }
        true
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let empty = self.text.is_empty();
        let label: SharedString = if empty {
            self.placeholder.into()
        } else {
            self.text.clone().into()
        };
        let style = window.text_style();
        let line = window.text_system().shape_line(
            label.clone(),
            style.font_size.to_pixels(window.rem_size()),
            &[TextRun {
                len: label.len(),
                font: style.font(),
                color: rgb(if empty { 0xb6bbc1 } else { 0xf2f2f2 }).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        );
        let x = line.x_for_index(self.caret);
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
            let focused = self.focus.is_focused(window);
            let selection = self.selection();
            if focused && !selection.is_empty() {
                window.paint_quad(fill(
                    rect(selection, bounds.top(), bounds.size.height),
                    rgb(0x30456b),
                ));
            }
            let _ = line.paint(origin, bounds.size.height, window, cx);
            if focused {
                if let Some(marked) = &self.marked {
                    window.paint_quad(fill(
                        rect(marked.clone(), bounds.bottom() - px(2.), px(1.)),
                        rgb(0x8db7ff),
                    ));
                }
                if self.caret == self.anchor {
                    window.paint_quad(fill(
                        rect(
                            self.caret..self.caret,
                            bounds.top() + px(3.),
                            (bounds.size.height - px(6.)).max(px(0.)),
                        ),
                        rgb(0xf2f2f2),
                    ));
                }
            }
        });
        self.geometry = Some((bounds, origin, line));
    }

    fn index_at(&self, position: Point<Pixels>) -> Option<usize> {
        let (bounds, origin, line) = self.geometry.as_ref()?;
        if !bounds.contains(&position) {
            return None;
        }
        let index = line.closest_index_for_x(position.x - origin.x);
        Some(if self.text.is_char_boundary(index) {
            index
        } else {
            self.text.len()
        })
    }
}

impl Render for NameInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus.clone();
        let entity = cx.entity();
        let id = self.id;
        div()
            .id(id)
            .debug_selector(move || id.into())
            .track_focus(&self.focus)
            .rounded_sm()
            .bg(rgb(0x16191d))
            .border_1()
            .p_1()
            .border_color(rgb(if focus.is_focused(window) {
                0x8db7ff
            } else {
                0x424851
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus.focus(window);
                    if this.marked.is_none()
                        && let Some(index) = this.index_at(event.position)
                    {
                        this.caret = index;
                        if !event.modifiers.shift {
                            this.anchor = index;
                        }
                    }
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.key(&event.keystroke, cx) {
                    window.prevent_default();
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        entity.update(cx, |this, cx| this.paint(bounds, window, cx));
                        if focus.is_focused(window) {
                            window.handle_input(
                                &focus,
                                ElementInputHandler::new(bounds, entity),
                                cx,
                            );
                        }
                    },
                )
                .w_full()
                .h_5(),
            )
    }
}

impl EntityInputHandler for NameInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let bytes = byte_range(&self.text, range);
        *actual = Some(utf16_range(&self.text, bytes.clone()));
        Some(self.text[bytes].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: utf16_range(&self.text, self.selection()),
            reversed: self.caret < self.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone().map(|r| utf16_range(&self.text, r))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, text);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let marked = self.replace(range, text);
        if let Some(selection) = selection {
            let bytes = byte_range(&self.text[marked.clone()], selection);
            self.anchor = marked.start + bytes.start;
            self.caret = marked.start + bytes.end;
        }
        self.marked = (!marked.is_empty()).then_some(marked);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (_, origin, line) = self.geometry.as_ref()?;
        let bytes = byte_range(&self.text, range);
        let start = line.x_for_index(bytes.start);
        let end = line.x_for_index(bytes.end);
        Some(Bounds::new(
            point((origin.x + start.min(end)).max(bounds.left()), bounds.top()),
            size((end - start).abs().max(px(1.)), bounds.size.height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.text[..self.index_at(point)?].encode_utf16().count())
    }
}

#[cfg(test)]
mod tests {
    use super::{NameInput, byte_range, utf16_range};
    use gpui::{EntityInputHandler, TestAppContext};

    #[test]
    fn browser_settings_ime_offsets_map_surrogate_pairs() {
        assert_eq!(byte_range("A🌱B", 1..3), 1..5);
        assert_eq!(byte_range("A🌱B", 2..3), 1..5);
        assert_eq!(byte_range("A🌱B", 2..2), 1..1);
        assert_eq!(utf16_range("A🌱B", 5..6), 3..4);
    }

    #[gpui::test]
    fn browser_settings_ime_replaces_only_the_requested_range(cx: &mut TestAppContext) {
        let (input, visual) =
            cx.add_window_view(|_, cx| NameInput::new("A🌱B".into(), cx.focus_handle()));
        visual.update(|window, app| {
            input.update(app, |input, cx| {
                input.replace_and_mark_text_in_range(Some(1..3), "ㅎ", Some(0..1), window, cx);
                assert_eq!(input.value(), "AㅎB");
                assert_eq!(input.marked_text_range(window, cx), Some(1..2));
                assert_eq!(
                    input.selected_text_range(false, window, cx).unwrap().range,
                    1..2
                );
                input.replace_and_mark_text_in_range(None, "한", Some(1..1), window, cx);
                input.unmark_text(window, cx);
                assert_eq!(input.value(), "A한B");
                assert_eq!(input.marked_text_range(window, cx), None);
                input.replace_text_in_range(Some(2..3), "글", window, cx);
                assert_eq!(input.value(), "A한글");
            })
        });
    }
}
