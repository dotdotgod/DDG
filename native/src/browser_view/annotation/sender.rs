use super::*;

pub(super) const ASSET_PREFIX: &str = "ddg-browser-annotation-";
pub(super) const ASSET_TTL: Duration = Duration::from_secs(15 * 60);

fn annotation_viewport_current(view: &BrowserView) -> bool {
    view.annotation
        .scope
        .as_ref()
        .is_some_and(|(target, revision, w, h)| {
            let zoom = if view.uses_cef() {
                DEFAULT_ZOOM
            } else {
                view.zoom_index
            };
            zoomed_viewport(view.viewport.get().size, zoom) == Some((*w, *h))
                && view.annotation_context_frame().is_some_and(|frame| {
                    &frame.target == target
                        && frame.annotation_revision == Some(*revision)
                        && (frame.width, frame.height) == (*w, *h)
                })
        })
}

fn annotation_send_frame_current(view: &BrowserView, attempt: &SendAttempt) -> bool {
    view.input_visible
        && view.annotation.reflow.is_none()
        && annotation_viewport_current(view)
        && view
            .annotation_context_frame()
            .is_some_and(|frame| frame.capture_id == attempt.capture_id && frame.url == attempt.url)
}

fn focused(view: &BrowserView, window: &Window) -> bool {
    window.is_window_active() && view.has_focus(window) && view.input_visible && !view.input_covered
}

pub(super) fn send_annotations(
    view: &mut BrowserView,
    window: &mut Window,
    cx: &mut Context<BrowserView>,
) {
    if !view.annotation.active()
        || view.annotation.recipient_changed
        || !focused(view, window)
        || view.marked.is_some()
        || view.annotation_send_pending()
        || view.annotation.reflow.is_some()
        || !annotation_viewport_current(view)
    {
        return;
    }
    view.annotation.retire_hover();
    if view.annotation.pending.is_some() {
        return;
    }
    let notes = match view.annotation.session.notes(&view.address) {
        Ok(notes) => notes,
        Err(reason) => {
            view.error = Some(reason.into());
            cx.notify();
            return;
        }
    };
    match view.annotation_recipient(cx) {
        Ok(recipient) if view.annotation.agent_matches(recipient.agent)
            && view.annotation.recipient.as_ref().is_some_and(|pinned| pinned.same(&recipient)) =>
        {
            capture_annotations(view, recipient, notes, cx);
        }
        Ok(_) | Err(_) => view.annotation_recipient_changed(cx),
    }
    cx.notify();
}

fn capture_annotations(
    view: &mut BrowserView,
    recipient: Recipient,
    notes: Vec<(u8, String)>,
    cx: &mut Context<BrowserView>,
) {
    let Some((target, revision, _, _)) = view.annotation.scope.clone() else {
        return;
    };
    let Some(frame) = view.annotation_context_frame() else {
        return;
    };
    let pins: Vec<_> = notes.iter().map(|&(pin, _)| pin).collect();
    let attempt = SendAttempt {
        recipient,
        notes,
        capture_id: frame.capture_id,
        url: frame.url.clone(),
    };
    view.annotation.hover = None;
    view.annotation.deferred_click = None;
    if !bridge::sync_annotation_overlay(view) {
        view.error = Some("Live markers are busy. Try sending again.".into());
        return;
    }
    let id = bridge::begin_annotation_request(view, Request::Capture(attempt), cx);
    view.error = None;
    if !bridge::dispatch_annotation(
        view,
        id,
        BrowserViewOp::AnnotationCapture {
            target: &target,
            id,
            revision,
            pins: &pins,
        },
        cx,
    ) {
        view.annotation.take_request();
        bridge::sync_annotation_overlay(view);
        view.error = Some("Browser capture is unavailable; nothing sent.".into());
    }
}

