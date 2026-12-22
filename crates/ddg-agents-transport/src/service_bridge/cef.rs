//! Private policy worker for one Native CEF view. This module opens only child pipes.

use std::{io, process::Stdio, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, BufReader},
    process::Command,
    runtime::Handle,
    sync::mpsc,
};

use super::{
    BrowserCommands, ControlInput, MAX_BROWSER_EVENT_LINE, bundled_file, relay_browser_output,
    resolve_bundled_browser,
};

const MAX_COMMAND: usize = 1024 * 1024;
const MAX_REPLY: usize = 8 * 1024 * 1024;
const QUEUE: usize = 8;
const PREFIX: &[u8] = b"{\"cef\":";
const SUFFIX: &[u8] = b"}\n";

/// Drop both endpoints when the Native CEF view is closed or replaced.
/// Neither endpoint carries browser-level CDP sessions.
pub struct CefBridge {
    pub commands: mpsc::Receiver<Vec<u8>>,
    pub replies: mpsc::Sender<Vec<u8>>,
}

pub fn start(runtime: &Handle, control: BrowserCommands) -> CefBridge {
    let (command_tx, commands) = mpsc::channel(QUEUE);
    let (replies, reply_rx) = mpsc::channel(QUEUE);
    runtime.spawn(async move {
        let mut control = control;
        let result = run(&mut control, command_tx, reply_rx).await;
        control.frames.send_modify(|update| {
            update.invalidations = update.invalidations.wrapping_add(1);
            update.frame = None;
        });
        control.state.send_modify(|state| {
            state.ready = false;
            if result.is_err() {
                state.error = Some("Browser tools unavailable. Reopen Browser.".into());
            }
        });
    });
    CefBridge { commands, replies }
}

async fn run(
    control: &mut BrowserCommands,
    commands: mpsc::Sender<Vec<u8>>,
    mut replies: mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    if commands.is_closed() || replies.is_closed() {
        return Ok(());
    }
    let (node, entry) = resolve_bundled_browser()?;
    let root = entry.parent().ok_or(io::ErrorKind::NotFound)?;
    let script = bundled_file(root, "embedded.mjs")?;
    let mut child = Command::new(node)
        .arg(script)
        .arg("--cef-private")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let input = child.stdin.take().expect("piped CEF worker stdin");
    let output = child.stdout.take().expect("piped CEF worker stdout");
    control.state.send_modify(|state| state.ready = true);
    let result = tokio::select! {
        biased;
        _ = commands.closed() => Ok(()),
        status = child.wait() => status.and_then(|status| if status.success() { Ok(()) } else { Err(invalid()) }),
        result = write_worker(input, &mut control.view, &mut control.pointer_authority, &mut replies) => result,
        result = read_worker(output, &commands, &control.frames, &control.pointer_events) => result,
    };
    drop(commands);
    drop(replies);
    // The stdin pipe is closed now; let Node clean up an in-flight projection before forcing exit.
    let cleanup = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(status) => status.map(|_| ()),
        Err(_) => child.kill().await,
    };
    result.and(cleanup)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid private CEF record")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    cef: T,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PageCommand {
    id: i32,
    method: String,
    params: Map<String, Value>,
}

fn unwrap_command(line: &[u8]) -> io::Result<Option<Vec<u8>>> {
    // Other BrowserOutput records can be larger than a CEF command.
    if !line.starts_with(PREFIX) {
        return Ok(None);
    }
    if line.len() + 1 > MAX_COMMAND {
        return Err(invalid());
    }
    let Envelope { cef } =
        serde_json::from_slice::<Envelope<PageCommand>>(line).map_err(|_| invalid())?;
    if cef.id <= 0
        || !matches!(
            cef.method.as_str(),
            "Page.enable"
                | "Page.getFrameTree"
                | "Page.getLayoutMetrics"
                | "Page.createIsolatedWorld"
                | "Page.addScriptToEvaluateOnNewDocument"
                | "Page.captureScreenshot"
                | "Runtime.evaluate"
                | "Runtime.enable"
                | "Runtime.disable"
                | "Network.enable"
                | "Network.disable"
                | "Input.dispatchMouseEvent"
                | "Input.dispatchKeyEvent"
                | "Input.insertText"
        )
    {
        return Err(invalid());
    }
    let raw = serde_json::to_vec(&cef).map_err(|_| invalid())?;
    if raw.len() > MAX_COMMAND - PREFIX.len() - SUFFIX.len() {
        return Err(invalid());
    }
    Ok(Some(raw))
}

