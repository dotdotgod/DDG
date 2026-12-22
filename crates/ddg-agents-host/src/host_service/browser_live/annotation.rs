use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use ddg_agents_transport::service_bridge::{AnnotationReply, MAX_VIEW_JPEG};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Hit,
    Capture,
    Check,
    Reflow(usize),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "op", rename_all = "lowercase")]
enum Action {
    AnnotationHit {
        id: u64,
        target: String,
        revision: u64,
        x: f64,
        y: f64,
        pin: u8,
    },
    AnnotationCapture {
        id: u64,
        target: String,
        revision: u64,
        pins: Vec<u8>,
    },
    AnnotationCheck {
        id: u64,
        target: String,
        revision: u64,
    },
    AnnotationReflow {
        id: u64,
        target: String,
        revision: u64,
        pins: Vec<u8>,
        hits: Vec<u64>,
    },
}

impl Action {
    fn scope(&self) -> (u64, &str, u64) {
        match self {
            Self::AnnotationHit {
                id,
                target,
                revision,
                ..
            }
            | Self::AnnotationCapture {
                id,
                target,
                revision,
                ..
            }
            | Self::AnnotationCheck {
                id,
                target,
                revision,
            }
            | Self::AnnotationReflow { id, target, revision, .. } => (*id, target, *revision),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::AnnotationHit { .. } => Kind::Hit,
            Self::AnnotationCapture { .. } => Kind::Capture,
            Self::AnnotationReflow { pins, .. } => Kind::Reflow(pins.len()),
            Self::AnnotationCheck { .. } => Kind::Check,
        }
    }
}

// Opaque to the client: two foreground lifetimes can reuse the same request IDs.
pub(super) struct Owner {
    key: Uuid,
    grant: Grant,
    delivery: BrowserDelivery,
}

pub(super) fn worker_reply(
    reply: &WorkerReply,
    id: u64,
    revision: u64,
    kind: Kind,
) -> Option<AnnotationReply> {
    if reply.rtc.is_some() || reply.sdp.is_some() {
        return None;
    }
    let value = reply.view.as_ref()?.as_object()?;
    if value.len() != 1 {
        return None;
    }
    let annotation = AnnotationReply::deserialize(value.get("annotation")?).ok()?;
    if annotation.id != id || !annotation.valid() {
        return None;
    }
    match annotation.revision {
        None => Some(annotation),
        Some(actual) if actual == revision => {
            let valid = match kind {
                Kind::Hit => annotation.hit.is_some(),
                Kind::Check => annotation.hit.is_none() && annotation.capture.is_none()
                    && annotation.reflow.is_none() && annotation.failed_pin.is_none(),
                Kind::Reflow(count) => annotation.reflow.as_ref().is_some_and(|bounds| bounds.len() == count),
                Kind::Capture => {
                    annotation.failed_pin.is_some()
                        || annotation.capture.as_ref().is_some_and(|capture| {
                            capture.crops.is_none()
                                && valid_preview_png(&capture.png, capture.viewport)
                                && capture.url.len() <= MAX_URL
                                && valid_url(&capture.url)
                                && !capture.url.contains(['?', '#'])
                                && (1..=8).contains(&capture.marks.len())
                        })
                }
            };
            valid.then_some(annotation)
        }
        _ => None,
    }
}

