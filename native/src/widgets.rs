use gpui::{prelude::*, *};

pub(crate) fn action_button<H: 'static>(
    cx: &mut Context<H>,
    id: impl Into<ElementId>,
    label: impl IntoElement,
    action: impl Fn(&mut H, &mut Window, &mut Context<H>) + 'static,
) -> Stateful<Div> {
    action_button_with_style(
        cx,
        id,
        label,
        true,
        |button| button.hover(|s| s.bg(rgb(0x394354))),
        action,
    )
}

pub(crate) fn action_button_with_style<H: 'static>(
    cx: &mut Context<H>,
    id: impl Into<ElementId>,
    label: impl IntoElement,
    enabled: bool,
    style: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    action: impl Fn(&mut H, &mut Window, &mut Context<H>) + 'static,
) -> Stateful<Div> {
    style(div().id(id).px_1().py_0p5().rounded_sm().text_xs())
        .child(label)
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    action(this, window, cx);
                    cx.notify();
                }))
        })
}

pub(crate) fn segmented_choice(
    button: Stateful<Div>,
    selected: bool,
    enabled: bool,
    hover_bg: u32,
) -> Stateful<Div> {
    let selected = enabled && selected;
    let color = if selected {
        0x8db7ff
    } else if enabled {
        0x9a9a9a
    } else {
        0x858a92
    };
    button
        .text_color(rgb(color))
        .border_b_1()
        .border_color(rgba(if selected { 0x8db7ffff } else { 0x00000000 }))
        .when(selected, |button| button.font_weight(FontWeight::SEMIBOLD))
        .when(enabled, |button| {
            button.hover(|s| s.bg(rgb(hover_bg)).text_color(rgb(0xffffff)))
        })
}

pub(crate) fn primary_action(button: Stateful<Div>, enabled: bool) -> Stateful<Div> {
    button
        .text_color(rgb(if enabled { 0x8db7ff } else { 0x9a9a9a }))
        .when(enabled, |button| {
            button
                .font_weight(FontWeight::SEMIBOLD)
                .hover(|s| s.bg(rgb(0x30456b)).text_color(rgb(0xffffff)))
        })
}

pub(crate) fn terminal_action_label(label: &'static str) -> Div {
    div()
        .debug_selector(|| format!("terminal-action-text:{label}"))
        .child(label)
}

#[cfg(test)]
pub(crate) fn track_terminal_children(container: Div, surface: &'static str) -> Div {
    container.on_children_prepainted(move |children, _, _| {
        crate::TERMINAL_CHILD_COUNTS
            .with_borrow_mut(|counts| counts.insert(surface, children.len()));
    })
}
