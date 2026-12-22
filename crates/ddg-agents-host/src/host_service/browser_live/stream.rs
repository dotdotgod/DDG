use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

pub(crate) struct BrowserStream {
    pub(crate) room_id: String,
    pub(crate) tab_id: String,
    pub(crate) delivery: BrowserDelivery,
    pub(crate) frames: watch::Receiver<Option<std::sync::Arc<Value>>>,
}

pub(super) struct StreamSink {
    scope: StreamScope,
    private: bool,
    frames: watch::Sender<Option<std::sync::Arc<Value>>>,
}

#[derive(Clone, Copy)]
pub(super) struct StreamScope {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) capture_id: u64,
}

impl StreamSink {
    pub(super) fn new(
        scope: StreamScope,
        private: bool,
        room_id: String,
        tab_id: String,
        mut delivery: BrowserDelivery,
    ) -> (Self, watch::Sender<()>, BrowserStream) {
        let (tx, frames) = watch::channel(None);
        let (lifetime, ended) = watch::channel(());
        delivery.stream_ended = Some(ended);
        (
            Self {
                scope,
                private,
                frames: tx,
            },
            lifetime,
            BrowserStream {
                room_id,
                tab_id,
                delivery,
                frames,
            },
        )
    }

    pub(super) fn annotation_scope(&self, capture_id: u64, alias: &str, revision: u64) -> Option<(u32, u32)> {
        if self.private || self.scope.capture_id != capture_id {
            return None;
        }
        self.frames.borrow().as_ref().filter(|view| {
            view.get("target").and_then(Value::as_str) == Some(alias)
                && view.get("annotation_revision").and_then(Value::as_u64) == Some(revision)
        }).map(|_| (self.scope.width, self.scope.height))
    }

    pub(super) fn publish(&self, mut view: Value) {
        if view.get("captureId").and_then(Value::as_u64) != Some(self.scope.capture_id) {
            return;
        }
        let Ok(frame) = BrowserFrame::deserialize(&view) else {
            return;
        };
        if (frame.width, frame.height) != (self.scope.width, self.scope.height)
            || !valid_target(&frame.target)
            || !frame.url.is_empty() && !valid_url(&frame.url)
            || frame.title.chars().count() > 96
            || frame.tabs.len() > MAX_BROWSER_TABS
            || frame
                .tabs
                .iter()
                .any(|page| !valid_target(&page.target) || page.title.chars().count() > 96)
            || frame.pointer_epoch.is_some()
            || frame.annotation_revision.is_some_and(|id| !valid_capture_id(id))
            || !valid_jpeg(&frame.jpeg)
        {
            return;
        }
        if self.private {
            view.as_object_mut().unwrap().remove("annotation_revision");
            redact_view(&mut view);
        }
        let _ = self.frames.send(Some(std::sync::Arc::new(view)));
    }
}

fn valid_jpeg(jpeg: &str) -> bool {
    let bytes = jpeg.as_bytes();
    if bytes.len() < 8
        || bytes.len() > 4 * 1024 * 1024
        || bytes.len() % 4 != 0
        || !bytes.starts_with(b"/9j/")
    {
        return false;
    }
    let (body, tail) = bytes.split_at(bytes.len() - 8);
    let mut decoded = [0; 6];
    body.iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
        && STANDARD
            .decode_slice(tail, &mut decoded)
            .is_ok_and(|len| decoded[..len].ends_with(&[0xff, 0xd9]))
}
