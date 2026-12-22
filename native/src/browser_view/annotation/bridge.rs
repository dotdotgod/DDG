use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteReply {
    annotation: AnnotationReply,
    // Older hosts include a receipt for their retired delivery phase.
    receipt: Option<String>,
}

pub(super) fn remote_reply(value: Value, id: u64, capture: bool) -> Option<AnnotationReply> {
    let reply: RemoteReply = serde_json::from_value(value).ok()?;
    let annotation = reply.annotation;
    if annotation.id != id
        || !annotation.valid()
        || capture && (annotation.hit.is_some() || annotation.reflow.is_some())
        || !capture && (annotation.failed_pin.is_some() || annotation.capture.is_some())
        || annotation.capture.as_ref().is_some_and(|capture| capture.crops.is_some())
        || reply.receipt.as_ref().is_some_and(|receipt| {
            annotation.capture.is_none()
                || receipt.is_empty()
                || receipt.len() > 128
                || !receipt.bytes().all(|b| b.is_ascii_graphic())
        })
    {
        return None;
    }
    Some(annotation)
}

pub(super) fn begin_annotation_request(
    view: &mut BrowserView,
    request: Request,
    cx: &mut Context<BrowserView>,
) -> u64 {
    let id = view.annotation.begin(request);
    cx.spawn(async move |view, cx| {
        cx.background_executor().timer(FRAME_TIMEOUT).await;
        let _ = view.update(cx, |this, cx| {
            let cef = this.uses_cef();
            if this.annotation.expire_request(id, cef) {
                sync_annotation_overlay(this);
                this.error = Some("Annotation request timed out; nothing copied.".into());
                cx.notify();
            }
        });
    })
    .detach();
    id
}

pub(super) fn dispatch_annotation(
    view: &mut BrowserView,
    id: u64,
    op: BrowserViewOp<'_>,
    cx: &mut Context<BrowserView>,
) -> bool {
    if view.uses_cef() && matches!(&op, BrowserViewOp::AnnotationHit { pin: 0, .. }) {
        return false;
    }
    if !view.is_host_backed() {
        return view.control.view(op).is_ok();
    }
    serde_json::to_value(op)
        .ok()
        .is_some_and(|action| dispatch_remote_annotation(view, id, action, cx))
}

fn dispatch_remote_annotation(
    view: &mut BrowserView,
    id: u64,
    action: Value,
    cx: &mut Context<BrowserView>,
) -> bool {
    use ddg_agents_proto::host::browser_live::{BrowserLiveMode, BrowserLiveOp};
    use std::future::{Future as _, poll_fn};

    let Some(stamp) = view.annotation.remote.as_ref() else {
        return false;
    };
    let Ok(recipient) = view.annotation_recipient(cx) else {
        return false;
    };
    if !view.input_visible
        || !stamp.recipient.same(&recipient)
        || !view
            .annotation_context_frame()
            .is_some_and(|frame| stamp.matches(frame))
    {
        return false;
    }
    let RecipientBinding::Remote(tab) = recipient.binding else {
        return false;
    };
    let capture = action["op"] == "annotationcapture";
    let op = BrowserLiveOp::Annotation {
        session_id: recipient.run.0,
        run_generation: recipient.run.1,
        foreground_pid: recipient.agent.0,
        capture_id: stamp.capture_id,
        action,
    };
    let runtime = recipient.runtime;
    view.annotation.remote_task = Some(cx.spawn(async move |view, cx| {
        let mut call = std::pin::pin!(async { tokio::time::timeout(FRAME_TIMEOUT, tab.call(op)).await });
        let reply = poll_fn(|cx| {
            let _runtime = runtime.enter();
            call.as_mut().poll(cx)
        }).await.ok().and_then(Result::ok).filter(|reply| {
            matches!(reply.mode, BrowserLiveMode::User) && reply.sdp.is_none() && reply.rtc.is_none()
        }).and_then(|reply| reply.view);
        let _ = view.update(cx, |this, cx| {
            if !this.annotation.expects(id) { return; }
            if !this.input_visible || !this.annotation_recipient(cx).is_ok_and(|recipient| {
                this.annotation.remote_recipient_matches(Some(&recipient))
            }) {
                this.annotation_recipient_changed(cx);
                return;
            }
            // GPUI may have measured the new viewport but not run the deferred layout update.
            if this.retire_resizing_annotation_stream(cx) { return; }
            if !this.annotation.remote.as_ref().is_some_and(|stamp| {
                this.annotation_context_frame().is_some_and(|frame| stamp.matches(frame))
            }) {
                this.annotation_cancel("the Remote browser document or capture changed", cx);
            } else if let Some(reply) = reply.and_then(|value| remote_reply(value, id, capture)) {
                this.apply_annotation_reply(Arc::new(reply), cx);
            } else {
                this.annotation.take_request();
                this.annotation.deferred_click = None;
                this.annotation.click_window = None;
                this.error = Some("The Remote host rejected the annotation request or the page changed.".into());
            }
            cx.notify();
        });
    }));
    true
}

pub(super) fn sync_annotation_overlay(view: &mut BrowserView) -> bool {
    #[cfg(not(all(target_os = "macos", debug_assertions)))]
    let _ = view;
    #[cfg(all(target_os = "macos", debug_assertions))]
    if view.uses_cef() {
        if !view.cef_overlay_can_sync() {
            return false;
        }
        let (pins, hits) = view
            .annotation
            .session
            .marks()
            .iter()
            .map(|(&pin, mark)| (pin, mark.hit_id))
            .unzip();
        return view.set_cef_overlay(pins, hits);
    }
    true
}

pub(super) fn annotation_reply(
    view: &mut BrowserView,
    reply: Arc<AnnotationReply>,
    cx: &mut Context<BrowserView>,
) {
    if view.annotation.remote.is_some() {
        return;
    }
    if view.uses_cef()
        && view.annotation.expects(reply.id)
        && !view
            .annotation_recipient(cx)
            .is_ok_and(|recipient| view.annotation.agent_matches(recipient.agent))
    {
        view.annotation_recipient_changed(cx);
        return;
    }
    view.apply_annotation_reply(reply, cx);
}