fn wrap_reply(raw: Vec<u8>) -> io::Result<Vec<u8>> {
    if raw.len() > MAX_REPLY - PREFIX.len() - SUFFIX.len() || raw.contains(&b'\n') {
        return Err(invalid());
    }
    let mut message: Map<String, Value> = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    let event = message
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    let response = message
        .get("id")
        .and_then(Value::as_i64)
        .is_some_and(|id| (1..=i64::from(i32::MAX)).contains(&id));
    let raw = if event && message.len() == 1 {
        // Some CDP events omit params when the method has no arguments.
        message.insert("params".into(), Value::Object(Map::new()));
        serde_json::to_vec(&message).map_err(|_| invalid())?
    } else if message.len() == 2
        && (event && message.get("params").is_some_and(Value::is_object)
            || response
                && ["result", "error"]
                    .iter()
                    .any(|key| message.get(*key).is_some_and(Value::is_object)))
    {
        raw
    } else {
        return Err(invalid());
    };
    if raw.len() > MAX_REPLY - PREFIX.len() - SUFFIX.len() {
        return Err(invalid());
    }
    let mut line = Vec::with_capacity(PREFIX.len() + raw.len() + SUFFIX.len());
    line.extend_from_slice(PREFIX);
    line.extend(raw);
    line.extend_from_slice(SUFFIX);
    Ok(line)
}

async fn write_worker(
    mut input: impl AsyncWrite + Unpin + Send,
    view: &mut mpsc::Receiver<super::ViewControl>,
    authority: &mut tokio::sync::watch::Receiver<Vec<u8>>,
    replies: &mut mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    loop {
        if replies.is_closed() {
            return Ok(());
        }
        tokio::select! {
            biased;
            changed = authority.changed() => {
                if changed.is_err() { return Ok(()); }
                let frame = authority.borrow_and_update().clone();
                input.send_line(&frame, None).await?;
            }
            frame = view.recv() => {
                let Some(frame) = frame else { return Ok(()) };
                frame.write(&mut input).await?;
            }
            reply = replies.recv() => {
                let Some(reply) = reply else { return Ok(()) };
                input.send_line(&wrap_reply(reply)?, None).await?;
            }
        }
    }
}