fn valid_preview_png(png: &str, [width, height]: [u32; 2]) -> bool {
    if !valid_size(width, height)
        || !(32..=MAX_VIEW_JPEG).contains(&png.len())
        || !png.len().is_multiple_of(4)
    {
        return false;
    }
    let mut header = [0u8; 24];
    if STANDARD.decode_slice(&png.as_bytes()[..32], &mut header) != Ok(header.len())
        || &header[..16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR"
    {
        return false;
    }
    let w = u32::from_be_bytes(header[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(header[20..24].try_into().unwrap());
    (1..=width.min(2560)).contains(&w)
        && (1..=height.min(2560)).contains(&h)
        && w * h <= 1920 * 1080
        && (w * height).abs_diff(h * width) <= 2 * width.max(height)
}

#[test]
fn preview_png_checks_logical_size_and_independent_raster_budget() {
    let size = [3840, 2160];
    let png = "iVBORw0KGgoAAAANSUhEUgAAB4AAAAQ4"; // 1920x1080 IHDR
    assert!(valid_preview_png(png, size));
    assert!(!valid_preview_png(png, [1000, 800]));
    assert!(!valid_preview_png(png, [8192, 2049]));
    assert!(!valid_preview_png("iVBORw0KGgoAAAANSUhEUgAAB9AAAARl", size)); // over budget
    assert!(!valid_preview_png("iVBORw0KGgoAAAANSUhEUgAAB4AAAAQ7", size)); // wrong aspect
    assert!(!valid_preview_png("iVBORw0KGgoAAAANSUhEUv////8AAAAK", size)); // overflow bound
    assert!(!valid_preview_png("iVBORw0KGgo=", size)); // truncated header
}

#[test]
fn worker_capture_failure_cannot_verify_a_receipt_and_crops_stay_local() {
    let mut reply = WorkerReply {
        view: Some(json!({"annotation":{"id":3,"revision":9,"failed_pin":7}})),
        error: None,
        rtc: None,
        sdp: None,
    };
    assert!(worker_reply(&reply, 3, 9, Kind::Capture).is_some());
    assert!(worker_reply(&reply, 3, 9, Kind::Check).is_none());
    assert!(worker_reply(&reply, 3, 9, Kind::Hit).is_none());
    assert!(worker_reply(&reply, 3, 8, Kind::Capture).is_none());
    assert!(worker_reply(&reply, 4, 9, Kind::Capture).is_none());
    reply.view = Some(json!({"annotation":{"id":3,"revision":9,"capture":{
        "url":"https://example.test/","viewport":[320,200],"scroll":[0,0],
        "marks":[{"tag":"p","id":"","classes":[],"selector":"p:nth-child(1)",
            "bounds":[0,200,20,20],"html":"<p></p>","styles":{}}],
        "png":"iVBORw0KGgoAAAANSUhEUgAAAUAAAADI","crops":["iVBORw0KGgoAAAANSUhEUgAAABQAAAAU"]
    }}}));
    assert!(worker_reply(&reply, 3, 9, Kind::Capture).is_none());
    reply.view.as_mut().unwrap()["annotation"]["capture"].as_object_mut().unwrap().remove("crops");
    assert!(worker_reply(&reply, 3, 9, Kind::Capture).is_some());
}

fn valid_pins(pins: &[u8]) -> bool {
    let mut seen = 0u16;
    (1..=8).contains(&pins.len())
        && pins.iter().all(|pin| {
            if !(1..=8).contains(pin) {
                return false;
            }
            let bit = 1 << *pin;
            let fresh = seen & bit == 0;
            seen |= bit;
            fresh
        })
}

impl HostService {
    pub(super) async fn live_annotation(
        &self,
        live: &mut LiveTab,
        room: &str,
        session_id: String,
        run_generation: u64,
        foreground_pid: u32,
        capture_id: u64,
        action: Value,
        authorize: &impl Fn() -> Result<(), RpcError>,
    ) -> Result<(WorkerReply, BrowserDelivery), RpcError> {
        if !valid_capture_id(capture_id) || action.to_string().len() > 8192 {
            return Err(invalid());
        }
        let parsed = Action::deserialize(&action).map_err(|_| invalid())?;
        let (id, alias, revision) = parsed.scope();
        if !valid_capture_id(id) || !valid_capture_id(revision) || !valid_target(alias) {
            return Err(invalid());
        }
        authorize()?;
        let grant = self.bind_live_agent(session_id, run_generation)?;
        if foreground_pid == 0 || grant.runtime.1 != foreground_pid {
            return Err(denied());
        }
        let same_room = |st: &HostState, grant: &Grant| {
            active(st, grant)
                && find_tab(&st.catalog, &grant.session_id)
                    .is_ok_and(|(record, _)| record.id == room)
                && st.ops.check_room_delete(room).is_ok()
        };
        if !same_room(&self.lock(), &grant) {
            return Err(denied());
        }
        let (sink, end) = live
            .worker
            .as_ref()
            .and_then(|worker| {
                worker
                    .output
                    .lock()
                    .unwrap()
                    .stream
                    .as_ref()
                    .map(|(sink, ended)| (sink.clone(), ended.subscribe()))
            })
            .ok_or_else(denied)?;
        let dimensions = sink
            .annotation_scope(capture_id, alias, revision)
            .ok_or_else(denied)?;
        let guard = BrowserDelivery {
            stream_ended: Some(end),
            ..live.delivery(Some((
                grant.clone(),
                self.browser_live.admission.subscribe(),
            )))
        };
        match &parsed {
            Action::AnnotationHit { x, y, pin, .. } => {
                if *pin > 8
                    || !(0.0..f64::from(dimensions.0)).contains(x)
                    || !(0.0..f64::from(dimensions.1)).contains(y)
                {
                    return Err(invalid());
                }
            }
            Action::AnnotationCapture { pins, .. } if !valid_pins(pins) => return Err(invalid()),
            Action::AnnotationReflow { pins, hits, .. } => {
                if !valid_pins(pins) || !pins.windows(2).all(|pair| pair[0] < pair[1])
                    || pins.len() != hits.len() || !hits.iter().copied().all(valid_capture_id)
                {
                    return Err(invalid());
                }
            }
            _ => {}
        }
        let owner = match &live.annotation_owner {
            Some(owner) if owner.grant.session_id == grant.session_id
                && owner.grant.run_generation == grant.run_generation
                && owner.delivery.current(self)
                && same_room(&self.lock(), &owner.grant) => owner.key,
            _ if matches!(parsed, Action::AnnotationReflow { .. }) => {
                return Err(denied());
            }
            _ => {
                let key = Uuid::new_v4();
                live.annotation_owner = Some(Owner {
                    key,
                    grant: grant.clone(),
                    // Global admission can change when an unrelated terminal closes.
                    // Keep it on each reply guard, not on this recipient's pin lifetime.
                    delivery: live.delivery(None),
                });
                key
            }
        };
        let kind = parsed.kind();
        let mut reply = live
            .send(
                json!({"annotation":{"captureId":capture_id,"action":action,"verify":false,"owner":owner.to_string()}}),
                ReplyKind::Annotation { id, revision, kind },
            )
            .await?;
        authorize()?;
        if !guard.current(self)
            || !same_room(&self.lock(), &grant)
            || sink.annotation_scope(capture_id, alias, revision) != Some(dimensions)
        {
            return Err(denied());
        }
        if let Action::AnnotationCapture { pins, .. } = parsed {
            let annotation = worker_reply(&reply, id, revision, kind).ok_or_else(unavailable)?;
            if annotation.failed_pin.is_some_and(|pin| !pins.contains(&pin)) {
                return Err(unavailable());
            }
            let Some(capture) = annotation.capture else { return Ok((reply, guard)); };
            if capture.marks.len() != pins.len() || capture.viewport != [dimensions.0, dimensions.1]
            {
                return Err(unavailable());
            }
            reply.view.as_mut().unwrap()["receipt"] = json!(Uuid::new_v4().to_string());
        }
        Ok((reply, guard))
    }
}
