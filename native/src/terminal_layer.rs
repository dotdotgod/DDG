use super::*;

/// Terminal pixels sit behind Desktop's hit targets and overlays. Layout still comes
/// from the actual terminal body slot, including banners, clipping and split insets.
pub(super) struct TerminalLayer {
    pub desktop: WeakEntity<Desktop>,
    pub host: String,
    pub tab: TabId,
    pub bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub clip: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub show_cursor: bool,
    pub ime: Option<(FocusHandle, Entity<terminal_input::TerminalInput>)>,
}

impl TerminalLayer {
    pub fn slot(&self, capture_move: Option<terminal_canvas::CaptureMove>) -> impl IntoElement {
        let bounds_slot = self.bounds.clone();
        let clip = self.clip.clone();
        let tab = self.tab.clone();
        div()
            .size_full()
            .debug_selector(|| format!("terminal-body-{tab}"))
            .child(
                canvas(
                    move |bounds, window, _| {
                        bounds_slot.set(Some(bounds));
                        clip.set(Some(window.content_mask().bounds));
                    },
                    move |_, _, window, _| {
                        if let Some(capture_move) = capture_move {
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase, window, cx| {
                                    if phase == DispatchPhase::Capture {
                                        capture_move(event, window, cx);
                                    }
                                },
                            );
                        }
                    },
                )
                .size_full(),
            )
    }
}

impl Render for TerminalLayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = self
            .desktop
            .update(cx, |desktop, _| {
                let grid = desktop.terminal_font_grid();
                let connected = desktop
                    .machine(&self.host)
                    .is_some_and(MachineView::is_connected)
                    || desktop.peek.is_some();
                let tab = desktop.find_tab_mut(&self.host, &self.tab)?;
                let surface = &mut tab.surface;
                let frame = tab
                    .vt
                    .as_mut()
                    .filter(|_| connected)
                    .map(|vt| {
                        terminal_canvas::prepare(&mut surface.cache, vt, grid, window, surface.id)
                    })
                    .unwrap_or_default();
                Some(terminal_canvas::body(
                    frame,
                    BodyOptions {
                        pane_id: surface.id,
                        tab_id: self.tab.clone(),
                        show_cursor: self.show_cursor,
                        ime: self.ime.clone(),
                        bounds: self.bounds.clone(),
                        ime_bounds: surface.ime_bounds.clone(),
                        capture_move: None,
                        local_scroll_from_bottom: surface.local_scroll_from_bottom,
                        search: None,
                        scroll_badge_top_offset: px(0.),
                    },
                ))
            })
            .ok()
            .flatten();
        div().size_full().children(body)
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct PaintTrace(pub Vec<&'static str>);

#[cfg(test)]
impl gpui::Global for PaintTrace {}

pub(super) fn desktop_layers(desktop: Entity<Desktop>) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let mut chrome = AnyView::from(desktop.clone())
                .cached(StyleRefinement::default().size_full())
                .into_any_element();
            chrome.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
            let desktop = desktop.read(cx);
            let background = desktop.terminal_background.get();
            let backdrop = desktop.terminal_backdrop.get();
            let layers = desktop.terminal_layers.clone();
            let layers: Vec<_> = layers
                .into_iter()
                .filter_map(|layer| {
                    let slot = layer.read(cx);
                    let (bounds, clip) = (slot.bounds.get()?, slot.clip.get()?);
                    let mask = ContentMask { bounds: clip };
                    let mut element = AnyView::from(layer)
                        .cached(StyleRefinement::default().size_full())
                        .into_any_element();
                    window.with_content_mask(Some(mask.clone()), |window| {
                        element.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                    });
                    Some((element, mask))
                })
                .collect();
            (chrome, background, backdrop, layers)
        },
        |bounds, (mut chrome, background, backdrop, layers), window, cx| {
            #[cfg(test)]
            let trace = cx.has_global::<PaintTrace>();
            #[cfg(test)]
            if trace {
                cx.global_mut::<PaintTrace>().0.clear();
            }
            window.paint_quad(fill(bounds, rgb(0x191919)));
            if let Some(bounds) = background {
                window.paint_quad(fill(bounds, rgb(0x111513)));
            }
            if let Some(bounds) = backdrop {
                window.paint_quad(fill(bounds, rgb(0x1a1e24)));
                #[cfg(test)]
                if trace {
                    cx.global_mut::<PaintTrace>().0.push("backdrop");
                }
            }
            for (mut element, mask) in layers {
                window.with_content_mask(Some(mask), |window| element.paint(window, cx));
                #[cfg(test)]
                if trace {
                    cx.global_mut::<PaintTrace>().0.push("terminal");
                }
            }
            chrome.paint(window, cx);
            #[cfg(test)]
            if trace {
                cx.global_mut::<PaintTrace>().0.push("chrome");
            }
        },
    )
    .size_full()
}
