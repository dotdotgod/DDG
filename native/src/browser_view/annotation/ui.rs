use super::*;

const BLUE: u32 = 0x428bff;
const WHITE: u32 = 0xffffff;

pub(in crate::browser_view) fn annotation_overlays(
    view: &BrowserView,
    comment_editor: Option<AnyElement>,
    cx: &mut Context<BrowserView>,
) -> (Vec<AnyElement>, Option<AnyElement>) {
    if !view.annotation.active() {
        return (Vec::new(), None);
    }
    let docked = view.uses_cef();
    let mut overlay = Vec::new();
    let mut anchor = None;
    if !docked
        && view.annotation.reflow.is_none()
        && let Some(frame) = view.annotation_context_frame()
    {
        let viewport = view.viewport.get();
        let image = viewport;
        let sx = f32::from(image.size.width) / frame.width as f32;
        let sy = f32::from(image.size.height) / frame.height as f32;
        let positioned = |bounds| {
            let (x, y, w, h) = clip(bounds, frame.width, frame.height)?;
            Some(
                div()
                    .absolute()
                    .left(image.origin.x - viewport.origin.x + px(x as f32 * sx))
                    .top(image.origin.y - viewport.origin.y + px(y as f32 * sy))
                    .w(px(w as f32 * sx))
                    .h(px(h as f32 * sy)),
            )
        };
        if let Some(hover) = view.annotation.hover.and_then(positioned) {
            overlay.push(hover.border_2().border_color(rgb(BLUE)).into_any_element());
        }
        for (&pin, mark) in view.annotation.session.marks() {
            let Some(bounds) = mark.bounds else { continue };
            if view.annotation.editing() == Some(pin)
                && let Some((x, y, w, _)) = clip(bounds, frame.width, frame.height)
            {
                let left = image.origin.x - viewport.origin.x + px(x as f32 * sx);
                let right = left + px(w as f32 * sx);
                anchor = Some((
                    left,
                    right,
                    image.origin.y - viewport.origin.y + px(y as f32 * sy),
                ));
            }
            if let Some(marker) = positioned(bounds) {
                overlay.push(
                    marker
                        .child(
                            widgets::action_button::<BrowserView>(
                                cx,
                                ("annotation-marker", pin as usize),
                                pin.to_string(),
                                move |this, window, cx| {
                                    this.start_annotation_comment(pin, window, cx)
                                },
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .bg(rgb(BLUE))
                            .text_color(rgb(WHITE)),
                        )
                        .into_any_element(),
                );
            }
        }
    }
    let mut bar = div()
        .id("annotation-actions")
        .when(!docked, |bar| bar.absolute().bottom_2().left_2().right_2())
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .p_2()
        .rounded_sm()
        .bg(rgb(0x242a33))
        .border_1()
        .border_color(rgb(0x425067))
        .text_xs()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    let error = || {
        view.error.as_ref().map(|error| {
            div()
                .w_full()
                .text_color(rgb(0xe5c07b))
                .child(error.clone())
        })
    };
    let reflow_status = view.annotation.reflow.map(|phase| {
        #[cfg(all(target_os = "macos", debug_assertions))]
        let retry_cef = phase == Reflow::AwaitingFrame && view.can_retry_cef_capture();
        #[cfg(not(all(target_os = "macos", debug_assertions)))]
        let retry_cef = false;
        let retry_stream = phase == Reflow::AwaitingFrame && view.can_retry_annotation_stream();
        let retry_reflow = phase == Reflow::Ready
            && view.annotation.pending.is_none()
            && view.annotation_context_frame().is_some();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child("Refreshing live annotation…")
            .when(retry_cef || retry_stream || retry_reflow, |row| {
                row.child(widgets::action_button::<BrowserView>(
                    cx,
                    "annotation-retry-reflow",
                    "Retry",
                    move |this, _, cx| {
                        #[cfg(all(target_os = "macos", debug_assertions))]
                        if retry_cef && this.annotation.reflow == Some(Reflow::AwaitingFrame) {
                            this.retry_cef_capture(cx);
                            return;
                        }
                        if retry_stream && this.annotation.reflow == Some(Reflow::AwaitingFrame) {
                            this.retry_annotation_stream(cx);
                            return;
                        }
                        if this.annotation.reflow == Some(Reflow::Ready)
                            && this.annotation.pending.is_none()
                        {
                            this.error = None;
                            this.reflow_annotations(cx);
                            cx.notify();
                        }
                    },
                ))
            })
    });
    let preparing = view.annotation_send_pending();
    let can_prepare = !preparing
        && !view.annotation.recipient_changed
        && view.annotation.reflow.is_none()
        && (view.annotation.pending.is_none() || view.annotation.hover_only());
    let send = |cx: &mut Context<BrowserView>| {
        widgets::action_button_with_style::<BrowserView>(
            cx,
            "annotation-send",
            if preparing { "Sending…" } else { "Send" },
            can_prepare,
            |button| button.bg(rgb(if can_prepare { 0x234c87 } else { 0x303947 })),
            sender::send_annotations,
        )
    };
    if view.annotation.editing().is_none() {
        bar = bar.children(error());
    }
    if let Some(pin) = view.annotation.editing() {
        let viewport = view.viewport.get().size;
        let panel = div()
            .id("annotation-comment")
            .when(!docked, |panel| panel.absolute())
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded_sm()
            .bg(rgb(0x242a33))
            .border_1()
            .border_color(rgb(0x425067))
            .text_xs()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let panel = if docked {
            panel
        } else if let Some((left, right, y)) =
            anchor.filter(|_| viewport.width >= px(340.) && viewport.height >= px(200.))
        {
            let x = if right + px(328.) <= viewport.width {
                right + px(8.)
            } else {
                left - px(328.)
            };
            panel
                .left(x.max(px(4.)))
                .top(y.min(viewport.height - px(148.)).max(px(4.)))
                .w(px(320.))
        } else {
            panel.bottom_2().left_2().right_2()
        };
        let panel = panel
            .child(format!("Comment #{pin}"))
            .children(comment_editor)
            .children(error())
            .children(reflow_status)
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(send(cx))
                    .child(widgets::action_button_with_style::<BrowserView>(
                        cx,
                        "annotation-add-another",
                        if view.annotation.session.marks().len() < usize::from(session::MAX_MARKS) {
                            "Add another"
                        } else {
                            "Done"
                        },
                        !preparing,
                        |button| button,
                        |this, w, cx| this.finish_annotation_comment(true, w, cx),
                    ))
                    .child(widgets::action_button_with_style::<BrowserView>(
                        cx,
                        "annotation-cancel-edit",
                        "Cancel",
                        !preparing,
                        |button| button,
                        |this, w, cx| this.finish_annotation_comment(false, w, cx),
                    )),
            );
        if docked {
            return (overlay, Some(panel.into_any_element()));
        }
        overlay.push(panel.into_any_element());
        return (overlay, None);
    } else if let Some(status) = reflow_status {
        bar = bar.child(status);
    } else {
        bar = bar.child(if let Some(pin) = view.annotation.session.reselecting() {
            format!("Click the replacement element for marker #{pin}.")
        } else {
            "Click an element to add a comment. Scroll to explore the page.".into()
        });
        for (&pin, mark) in view.annotation.session.marks() {
            if mark.bounds.is_none() {
                bar = bar.child(widgets::action_button::<BrowserView>(
                    cx,
                    ("annotation-reselect", pin as usize),
                    format!("Reselect #{pin}"),
                    move |this, window, cx| {
                        if this.annotation.pending.is_none()
                            && this.annotation.session.reselect(pin)
                        {
                            this.focus_page(window);
                            cx.notify();
                        }
                    },
                ));
            }
            let label = if let Some(comment) = mark.comment.as_deref().filter(|comment| !comment.is_empty()) {
                format!("#{pin} {}", sanitize_display_text(comment, 32))
            } else {
                format!("#{pin} Comment")
            };
            bar = bar
                .child(widgets::action_button::<BrowserView>(
                    cx,
                    ("annotation-edit", pin as usize),
                    label,
                    move |this, w, cx| this.start_annotation_comment(pin, w, cx),
                ))
                .child(widgets::action_button::<BrowserView>(
                    cx,
                    ("annotation-remove", pin as usize),
                    format!("Remove #{pin}"),
                    move |this, _, cx| {
                        if this.annotation.remove_mark(pin) {
                            bridge::sync_annotation_overlay(this);
                            cx.notify();
                        }
                    },
                ));
        }
        if !view.annotation.session.marks().is_empty()
            && view
                .annotation
                .session
                .marks()
                .values()
                .all(|mark| mark.bounds.is_some())
        {
            bar = bar.child(send(cx));
        }
    }
    if docked {
        return (overlay, Some(bar.into_any_element()));
    }
    overlay.push(bar.into_any_element());
    (overlay, None)
}
