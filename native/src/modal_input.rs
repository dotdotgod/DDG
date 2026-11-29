use super::*;
use std::ops::Range;

pub(super) struct ModalTextInput {
    desktop: WeakEntity<Desktop>,
    text: String,
    worktree: bool,
    pub(super) marked: String,
}

impl ModalTextInput {
    pub(super) fn new(desktop: WeakEntity<Desktop>, draft: &str) -> Self {
        Self {
            desktop,
            text: sanitize_display_text(draft, 80),
            worktree: false,
            marked: String::new(),
        }
    }

    pub(super) fn worktree_field(desktop: WeakEntity<Desktop>) -> Self {
        Self { desktop, text: String::new(), worktree: true, marked: String::new() }
    }

    pub(super) fn set_worktree_value(&mut self, value: &str) {
        self.text = value.into();
        self.marked.clear();
    }

    pub(super) fn value(&self) -> &str {
        &self.text
    }

    pub(super) fn has_marked(&self) -> bool {
        !self.marked.is_empty()
    }

    pub(super) fn pop_char(&mut self) {
        self.text.pop();
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.text.push_str(&self.filtered(text));
    }

    fn filtered(&self, text: &str) -> String {
        if self.worktree {
            text.to_owned()
        } else {
            sanitize_display_text(text, 80usize.saturating_sub(self.text.chars().count()))
        }
    }

    fn update_draft(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Self)) {
        let id = cx.entity_id();
        let desktop = self.desktop.clone();
        let _ = desktop.update(cx, |desktop, cx| {
            if desktop.worktree_input_is_current(id)
                || (desktop.rename_input.as_ref().is_some_and(|input| input.entity_id() == id)
                    && matches!(&desktop.active_overlay, Some(ActiveOverlay::RenameModal(state)) if !state.saving))
            {
                edit(self);
                cx.notify();
            }
        });
    }
}

impl EntityInputHandler for ModalTextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text: Vec<_> = self
            .text
            .encode_utf16()
            .chain(self.marked.encode_utf16())
            .collect();
        String::from_utf16(text.get(range)?).ok()
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.text.encode_utf16().count() + self.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let start = self.text.encode_utf16().count();
        self.has_marked()
            .then(|| start..start + self.marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.marked.is_empty() {
            self.update_draft(cx, |input| {
                let marked = std::mem::take(&mut input.marked);
                input.paste(&marked);
            });
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_draft(cx, |input| {
            input.marked.clear();
            input.paste(text);
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_draft(cx, |input| input.marked = input.filtered(text));
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.text.encode_utf16().count() + self.marked.encode_utf16().count())
    }
}