fn prepare_local_annotation(
    view: &mut BrowserView,
    attempt: SendAttempt,
    reply: Arc<AnnotationReply>,
    cx: &mut Context<BrowserView>,
) {
    let id = bridge::begin_annotation_request(view, Request::Processing, cx);
    let notes = attempt.notes.clone();
    #[cfg(test)]
    let test_root = view
        .annotation
        .test_recipient
        .as_ref()
        .map(|(_, root)| root.clone());
    let prepared = attempt.recipient.runtime.spawn_blocking(move || {
        let (mut payload, files) = build_local_assets(reply.capture.as_ref()?, &notes)?;
        #[cfg(not(test))]
        let root = annotation_root()?;
        #[cfg(test)]
        let root = test_root.or_else(annotation_root)?;
        prepare_assets(&root, &files, &mut payload)
    });
    cx.spawn(async move |view, cx| {
        let prepared = prepared.await.ok().flatten();
        let _ = view.update(cx, |this, cx| {
            if !matches!(this.annotation.pending, Some((seq, Request::Processing)) if seq == id) {
                return;
            }
            this.annotation.take_request();
            if !recipient_current(this, &attempt, cx) {
                this.annotation_recipient_changed(cx);
            } else if !annotation_send_frame_current(this, &attempt) {
                this.error = Some("The browser view changed. Try again; draft kept.".into());
            } else if let Some((directory, text)) = prepared {
                deliver(this, attempt, text, Some(directory), cx);
            } else {
                this.error = Some("Could not prepare the screenshot; nothing copied.".into());
            }
            cx.notify();
        });
    })
    .detach();
}

fn recipient_current(view: &BrowserView, attempt: &SendAttempt, cx: &Context<BrowserView>) -> bool {
    !view.annotation.recipient_changed
        && view.annotation_recipient(cx).is_ok_and(|current| attempt.recipient.same(&current))
}

pub(super) fn deliver(
    view: &mut BrowserView,
    attempt: SendAttempt,
    mut text: String,
    directory: Option<tempfile::TempDir>,
    cx: &mut Context<BrowserView>,
) {
    if !annotation_send_frame_current(view, &attempt) || view.input_covered
        || view.annotation.session.notes(&view.address).as_ref() != Ok(&attempt.notes)
    {
        view.error = Some("Page or comments changed. Review and send again.".into());
        return;
    }
    let recipient = attempt.recipient;
    let connection = match &recipient.binding {
        RecipientBinding::Local(parent) => parent.connection(),
        RecipientBinding::Remote(tab) => &tab.connection,
    }.clone();
    let (tab, generation) = recipient.run;
    let (pid, _) = recipient.agent;
    text.push('\r');
    if text.len() > 65_536 {
        view.error = Some("Annotations exceed 64 KiB. Remove a marker and try again.".into());
        return;
    }
    let id = view.annotation.begin(Request::Processing);
    if let Some(directory) = directory {
        // Delivery may succeed even if the acknowledgement is lost.
        let path = directory.keep();
        recipient.runtime.spawn(async move {
            tokio::time::sleep(ASSET_TTL).await;
            let _ = tokio::fs::remove_dir_all(path).await;
        });
    }
    let sent = recipient.runtime.spawn(async move {
        connection.send_to_agent(tab, generation, pid, text.as_bytes()).await
            .is_ok_and(|r| r.run_generation == generation && r.byte_len as usize == text.len())
    });
    cx.spawn(async move |view, cx| {
        let confirmed = sent.await.unwrap_or(false);
        let _ = view.update(cx, |view, cx| {
            if !view.annotation.expects(id) { return; }
            view.annotation.take_request();
            if confirmed {
                view.annotation_reset(cx);
                view.error = Some("Sent to Pi.".into());
            } else {
                view.error = Some("Send not confirmed. Check the Pi session before retrying. Draft kept.".into());
            }
            cx.notify();
        });
    }).detach();
}

fn prepare_assets(
    root: &std::path::Path,
    files: &[(String, Vec<u8>)],
    payload: &mut Value,
) -> Option<(tempfile::TempDir, String)> {
    prune_annotation_files(root);
    let directory = tempfile::Builder::new()
        .prefix(ASSET_PREFIX)
        .tempdir_in(root)
        .ok()?;
    let mut assets = Vec::new();
    for (name, bytes) in files {
        let path = directory.path().join(name);
        std::fs::write(&path, bytes).ok()?;
        assets.push(path.to_str()?.to_owned());
    }
    payload["assets"] = json!(assets);
    Some((directory, serde_json::to_string(payload).ok()?))
}