async fn read_worker(
    output: impl AsyncRead + Unpin,
    commands: &mpsc::Sender<Vec<u8>>,
    frames: &tokio::sync::watch::Sender<super::BrowserFrameUpdate>,
    pointers: &tokio::sync::broadcast::Sender<super::BrowserPointerEvent>,
) -> io::Result<()> {
    let mut output = BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut output)
            .take(MAX_BROWSER_EVENT_LINE as u64)
            .read_until(b'\n', &mut line)
            .await?
            == 0
        {
            return Ok(());
        }
        if line.pop() != Some(b'\n') {
            return Err(invalid());
        }
        if let Some(command) = unwrap_command(&line)? {
            // Never let a stalled Native view queue stale mouse or key input.
            commands
                .try_send(command)
                .map_err(|_| io::Error::other("Private CEF view unavailable"))?;
        } else {
            relay_browser_output(&line, frames, pointers, true, true, true)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_bridge::{BrowserViewOp, ViewControl, browser_control};

    #[test]
    fn page_commands_are_bounded_and_deny_browser_access() {
        let cmd = br#"{"cef":{"id":1,"method":"Page.getFrameTree","params":{}}}"#;
        let raw = unwrap_command(cmd).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap()["method"],
            "Page.getFrameTree"
        );
        for bad in [
            br#"{"cef":{"id":1,"method":"Target.getTargets","params":{}}}"#.as_slice(),
            br#"{"cef":{"id":1,"method":"Page.getFrameTree","params":{},"sessionId":"other"}}"#,
            br#"{"cef":{"id":1,"method":"Page.getFrameTree","params":{}},"view":{}}"#,
        ] {
            assert!(unwrap_command(bad).is_err());
        }
        let mut oversized = cmd.to_vec();
        oversized.resize(MAX_COMMAND, b' ');
        assert!(unwrap_command(&oversized).is_err());
    }

    #[test]
    fn page_events_and_replies_have_strict_envelopes() {
        assert_eq!(
            wrap_reply(br#"{"id":1,"result":{}}"#.to_vec()).unwrap(),
            b"{\"cef\":{\"id\":1,\"result\":{}}}\n"
        );
        assert_eq!(
            wrap_reply(br#"{"method":"Runtime.executionContextsCleared"}"#.to_vec()).unwrap(),
            b"{\"cef\":{\"method\":\"Runtime.executionContextsCleared\",\"params\":{}}}\n"
        );
        assert!(wrap_reply(br#"{"id":1,"result":{},"sessionId":"other"}"#.to_vec()).is_err());
        assert!(wrap_reply(b"{\n\"method\":\"Example.event\"}".to_vec()).is_err());
        assert!(wrap_reply(vec![b' '; MAX_REPLY]).is_err());
    }

    #[tokio::test]
    async fn writer_prioritizes_revocation_and_drops_expired_work() {
        let (control, mut worker) = browser_control();
        let (send, mut pending) = mpsc::channel(2);
        send.try_send(ViewControl {
            bytes: b"expired\n".to_vec(),
            expiry: Some(tokio::time::Instant::now()),
        })
        .unwrap();
        send.try_send(ViewControl {
            bytes: b"current\n".to_vec(),
            expiry: None,
        })
        .unwrap();
        control.view(BrowserViewOp::AgentStop).unwrap();
        let (reply_tx, mut replies) = mpsc::channel(QUEUE);
        reply_tx
            .try_send(br#"{"id":7,"result":{}}"#.to_vec())
            .unwrap();
        let (input, mut output) = tokio::io::duplex(256);
        let writer = tokio::spawn(async move {
            write_worker(
                input,
                &mut pending,
                &mut worker.pointer_authority,
                &mut replies,
            )
            .await
        });
        let expected =
            b"{\"view\":{\"op\":\"agentstop\"}}\ncurrent\n{\"cef\":{\"id\":7,\"result\":{}}}\n";
        let mut actual = vec![0; expected.len()];
        output.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual.as_slice(), expected);
        drop(reply_tx);
        writer.await.unwrap().unwrap();
    }

    #[test]
    fn live_annotation_controls_have_private_wire_shapes() {
        let encode = |op| serde_json::from_slice::<Value>(&super::super::encode_view(op).unwrap()).unwrap();
        assert_eq!(
            encode(BrowserViewOp::AnnotationLive { width: 640, height: 480, capture_id: 9 }),
            serde_json::json!({"view":{"op":"annotationlive","width":640,"height":480,"captureId":9}})
        );
        let overlay = |pins, hits| BrowserViewOp::AnnotationOverlay { pins, hits, active: true };
        assert_eq!(encode(overlay(&[], &[])), serde_json::json!({"view":{"op":"annotationoverlay","pins":[],"hits":[],"active":true}}));
        for (pins, hits) in [(&[2, 1][..], &[3, 4][..]), (&[1][..], &[][..]), (&[1][..], &[0][..])] {
            assert!(super::super::encode_view(overlay(pins, hits)).is_err());
        }
    }

    #[tokio::test]
    async fn metadata_only_annotation_frame_is_cef_private() {
        let raw = br#"{"view":{"target":"cef-page","url":"https://example.test/","title":"Page","width":640,"height":480,"jpeg":"","tabs":[],"captureId":4,"annotation_revision":3}}"#;
        let (control, worker) = browser_control();
        assert!(relay_browser_output(raw, &worker.frames, &worker.pointer_events, true, true, false).is_err());
        let (tx, _) = mpsc::channel(1);
        let output = [raw.as_slice(), b"\n"].concat();
        read_worker(&output[..], &tx, &worker.frames, &worker.pointer_events).await.unwrap();
        let update = control.frames.borrow();
        let frame = update.frame.as_ref().unwrap();
        assert!(frame.jpeg.is_empty());
        assert_eq!((frame.capture_id, frame.annotation_revision), (Some(4), Some(3)));
    }

    #[tokio::test]
    async fn output_relay_keeps_browser_events_separate_from_cdp() {
        let (control, worker) = browser_control();
        let mut pointers = control.pointer_events();
        let (tx, mut rx) = mpsc::channel(1);
        let output = b"{\"pointer\":{\"grant\":\"grant\"}}\n{\"annotation\":{\"id\":2,\"revision\":3,\"reflow\":[[10,20,30,40],null]}}\n{\"cef\":{\"id\":1,\"method\":\"Page.getFrameTree\",\"params\":{}}}\n";
        read_worker(&output[..], &tx, &worker.frames, &worker.pointer_events)
            .await
            .unwrap();
        assert!(matches!(
            pointers.try_recv().unwrap(),
            super::super::BrowserPointerEvent::Revoked(_)
        ));
        assert!(matches!(
            pointers.try_recv().unwrap(),
            super::super::BrowserPointerEvent::Annotation(reply)
                if reply.reflow.as_deref() == Some(&[Some([10, 20, 30, 40]), None][..])
        ));
        assert_eq!(
            rx.try_recv().unwrap().as_slice(),
            br#"{"id":1,"method":"Page.getFrameTree","params":{}}"#
        );
    }
}