#[cfg(unix)]
fn annotation_root() -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let state = ddg_agents_os::paths::state_dir()
        .ok()?
        .canonicalize()
        .ok()?;
    let uid = unsafe { libc::geteuid() };
    let parent = state.metadata().ok()?;
    if !parent.is_dir() || parent.uid() != uid || parent.mode() & 0o022 != 0 {
        return None;
    }
    let root = state.join("browser-annotations");
    match std::fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let meta = root.symlink_metadata().ok()?;
    (meta.is_dir() && meta.uid() == uid && meta.mode() & 0o777 == 0o700).then_some(root)
}

#[cfg(not(unix))]
fn annotation_root() -> Option<PathBuf> {
    None
}

pub(super) fn prune_annotation_files(root: &std::path::Path) {
    // Only sweep inside the verified private DDG directory, never in a shared temp root.
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .and_then(|name| name.strip_prefix(ASSET_PREFIX))
            .is_none_or(|suffix| {
                suffix.len() != 6 || !suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        if entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|stamp| stamp.elapsed().ok())
            .is_some_and(|age| age > ASSET_TTL)
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub(super) fn encode(image: &RgbaImage) -> Option<Vec<u8>> {
    use image::ImageEncoder as _;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            image,
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    Some(png)
}

fn number(image: &mut RgbaImage, x: u32, y: u32, n: u8) {
    const DIGITS: [[u8; 5]; 8] = [
        [2, 6, 2, 2, 7],
        [7, 1, 7, 4, 7],
        [7, 1, 7, 1, 7],
        [5, 5, 7, 1, 1],
        [7, 4, 7, 1, 7],
        [7, 4, 7, 5, 7],
        [7, 1, 2, 2, 2],
        [7, 5, 7, 5, 7],
    ];
    let x = x.min(image.width().saturating_sub(14));
    let y = y.min(image.height().saturating_sub(18));
    for j in 0..18 {
        for i in 0..14 {
            let white = (4..10).contains(&i)
                && (4..14).contains(&j)
                && (DIGITS[n as usize - 1][((j - 4) / 2) as usize] & (4 >> ((i - 4) / 2))) != 0;
            image.put_pixel(
                x + i,
                y + j,
                if white {
                    Rgba([255, 255, 255, 255])
                } else {
                    Rgba([40, 114, 242, 255])
                },
            );
        }
    }
}

pub(super) fn decode_annotation_screenshot(capture: &AnnotationCapture) -> Option<RgbaImage> {
    decode_png(&capture.png, capture.preview_dimensions()?)
}

fn decode_png(png: &str, (w, h): (u32, u32)) -> Option<RgbaImage> {
    let bytes = STANDARD.decode(png).ok()?;
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(w);
    limits.max_image_height = Some(h);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?.into_rgba8();
    (image.dimensions() == (w, h)).then_some(image)
}

pub(super) fn raster_bounds(
    bounds: [i32; 4],
    [vw, vh]: [u32; 2],
    (w, h): (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let (x, y, width, height) = clip(bounds, vw, vh)?;
    // Round outward so small marks retain their pixels even when the screenshot is downsampled.
    let left = x * w / vw;
    let top = y * h / vh;
    let right = ((x + width) * w).div_ceil(vw);
    let bottom = ((y + height) * h).div_ceil(vh);
    Some((left, top, right - left, bottom - top))
}

pub(super) fn build_local_assets(
    capture: &AnnotationCapture,
    notes: &[(u8, String)],
) -> Option<(Value, Vec<(String, Vec<u8>)>)> {
    let mut image = decode_annotation_screenshot(capture)?;
    let (w, h) = image.dimensions();
    let mut entries = Vec::new();
    let mut files = Vec::new();
    let mut labels = Vec::new();
    for (index, ((n, comment), element)) in notes.iter().zip(&capture.marks).enumerate() {
        let png = capture.crops.as_ref().and_then(|crops| crops[index].as_deref());
        let crop = match (raster_bounds(element.bounds, capture.viewport, (w, h)), png) {
            (Some((x, y, width, height)), None) => {
                labels.push((x, y, width, height, *n));
                let scale = (1024. / width.max(height) as f32).min(2.);
                let crop = imageops::crop_imm(&image, x, y, width, height).to_image();
                imageops::resize(
                    &crop,
                    (width as f32 * scale).ceil() as u32,
                    (height as f32 * scale).ceil() as u32,
                    imageops::FilterType::Triangle,
                )
            }
            (None, Some(png)) => decode_png(png, AnnotationCapture::crop_dimensions(png, element.bounds)?)?,
            _ => return None,
        };
        let file = format!("element-{n}.png");
        entries.push(annotation_entry(*n, comment, element, Some(&file)));
        files.push((file, encode(&crop)?));
    }
    // Outline first, then place labels without overlap even for nested annotations.
    let blue = Rgba([66, 139, 255, 255]);
    let mut badges = Vec::new();
    for (x, y, width, height, n) in labels {
        for i in x..x + width {
            image.put_pixel(i, y, blue);
            image.put_pixel(i, y + height - 1, blue);
        }
        for j in y..y + height {
            image.put_pixel(x, j, blue);
            image.put_pixel(x + width - 1, j, blue);
        }
        if w < 14 || h < 18 {
            continue;
        }
        let top = y.min(h - 18);
        let left = (0..w - 13)
            .map(|i| (x.min(w - 14) + i) % (w - 13))
            .find(|left| {
                !badges
                    .iter()
                    .any(|&(a, b): &(u32, u32)| left.abs_diff(a) < 14 && top.abs_diff(b) < 18)
            })?;
        badges.push((left, top));
        number(&mut image, left, top, n);
    }
    files.insert(0, ("viewport.png".into(), encode(&image)?));
    let mut payload = annotation_payload(capture, entries);
    payload["viewport_asset"] = json!("viewport.png");
    Some((payload, files))
}

fn annotation_entry(
    number: u8,
    comment: &str,
    element: &ddg_agents_transport::service_bridge::AnnotationElement,
    asset: Option<&str>,
) -> Value {
    let mut entry = json!({"number":number, "user_request":comment, "untrusted_page_element":element});
    if let Some(asset) = asset {
        entry["asset"] = json!(asset);
    }
    entry
}

fn annotation_payload(capture: &AnnotationCapture, entries: Vec<Value>) -> Value {
    json!({"type":"ddg.browser_annotation.v1", "untrusted_page":{
        "url":capture.url, "viewport":capture.viewport, "scroll":capture.scroll
    }, "annotations":entries})
}

pub(super) fn remote_annotation_text(capture: &AnnotationCapture, notes: &[(u8, String)]) -> String {
    let entries = notes.iter().zip(&capture.marks)
        .map(|((pin, comment), element)| annotation_entry(*pin, comment, element, None))
        .collect();
    annotation_payload(capture, entries).to_string()
}

pub(super) fn finish_capture(
    view: &mut BrowserView,
    attempt: SendAttempt,
    reply: Arc<AnnotationReply>,
    capture_current: bool,
    (width, height): (u32, u32),
    cx: &mut Context<BrowserView>,
) {
    bridge::sync_annotation_overlay(view);
    let current = capture_current && annotation_send_frame_current(view, &attempt);
    if current
        && let Some(pin) = reply.failed_pin
        && attempt.notes.iter().any(|&(n, _)| n == pin)
    {
        view.error = Some(format!("Could not capture marker #{pin}. Check or remove it before retrying. Draft kept."));
    } else if current
        && let Some(capture) = &reply.capture
        && capture.marks.len() == attempt.notes.len()
        && capture.viewport == [width, height]
    {
        if !recipient_current(view, &attempt, cx) {
            view.annotation_recipient_changed(cx);
            return;
        }
        match &attempt.recipient.binding {
            RecipientBinding::Remote(_) => {
                let text = remote_annotation_text(capture, &attempt.notes);
                deliver(view, attempt, text, None, cx);
            }
            RecipientBinding::Local(_) => prepare_local_annotation(view, attempt, reply, cx),
        }
    } else {
        view.error =
            Some("Could not capture this page. Check the page and markers, then try again.".into());
    }
}
