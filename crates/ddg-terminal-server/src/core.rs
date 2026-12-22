//! Core runtime: adopts/spawns the Holder, maintains per-PTY Ghostty VT 1.0.1
//! state, enforces single-controller leases, fans out credit-controlled viewer
//! streams, and broadcasts lifecycle/metadata events.

#[cfg(all(test, unix))]
pub(crate) mod tests;

#[cfg(all(test, unix))]
mod core_activity_and_lifecycle {
    use super::*;
    use ddg_agents_proto::terminal::{AgentState, BlockedKind};

    fn recovered_core(features: Vec<String>, tail: &[u8]) -> (Arc<Core>, mpsc::Receiver<Vec<u8>>) {
        let (mut core, mut holder) = LocalStream::pair().unwrap();
        let welcome = hproto::HolderWelcome {
            version: 1,
            instance: "test".into(),
            pid: 1,
            features,
            ptys: vec![hproto::HeldPty {
                pty_id: 1,
                pid: 100,
                cols: 80,
                rows: 24,
                exit: None,
                raw_offset: 0,
                session_id: "session".into(),
                run_generation: 7,
            }],
        };
        holder
            .write_all(&hproto::encode_json(hproto::WELCOME, 0, &welcome))
            .unwrap();
        holder
            .write_all(&hproto::encode_frame(hproto::TAIL, 1, tail))
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let core = Core::from_holder(
            ServerIdentity {
                server_id: "test".into(),
                boot_generation: 1,
                core_generation: 1,
            },
            tx,
            &mut core,
        )
        .unwrap();
        holder.set_nonblocking(true).unwrap();
        assert_eq!(
            hproto::read_frame(&mut holder).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        (Arc::new(core), rx)
    }

    #[test]
    fn status_transitions_and_trailing_edge() {
        let now = Instant::now();
        let (core, _) = recovered_core(vec![], b"");
        let conn = Arc::new(Conn::new(1));
        let channel = core.subscribe(&conn).channel.unwrap();
        conn.with_outbox(|out| out.resume(channel));
        let event = || {
            let frame = conn.next_frame().expect("expected event");
            let notice: serde_json::Value = serde_json::from_slice(&frame[9..]).unwrap();
            serde_json::from_value::<PtyEvent>(notice["params"]["event"].clone()).unwrap()
        };
        let status = || match event() {
            PtyEvent::AgentStatusChanged {
                pty_id: 1,
                run_generation: 7,
                status,
                ..
            } => status,
            other => panic!("unexpected event: {other:?}"),
        };
        core.handle_output_at(1, b"\x1b]7501;state=working\x07", now);
        assert_eq!(status().unwrap().state, AgentState::Working);
        for i in 1..=5 {
            let at = now + Duration::from_millis(i * 30);
            core.handle_output_at(
                1,
                format!("\x1b]7501;state=working:progress={i}\x07").as_bytes(),
                at,
            );
            core.flush_status_updates(at);
            assert!(conn.next_frame().is_none());
        }
        let last = now + Duration::from_millis(150);
        core.flush_status_updates(last + Duration::from_millis(199));
        assert!(conn.next_frame().is_none());
        assert_eq!(
            core.list_ptys()[0].agent_status.as_ref().unwrap().progress,
            Some(5)
        );
        core.flush_status_updates(last + Duration::from_millis(200));
        assert_eq!(status().unwrap().progress, Some(5));
        core.flush_status_updates(last + Duration::from_millis(201));
        assert!(conn.next_frame().is_none());

        // A state transition, including a non-winning record, cancels any pending update.
        core.handle_output_at(1, b"\x1b]7501;state=working:progress=6\x07", last);
        assert!(conn.next_frame().is_none());
        core.handle_output_at(1, b"\x1b]7501;state=blocked:kind=permission\x07", last);
        assert_eq!(status().unwrap().kind, Some(BlockedKind::Permission));
        for frame in [
            b"\x1b]7501;state=blocked:kind=question\x07".as_slice(),
            b"\x1b]7501;id=sub:state=working\x07",
            b"\x1b]7501;id=sub:state=done\x07",
            b"\x1b]7501;id=sub:state=clear\x07",
        ] {
            core.handle_output_at(1, frame, last);
            assert_eq!(status().unwrap().kind, Some(BlockedKind::Question));
        }
        core.handle_output_at(1, b"\x1b]7501;state=clear\x07", last);
        assert!(status().is_none());
        core.flush_status_updates(last + Duration::from_secs(1));
        assert!(conn.next_frame().is_none());
    }

    #[test]
    fn replay_fifo_and_poll_negotiation() {
        let tail = b"old\x1b[6n\x1b]7501;?\x07\x1b]7501;state=blocked:kind=auth\x07";
        for features in [vec![], vec!["fg_pgrp_v1".into()]] {
            let supported = !features.is_empty();
            let (core, holder) = recovered_core(features, tail);
            assert_eq!(
                core.list_ptys()[0].agent_status.as_ref().unwrap().kind,
                Some(BlockedKind::Auth)
            );
            core.query_foreground();
            assert_eq!(
                holder.try_recv().ok(),
                supported.then(|| hproto::encode_frame(hproto::QUERY_FG_PGRP, 0, &[]))
            );
            core.handle_output(1, b"\x1b[6n\x1b]7501;?\x07x\x1b[6n");
            let bytes = holder.try_recv().unwrap();
            assert_eq!(
                hproto::read_frame(&mut bytes.as_slice()).unwrap().unwrap(),
                (
                    hproto::INPUT,
                    1,
                    b"\x1b[1;4R\x1b]7501;?\x1b\\\x1b[1;5R".to_vec()
                )
            );
            core.handle_exited(
                1,
                hproto::HolderExit {
                    code: Some(0),
                    signal: None,
                },
            );
            assert_eq!(
                holder.try_recv().unwrap(),
                hproto::encode_frame(hproto::RELEASE, 1, &[])
            );
            core.query_foreground();
            assert!(holder.try_recv().is_err());
        }
    }

    #[test]
    fn foreground_cache_refreshes_and_clears_stale_hints() {
        let (core, _) = recovered_core(vec!["fg_pgrp_v1".into()], b"");
        let now = Instant::now();
        let hint = |pid, comm: &str, script: Option<&str>| ForegroundHint {
            pid,
            comm: comm.into(),
            script_hint: script.map(str::to_owned),
        };
        let inspect = |pgrp, at, found: Option<ForegroundHint>| {
            core.handle_foreground(
                0,
                hproto::HolderFgPgrpBatch {
                    entries: vec![hproto::HolderFgPgrp {
                        pty_id: 1,
                        pgrp: Some(pgrp),
                    }],
                },
                at,
                |pgid, pid| {
                    assert_eq!((pgid, pid), (pgrp, 100));
                    found.clone()
                },
            );
            assert_eq!(core.list_ptys()[0].foreground, found);
        };
        inspect(100, now, Some(hint(100, "sh", None)));
        core.handle_foreground(
            0,
            hproto::HolderFgPgrpBatch {
                entries: vec![hproto::HolderFgPgrp {
                    pty_id: 1,
                    pgrp: Some(100),
                }],
            },
            now + FOREGROUND_INTERVAL,
            |_, _| panic!("fresh hint; do not inspect"),
        );
        assert_eq!(core.list_ptys()[0].foreground, Some(hint(100, "sh", None)));
        inspect(
            101,
            now + FOREGROUND_INTERVAL,
            Some(hint(101, "node", Some("first.js"))),
        );
        let expired = now + FOREGROUND_INTERVAL + FOREGROUND_TTL;
        inspect(101, expired, Some(hint(101, "node", Some("second.js"))));
        inspect(101, expired + FOREGROUND_TTL, None); // failed validation / vanished PID
        inspect(101, expired + FOREGROUND_TTL, Some(hint(101, "sh", None))); // no negative cache
        core.handle_foreground(
            0,
            hproto::HolderFgPgrpBatch { entries: vec![] },
            expired + FOREGROUND_TTL,
            |_, _| panic!("no foreground group"),
        );
        assert_eq!(core.list_ptys()[0].foreground, None);
        inspect(101, expired + FOREGROUND_TTL, Some(hint(101, "zsh", None)));
        core.handle_exited(
            1,
            hproto::HolderExit {
                code: Some(0),
                signal: None,
            },
        );
        core.handle_foreground(
            0,
            hproto::HolderFgPgrpBatch {
                entries: vec![hproto::HolderFgPgrp {
                    pty_id: 1,
                    pgrp: Some(101),
                }],
            },
            expired + FOREGROUND_TTL,
            |_, _| panic!("late reply for exited PTY"),
        );
        assert!(core.list_ptys().is_empty());
    }

    #[test]
    fn equivalent_osc_cwd_does_not_emit_a_second_event() {
        let (core, _) = recovered_core(vec![], b"");
        let conn = Arc::new(Conn::new(1));
        let channel = core.subscribe(&conn).channel.unwrap();
        conn.with_outbox(|out| out.resume(channel));
        core.handle_output(1, b"\x1b]7;file://localhost/tmp/my%20project\x07");
        let frame = conn.next_frame().unwrap();
        let note: serde_json::Value = serde_json::from_slice(&frame[9..]).unwrap();
        assert!(matches!(
            serde_json::from_value::<PtyEvent>(note["params"]["event"].clone()).unwrap(),
            PtyEvent::CwdChanged { cwd, .. } if cwd == "/tmp/my project"
        ));
        core.handle_output(1, b"\x1b]7;file://localhost/tmp/%6dy%20project\x07");
        assert!(conn.next_frame().is_none());
    }

    #[tokio::test]
    async fn ut_04_old_holder_rejects_only_no_session_bridge() {
        let (core, holder) = recovered_core(vec!["fg_pgrp_v1".into()], b"");
        assert!(!core.supports_no_session_bridge());
        let legacy = json!({"session_id": "new-session", "cols": 80, "rows": 24});
        let mut restricted = legacy.clone();
        restricted["auth_policy"] = json!("no_session_bridge");

        let err = core
            .spawn_pty(serde_json::from_value(restricted).unwrap())
            .await
            .unwrap_err();
        assert_eq!(
            err.data.code.as_deref(),
            Some("terminal_server_upgrade_required")
        );
        assert!(holder.try_recv().is_err());
        assert!(core.lock().pending_spawns.is_empty());

        let (result, ()) = tokio::join!(
            core.spawn_pty(serde_json::from_value(legacy).unwrap()),
            async {
                let frame = holder.try_recv().unwrap();
                let (kind, id, payload) =
                    hproto::read_frame(&mut frame.as_slice()).unwrap().unwrap();
                assert_eq!((kind, id), (hproto::SPAWN, 2));
                let wire: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                assert!(!wire.as_object().unwrap().contains_key("auth_policy"));
                core.handle_spawned(
                    id,
                    hproto::HolderSpawned {
                        session_id: "new-session".into(),
                        run_generation: 0,
                        pid: 101,
                    },
                );
            },
        );
        assert_eq!(result.unwrap().pid, 101);
    }

    #[tokio::test]
    async fn ut_term_02_negotiation_and_pending_cleanup() {
        use std::task::{Context, Poll, Waker};

        let (old, holder) = recovered_core(vec!["fg_pgrp_v1".into()], b"");
        assert_eq!(old.probe_bins().await, holder::unknown_bins());
        assert!(holder.try_recv().is_err());

        let (core, holder) = recovered_core(vec![hproto::FEATURE_PROBE_BINS_V1.into()], b"");
        let mut cx = Context::from_waker(Waker::noop());
        let mut cancelled = Box::pin(core.probe_bins());
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        let frame = holder.try_recv().unwrap();
        let (kind, stale, _) = hproto::read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(kind, hproto::QUERY_BINS);
        assert_eq!(core.probe_bins().await, holder::unknown_bins());
        assert!(holder.try_recv().is_err());
        drop(cancelled);
        assert!(core.lock().pending_probe.is_none());

        let mut timed = Box::pin(core.probe_bins());
        assert!(timed.as_mut().poll(&mut cx).is_pending());
        let frame = holder.try_recv().unwrap();
        let (_, current, _) = hproto::read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_ne!(stale, current);
        core.handle_holder_frame(
            hproto::BINS_RESULT,
            stale,
            serde_json::to_vec(&holder::unknown_bins()).unwrap(),
        );
        assert!(matches!(timed.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(timed.await, holder::unknown_bins());
        assert!(core.lock().pending_probe.is_none());

        let mut disconnected = Box::pin(core.probe_bins());
        assert!(disconnected.as_mut().poll(&mut cx).is_pending());
        let (stream, peer) = LocalStream::pair().unwrap();
        drop(peer);
        core.clone().read_holder_loop(stream);
        assert!(core.lock().pending_probe.is_none());
        assert_eq!(disconnected.await, holder::unknown_bins());
        holder.try_recv().unwrap();
        assert_eq!(core.probe_bins().await, holder::unknown_bins());
        assert!(holder.try_recv().is_err());
    }

    #[tokio::test]
    async fn goodbye_waits_for_bye() {
        use std::task::{Context, Poll, Waker};
        let (core, holder) = recovered_core(vec![], b"");
        let mut wait = std::pin::pin!(core.goodbye_detach());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        let bytes = holder.try_recv().unwrap();
        let (kind, pty_id, payload) = hproto::read_frame(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!((kind, pty_id), (hproto::GOODBYE, 0));
        assert_eq!(
            hproto::parse_json::<hproto::HolderGoodbye>(&payload).unwrap(),
            hproto::HolderGoodbye::Detach
        );
        core.handle_holder_frame(hproto::BYE, 0, vec![]);
        assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }
}

use crate::control::{ControlState, LeaseFence};
use crate::{guarded_input, holder};
use crate::outbox::Conn;
use crate::paths::{self, Paths};
use crate::proc_info;
use ddg_agents_os::ipc::{LocalStream, connect};
use ddg_agents_proto::holder as hproto;
use ddg_agents_proto::id::decode_base64_bounded;
use ddg_agents_proto::rpc::{ErrorKind, Notification, RpcError};
use ddg_agents_proto::terminal::{
    AgentStatus, CloseReason, ControlMode, ForegroundHint, PtyAttachParams, PtyAttachResult,
    PtyClaimControlParams, PtyClaimControlResult, PtyEvent, PtyInfo, PtyKillParams, PtyKillResult,
    PtyLeaseFenceAcquireParams, PtyLeaseFenceAcquireResult, PtyLeaseFenceCommitAndReleaseParams,
    PtyLeaseFenceCommitAndReleaseResult, PtyProbeBinsResult, PtyReleaseControlParams,
    PtyReleaseControlResult, PtySpawnParams, PtySpawnResult, PtySubscribeResult,
    SessionReadScreenParams, SessionReadScreenResult, SessionWriteInputParams,
    SessionWriteInputResult, SpawnAuthPolicy,
};
use ddg_agents_vt::{Relay, Vt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, oneshot};

const MAX_INPUT_BYTES: usize = 65_536;
const STATUS_DELAY: Duration = Duration::from_millis(200);
const FOREGROUND_INTERVAL: Duration = Duration::from_secs(1);
const FOREGROUND_TTL: Duration = Duration::from_millis(1500);
const DETACH_TIMEOUT: Duration = Duration::from_millis(200);
#[cfg(unix)]
const KILL_HANGUP_GRACE: Duration = Duration::from_millis(150);
#[cfg(unix)]
const KILL_TERM_GRACE: Duration = Duration::from_millis(650);
#[cfg(not(unix))]
const KILL_TERM_GRACE: Duration = Duration::from_millis(800);
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct StatusCoalescer {
    deadline: Option<Instant>,
}

impl StatusCoalescer {
    /// Returns true for a change that must be published without waiting.
    fn update(
        &mut self,
        old: Option<&AgentStatus>,
        new: Option<&AgentStatus>,
        now: Instant,
    ) -> bool {
        let (old, new) = match (old, new) {
            (Some(old), Some(new)) => (old, new),
            (None, None) => return false,
            _ => {
                self.deadline = None;
                return true;
            }
        };
        let mut immediate = (old.state, old.kind, &old.app) != (new.state, new.kind, &new.app)
            || old.records.len() != new.records.len();
        let mut changed =
            (old.progress, &old.msg, &old.title) != (new.progress, &new.msg, &new.title);
        // The relay can move a refreshed record to the end. Compare records by ID, not position.
        for record in &new.records {
            let Some(before) = old.records.iter().find(|r| r.id == record.id) else {
                immediate = true;
                break;
            };
            immediate |= (before.state, before.kind, &before.app)
                != (record.state, record.kind, &record.app);
            changed |= (before.progress, &before.msg, &before.title)
                != (record.progress, &record.msg, &record.title);
        }
        if immediate {
            self.deadline = None;
        } else if changed {
            self.deadline = Some(now + STATUS_DELAY);
        }
        immediate
    }

    fn take_due(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|at| at <= now) {
            self.deadline = None;
            true
        } else {
            false
        }
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerIdentity {
    pub server_id: String,
    pub boot_generation: u64,
    // Holder generation survives adoption; connection/fence IDs must not.
    #[serde(default)]
    core_generation: u32,
}

struct Viewer {
    conn: Arc<Conn>,
    channel: u32,
    granted_epoch: Option<u64>,
}

struct LivePty {
    pty_id: u32,
    session_id: String,
    run_generation: u64,
    pid: u32,
    cols: u16,
    rows: u16,
    cwd: Option<String>,
    title: String,
    vt: Vt,
    relay: Relay,
    agent_status: Option<AgentStatus>,
    foreground: Option<ForegroundHint>,
    foreground_sampled_at: Option<Instant>,
    status_coalescer: StatusCoalescer,
    control: ControlState,
    initial_viewport_fitted: bool,
    viewers: Vec<Viewer>,
}

impl LivePty {
    fn info(&self) -> PtyInfo {
        PtyInfo {
            pty_id: self.pty_id,
            session_id: self.session_id.clone(),
            run_generation: self.run_generation,
            pid: self.pid,
            cols: self.cols,
            rows: self.rows,
            awaiting_initial_fit: !self.initial_viewport_fitted,
            cwd: self.cwd.clone(),
            title: self.title.clone(),
            controller: self.control.current(),
            agent_status: self.agent_status.clone(),
            foreground: self.foreground.clone(),
        }
    }

    fn agent_status_event(&self) -> PtyEvent {
        PtyEvent::AgentStatusChanged {
            pty_id: self.pty_id,
            session_id: self.session_id.clone(),
            run_generation: self.run_generation,
            status: self.agent_status.clone(),
        }
    }

    fn control_event(&self) -> PtyEvent {
        PtyEvent::ControlChanged {
            pty_id: self.pty_id,
            session_id: self.session_id.clone(),
            run_generation: self.run_generation,
            controller: self.control.current(),
        }
    }

    fn resize_event(&self) -> PtyEvent {
        PtyEvent::Resized {
            pty_id: self.pty_id,
            session_id: self.session_id.clone(),
            run_generation: self.run_generation,
            cols: self.cols,
            rows: self.rows,
        }
    }
}

struct PendingSpawn {
    session_id: String,
    cols: u16,
    rows: u16,
    default_size: bool,
    vt: Vt,
    reply: oneshot::Sender<Result<u32, String>>,
}

struct EventSub {
    conn: Arc<Conn>,
    channel: u32,
}

struct CoreState {
    next_pty_id: u32,
    ptys: HashMap<u32, LivePty>,
    // A superseded or stopping PTY can remain live until Holder reaps it.
    current_ptys: HashMap<String, u32>,
    pending_spawns: HashMap<u32, PendingSpawn>,
    probe_bins_supported: bool,
    no_session_bridge_supported: bool,
    next_probe_id: u32,
    pending_probe: Option<(u32, oneshot::Sender<PtyProbeBinsResult>)>,
    pending_kills: HashMap<u32, Vec<oneshot::Sender<hproto::HolderExit>>>,
    guarded_input_supported: bool,
    pending_guarded_input: HashMap<u32, (u64, oneshot::Sender<guarded_input::Outcome>)>,
    event_seq: u64,
    event_subs: Vec<EventSub>,
}

pub struct Core {
    pub identity: ServerIdentity,
    holder_tx: Mutex<Sender<Vec<u8>>>,
    holder_fg_pgrp: bool,
    pub holder_instance: String,
    holder_bye: Notify,
    foreground_active_changed: Notify,
    status_pending: Notify,
    state: Mutex<CoreState>,
    next_scoped_id: AtomicU64,
    #[cfg(test)]
    fence_clock: Mutex<Option<Instant>>,
    pub stop: Notify,
    pub stopping: AtomicBool,
}

struct PendingProbe<'a> {
    core: &'a Core,
    id: u32,
}

impl Drop for PendingProbe<'_> {
    fn drop(&mut self) {
        self.core.take_pending_probe(self.id);
    }
}

impl Core {
    pub fn start(paths: Paths, bin_path: &std::path::Path) -> io::Result<Arc<Self>> {
        paths.create_dirs()?;
        let (mut stream, adopted) = connect_or_spawn_holder(&paths, bin_path)?;
        let identity = load_or_bump_identity(&paths, adopted)?;

        // Handshake with Holder and adopt any surviving PTYs + 1 MiB tails.
        let hello = hproto::encode_json(
            hproto::HELLO,
            0,
            &hproto::HolderHello {
                version: hproto::HOLDER_PROTO_VERSION,
            },
        );
        stream.write_all(&hello)?;
        let (holder_tx, holder_rx) = mpsc::channel::<Vec<u8>>();
        let core = Arc::new(Self::from_holder(identity, holder_tx, &mut stream)?);

        let mut writer_stream = stream.try_clone()?;
        std::thread::Builder::new()
            .name("core-holder-writer".into())
            .spawn(move || {
                for frame in holder_rx {
                    if writer_stream.write_all(&frame).is_err() {
                        break;
                    }
                }
            })?;

        let reader_core = core.clone();
        std::thread::Builder::new()
            .name("core-holder-reader".into())
            .spawn(move || reader_core.read_holder_loop(stream))?;

        Ok(core)
    }

    fn from_holder(
        identity: ServerIdentity,
        holder_tx: Sender<Vec<u8>>,
        stream: &mut LocalStream,
    ) -> io::Result<Self> {
        let (ptys, next_pty_id, welcome) = recover_holder(stream)?;
        let supports = |name| welcome.features.iter().any(|feature| feature == name);
        let fg_pgrp = supports("fg_pgrp_v1");
        let probe_bins = supports(hproto::FEATURE_PROBE_BINS_V1);
        let no_session_bridge = supports(hproto::FEATURE_NO_SESSION_BRIDGE_V1);
        let guarded_input = supports(guarded_input::FEATURE);
        let core = Self::new(
            identity,
            holder_tx,
            ptys,
            next_pty_id,
            fg_pgrp,
            welcome.instance,
        );
        {
            let mut st = core.lock();
            st.probe_bins_supported = probe_bins;
            st.no_session_bridge_supported = no_session_bridge;
            st.guarded_input_supported = guarded_input;
        }
        Ok(core)
    }

    fn new(
        identity: ServerIdentity,
        holder_tx: Sender<Vec<u8>>,
        ptys: HashMap<u32, LivePty>,
        next_pty_id: u32,
        holder_fg_pgrp: bool,
        holder_instance: String,
    ) -> Self {
        let mut current_ptys = HashMap::new();
        for pty in ptys.values().filter(|pty| !pty.session_id.is_empty()) {
            let id = current_ptys
                .entry(pty.session_id.clone())
                .or_insert(pty.pty_id);
            *id = (*id).max(pty.pty_id);
        }
        let first_id = (u64::from(identity.core_generation) << 32) | 1;
        Self {
            identity,
            holder_tx: Mutex::new(holder_tx),
            holder_fg_pgrp,
            holder_instance,
            holder_bye: Notify::new(),
            foreground_active_changed: Notify::new(),
            status_pending: Notify::new(),
            state: Mutex::new(CoreState {
                next_pty_id,
                ptys,
                current_ptys,
                pending_spawns: HashMap::new(),
                probe_bins_supported: false,
                no_session_bridge_supported: false,
                guarded_input_supported: false,
                pending_guarded_input: HashMap::new(),
                next_probe_id: 1,
                pending_probe: None,
                pending_kills: HashMap::new(),
                event_seq: 0,
                event_subs: Vec::new(),
            }),
            next_scoped_id: AtomicU64::new(first_id),
            #[cfg(test)]
            fence_clock: Mutex::new(None),
            stop: Notify::new(),
            stopping: AtomicBool::new(false),
        }
    }

    pub fn supports_no_session_bridge(&self) -> bool {
        self.lock().no_session_bridge_supported
    }

    pub fn supports_guarded_input(&self) -> bool {
        self.lock().guarded_input_supported
    }

    pub fn next_scoped_id(&self) -> io::Result<u64> {
        self.next_scoped_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                // Never wrap the low 32-bit counter into another Core's namespace.
                ((id as u32) < u32::MAX).then(|| id + 1)
            })
            .map_err(|_| io::Error::other("Core ID namespace exhausted"))
    }

    fn fence_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = *self.fence_clock.lock().unwrap() {
            return now;
        }
        Instant::now()
    }

    fn lock(&self) -> MutexGuard<'_, CoreState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn send_holder(&self, frame: Vec<u8>) -> bool {
        let tx = self.holder_tx.lock().unwrap_or_else(|p| p.into_inner());
        tx.send(frame).is_ok()
    }

    fn read_holder_loop(self: Arc<Self>, mut stream: LocalStream) {
        while let Ok(Some((kind, pty_id, payload))) = hproto::read_frame(&mut stream) {
            self.handle_holder_frame(kind, pty_id, payload);
        }
        self.handle_holder_disconnect();
    }

    fn handle_holder_disconnect(&self) {
        {
            let mut st = self.lock();
            self.stopping.store(true, Ordering::Release);
            st.probe_bins_supported = false;
            st.no_session_bridge_supported = false;
            st.pending_probe = None;
            st.pending_kills.clear();
            st.guarded_input_supported = false;
            st.pending_guarded_input.clear();
        }
        // Holder exited or handed ownership to a newer Core: shut down cleanly.
        self.stop.notify_one();
    }

    fn handle_holder_frame(&self, kind: u8, pty_id: u32, payload: Vec<u8>) {
        match kind {
            hproto::SPAWNED => {
                if let Ok(msg) = hproto::parse_json(&payload) {
                    self.handle_spawned(pty_id, msg);
                }
            }
            hproto::SPAWN_FAILED => {
                if let Ok(msg) = hproto::parse_json::<hproto::HolderSpawnFailed>(&payload)
                    && let Some(waiter) = self.lock().pending_spawns.remove(&pty_id)
                {
                    let _ = waiter.reply.send(Err(msg.error));
                }
            }
            hproto::OUTPUT => {
                self.handle_output(pty_id, &payload);
            }
            hproto::EXITED => {
                if let Ok(exit) = hproto::parse_json::<hproto::HolderExit>(&payload) {
                    self.handle_exited(pty_id, exit);
                }
            }
            hproto::FG_PGRP if self.holder_fg_pgrp => {
                if let Ok(batch) = hproto::parse_json(&payload) {
                    self.handle_foreground(
                        pty_id,
                        batch,
                        Instant::now(),
                        proc_info::inspect_foreground,
                    );
                }
            }
            hproto::BINS_RESULT => {
                if let Some(reply) = self.take_pending_probe(pty_id)
                    && let Ok(result) = hproto::parse_json(&payload)
                {
                    let _ = reply.send(result);
                }
            }
            guarded_input::RESULT => {
                if let Ok(result) = hproto::parse_json::<guarded_input::Result>(&payload) {
                    let mut st = self.lock();
                    if st.pending_guarded_input.get(&pty_id).is_some_and(|(id, _)| *id == result.id)
                        && let Some((_, reply)) = st.pending_guarded_input.remove(&pty_id)
                    {
                        let _ = reply.send(result.outcome);
                    }
                }
            }
            hproto::BYE => self.holder_bye.notify_one(),
            _ => {}
        }
    }

    fn take_pending_probe(&self, id: u32) -> Option<oneshot::Sender<PtyProbeBinsResult>> {
        let mut st = self.lock();
        if st
            .pending_probe
            .as_ref()
            .is_some_and(|(pending, _)| *pending == id)
        {
            st.pending_probe.take().map(|(_, reply)| reply)
        } else {
            None
        }
    }

    pub async fn probe_bins(&self) -> PtyProbeBinsResult {
        let (pending, reply) = {
            let mut st = self.lock();
            if !st.probe_bins_supported || st.pending_probe.is_some() {
                return holder::unknown_bins();
            }
            let id = st.next_probe_id;
            // A timed-out Holder reply may still arrive; do not reuse IDs on this connection.
            let Some(next_id) = id.checked_add(1) else {
                return holder::unknown_bins();
            };
            st.next_probe_id = next_id;
            let (tx, rx) = oneshot::channel();
            st.pending_probe = Some((id, tx));
            (PendingProbe { core: self, id }, rx)
        };
        let frame =
            hproto::encode_json(hproto::QUERY_BINS, pending.id, &hproto::HolderProbeBins {});
        if self.send_holder(frame)
            && let Ok(Ok(result)) = tokio::time::timeout(Duration::from_secs(3), reply).await
        {
            return result;
        }
        holder::unknown_bins()
    }

    pub async fn poll_foreground(&self) {
        if !self.holder_fg_pgrp {
            return;
        }
        loop {
            let has_live = !self.lock().ptys.is_empty();
            if has_live {
                tokio::select! {
                    _ = self.foreground_active_changed.notified() => {},
                    _ = tokio::time::sleep(FOREGROUND_INTERVAL) => self.query_foreground(),
                }
            } else {
                self.foreground_active_changed.notified().await;
            }
        }
    }

    fn query_foreground(&self) {
        if self.holder_fg_pgrp && !self.lock().ptys.is_empty() {
            self.send_holder(hproto::encode_frame(hproto::QUERY_FG_PGRP, 0, &[]));
        }
    }

    fn handle_foreground(
        &self,
        queried_id: u32,
        batch: hproto::HolderFgPgrpBatch,
        now: Instant,
        inspect: impl Fn(u32, u32) -> Option<ForegroundHint>,
    ) {
        let groups: HashMap<_, _> = batch
            .entries
            .into_iter()
            .map(|e| (e.pty_id, e.pgrp))
            .collect();
        let live: Vec<_> = {
            let st = self.lock();
            st.ptys
                .values()
                .filter_map(|pty| {
                    if queried_id != 0 && queried_id != pty.pty_id {
                        return None;
                    }
                    let pgrp = groups.get(&pty.pty_id).copied().flatten();
                    // Display hints only. Reinspect from scratch at expiry, even for a stable pgid:
                    // PID reuse, exec, credentials and interpreter argv can change independently.
                    if pgrp.is_some()
                        && pgrp == pty.foreground.as_ref().map(|hint| hint.pid)
                        && pty
                            .foreground_sampled_at
                            .is_some_and(|at| now - at < FOREGROUND_TTL)
                    {
                        return None;
                    }
                    Some((pty.pty_id, pty.pid, pgrp))
                })
                .collect()
        };
        let updates: Vec<_> = live
            .into_iter()
            .map(|(id, pid, pgrp)| (id, pgrp.and_then(|pgid| inspect(pgid, pid))))
            .collect();
        let mut st = self.lock();
        for (pty_id, foreground) in updates {
            let Some(pty) = st.ptys.get_mut(&pty_id) else {
                continue;
            };
            pty.foreground_sampled_at = foreground.as_ref().map(|_| now);
            if pty.foreground == foreground {
                continue;
            }
            pty.foreground = foreground.clone();
            let event = PtyEvent::ForegroundChanged {
                pty_id,
                session_id: pty.session_id.clone(),
                run_generation: pty.run_generation,
                foreground,
            };
            self.emit_event(&mut st, event);
        }
    }

    fn handle_spawned(&self, pty_id: u32, msg: hproto::HolderSpawned) {
        let mut st = self.lock();
        let Some(pending) = st.pending_spawns.remove(&pty_id) else {
            if !st.ptys.contains_key(&pty_id) {
                self.send_holder(hproto::encode_frame(hproto::RELEASE, pty_id, &[]));
            }
            return;
        };
        // Register before reading the next Holder frame: fast children may already have exited.
        let pty = LivePty {
            pty_id,
            session_id: msg.session_id,
            run_generation: msg.run_generation,
            pid: msg.pid,
            cols: pending.cols,
            rows: pending.rows,
            cwd: None,
            title: String::new(),
            vt: pending.vt,
            relay: Relay::default(),
            agent_status: None,
            foreground: None,
            foreground_sampled_at: None,
            status_coalescer: StatusCoalescer::default(),
            control: ControlState::default(),
            initial_viewport_fitted: !pending.default_size,
            viewers: Vec::new(),
        };
        if !pty.session_id.is_empty()
            && let Some(old) = st.current_ptys.insert(pty.session_id.clone(), pty_id)
        {
            st.ptys
                .get_mut(&old)
                .expect("current PTY exists")
                .control
                .fence = None;
        }
        let info = pty.info();
        let was_empty = st.ptys.is_empty();
        st.ptys.insert(pty_id, pty);
        if was_empty && self.holder_fg_pgrp {
            self.foreground_active_changed.notify_one();
        }
        self.emit_event(&mut st, PtyEvent::Spawned { pty: info });
        let _ = pending.reply.send(Ok(msg.pid));
    }

    fn handle_output(&self, pty_id: u32, bytes: &[u8]) {
        self.handle_output_at(pty_id, bytes, Instant::now());
    }

    fn handle_output_at(&self, pty_id: u32, bytes: &[u8], now: Instant) {
        let mut st = self.lock();
        let reply_kind = if st.guarded_input_supported { guarded_input::VT_REPLY } else { hproto::INPUT };
        let Some(pty) = st.ptys.get_mut(&pty_id) else {
            return;
        };
        let due = pty
            .status_coalescer
            .take_due(now)
            .then(|| pty.agent_status_event());
        let output = pty
            .relay
            .feed_with_events(&mut pty.vt, bytes, unix_now_ms(), false);
        if !output.replies.is_empty() {
            self.send_holder(hproto::encode_frame(reply_kind, pty_id, &output.replies));
        }
        let status_event = if output.status_changed {
            let status = pty.relay.agent_status();
            let immediate = pty
                .status_coalescer
                .update(pty.agent_status.as_ref(), status, now);
            pty.agent_status = status.cloned();
            if pty.status_coalescer.deadline.is_some() {
                self.status_pending.notify_one();
            }
            immediate.then(|| pty.agent_status_event())
        } else {
            None
        };
        let viewer_bytes = output.viewer_bytes;

        let new_cwd = pty.vt.pwd();
        let cwd_changed = if new_cwd != pty.cwd {
            pty.cwd = new_cwd.clone();
            new_cwd
        } else {
            None
        };
        let new_title = pty.vt.title();
        let title_changed = if new_title != pty.title {
            pty.title = new_title.clone();
            Some(new_title)
        } else {
            None
        };

        let mut behind = Vec::new();
        if !viewer_bytes.is_empty() {
            for (idx, viewer) in pty.viewers.iter().enumerate() {
                let ok = viewer
                    .conn
                    .with_outbox(|out| out.data(viewer.channel, &viewer_bytes));
                if !ok {
                    behind.push(idx);
                }
            }
        }
        let resynced = !behind.is_empty();
        if resynced {
            let paint = pty.vt.paint(0);
            for idx in behind {
                let viewer = &pty.viewers[idx];
                viewer.conn.with_outbox(|out| {
                    let _ = out.data(viewer.channel, &paint);
                });
            }
        }

        let run_generation = pty.run_generation;
        let events = [
            due,
            status_event,
            cwd_changed.map(|cwd| PtyEvent::CwdChanged {
                pty_id,
                session_id: pty.session_id.clone(),
                run_generation,
                cwd,
            }),
            title_changed.map(|title| PtyEvent::TitleChanged {
                pty_id,
                session_id: pty.session_id.clone(),
                run_generation,
                title,
            }),
            resynced.then(|| PtyEvent::Resynced {
                pty_id,
                session_id: pty.session_id.clone(),
                run_generation,
            }),
        ];
        for event in events.into_iter().flatten() {
            self.emit_event(&mut st, event);
        }
    }

    fn flush_status_updates(&self, now: Instant) -> Option<Instant> {
        let mut st = self.lock();
        let mut due = Vec::new();
        for pty in st.ptys.values_mut() {
            if pty.status_coalescer.take_due(now) {
                due.push(pty.agent_status_event());
            }
        }
        for event in due {
            self.emit_event(&mut st, event);
        }
        st.ptys
            .values()
            .filter_map(|pty| pty.status_coalescer.deadline)
            .min()
    }

    pub async fn publish_status_updates(&self) {
        loop {
            if let Some(at) = self.flush_status_updates(Instant::now()) {
                tokio::select! {
                    _ = tokio::time::sleep_until(at.into()) => {}
                    _ = self.status_pending.notified() => {}
                }
            } else {
                self.status_pending.notified().await;
            }
        }
    }

    fn handle_exited(&self, pty_id: u32, exit: hproto::HolderExit) {
        let mut st = self.lock();
        if let Some(pty) = st.ptys.remove(&pty_id) {
            if st.ptys.is_empty() && self.holder_fg_pgrp {
                self.foreground_active_changed.notify_one();
            }
            let reason = CloseReason::Exited {
                exit_code: exit.code,
                signal: exit.signal,
            };
            if st.current_ptys.get(&pty.session_id) == Some(&pty_id) {
                st.current_ptys.remove(&pty.session_id);
            }
            let reason = serde_json::to_vec(&reason).expect("serializable");
            for viewer in pty.viewers {
                viewer
                    .conn
                    .with_outbox(|out| out.finish(viewer.channel, &reason));
            }
            self.emit_event(
                &mut st,
                PtyEvent::Exited {
                    pty_id,
                    session_id: pty.session_id,
                    run_generation: pty.run_generation,
                    exit_code: exit.code,
                    signal: exit.signal,
                },
            );
        }
        if let Some(waiters) = st.pending_kills.remove(&pty_id) {
            for w in waiters {
                let _ = w.send(exit);
            }
        }
        self.send_holder(hproto::encode_frame(hproto::RELEASE, pty_id, &[]));
    }

    fn emit_event(&self, st: &mut CoreState, event: PtyEvent) {
        st.event_seq += 1;
        let seq = st.event_seq;
        let payload = json!({
            "seq": seq,
            "event": event,
        });
        let line = format!(
            "{}\n",
            serde_json::to_string(&Notification::new("pty.event", payload)).expect("serializable")
        );
        let bytes = line.as_bytes();
        let mut missed = Vec::new();
        for (idx, sub) in st.event_subs.iter().enumerate() {
            let ok = sub
                .conn
                .with_outbox(|out| out.data_lines(sub.channel, bytes));
            if !ok {
                missed.push(idx);
            }
        }
        if !missed.is_empty() {
            let snapshot: Vec<PtyInfo> = st.ptys.values().map(LivePty::info).collect();
            let missed_line = format!(
                "{}\n",
                serde_json::to_string(&Notification::new(
                    "pty.missed",
                    json!({ "seq": seq, "ptys": snapshot }),
                ))
                .expect("serializable")
            );
            for idx in missed {
                let sub = &st.event_subs[idx];
                sub.conn.with_outbox(|out| {
                    let _ = out.data(sub.channel, missed_line.as_bytes());
                });
            }
        }
    }

    pub async fn spawn_pty(&self, params: PtySpawnParams) -> Result<PtySpawnResult, RpcError> {
        let cols = params.cols.clamp(1, 500);
        let rows = params.rows.clamp(1, 300);
        let (pty_id, rx) = {
            let mut st = self.lock();
            if st.current_ptys.get(&params.session_id).is_some_and(|id| st.pending_guarded_input.contains_key(id)) {
                return Err(RpcError::control_denied("guarded input is in flight"));
            }
            if params.auth_policy == SpawnAuthPolicy::NoSessionBridge
                && !st.no_session_bridge_supported
            {
                return Err(RpcError::with_code(
                    ErrorKind::Unavailable,
                    "terminal_server_upgrade_required",
                    "Holder does not support spawning a PTY without the session bridge",
                    None,
                ));
            }
            let vt =
                Vt::new(cols, rows).map_err(|e| RpcError::new(ErrorKind::Internal, e, None))?;
            let id = st.next_pty_id;
            st.next_pty_id += 1;
            let (reply, rx) = oneshot::channel();
            st.pending_spawns.insert(
                id,
                PendingSpawn {
                    session_id: params.session_id.clone(),
                    cols,
                    rows,
                    default_size: params.default_size,
                    vt,
                    reply,
                },
            );
            let spec = hproto::HolderSpawn {
                session_id: params.session_id,
                run_generation: params.run_generation,
                argv: params.argv.unwrap_or_default(),
                env: params.env.unwrap_or_default(),
                cwd: params.cwd.unwrap_or_default(),
                cols,
                rows,
                auth_policy: params.auth_policy,
            };
            if !self.send_holder(hproto::encode_json(hproto::SPAWN, id, &spec)) {
                st.pending_spawns.remove(&id);
                return Err(RpcError::new(
                    ErrorKind::Unavailable,
                    "holder disconnected during spawn",
                    None,
                ));
            }
            (id, rx)
        };

        let pid = match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(Ok(pid))) => pid,
            Ok(Ok(Err(err))) => return Err(RpcError::new(ErrorKind::Unavailable, err, None)),
            Ok(Err(_)) => {
                return Err(RpcError::new(
                    ErrorKind::Unavailable,
                    "holder disconnected during spawn",
                    None,
                ));
            }
            Err(_) => {
                self.lock().pending_spawns.remove(&pty_id);
                return Err(RpcError::new(
                    ErrorKind::Unavailable,
                    "timed out waiting for holder to spawn PTY",
                    None,
                ));
            }
        };
        Ok(PtySpawnResult { pty_id, pid })
    }

    pub fn read_screen(
        &self,
        params: SessionReadScreenParams,
    ) -> Result<SessionReadScreenResult, RpcError> {
        if !(1..=2000).contains(&params.lines) || !(1..=262_144).contains(&params.max_bytes) {
            return Err(RpcError::invalid_params(
                "lines must be 1..=2000 and max_bytes must be 1..=262144",
            ));
        }
        let (screen, run_generation) = {
            let st = self.lock();
            let pty = session_pty(&st, &params.session_id)?;
            (pty.vt.plain_text(), pty.run_generation)
        };
        let screen = screen.trim_end_matches('\n');
        let start = screen
            .rmatch_indices('\n')
            .nth(params.lines as usize - 1)
            .map_or(0, |(i, _)| i + 1);
        let text = &screen[start..];
        let max = params.max_bytes as usize;
        Ok(SessionReadScreenResult {
            text: text[..text.floor_char_boundary(max)].to_owned(),
            run_generation,
            truncated: text.len() > max,
        })
    }

    pub fn write_input(
        &self,
        params: SessionWriteInputParams,
    ) -> Result<SessionWriteInputResult, RpcError> {
        let bytes = decode_base64_bounded(&params.data_b64, MAX_INPUT_BYTES)
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        if bytes.is_empty() {
            return Err(RpcError::invalid_params("input must not be empty"));
        }
        let mut st = self.lock();
        let pty = session_pty(&st, &params.session_id)?;
        let (pty_id, run_generation) = (pty.pty_id, pty.run_generation);
        if let Some(expected) = params.expect_run_generation
            && expected != run_generation
        {
            return Err(RpcError::generation_mismatch(format!(
                "expected run generation {expected}, found {run_generation}"
            )));
        }
        if !self.send_holder(hproto::encode_frame(hproto::INPUT, pty_id, &bytes)) {
            return Err(RpcError::new(
                ErrorKind::Unavailable,
                "holder disconnected during input",
                None,
            ));
        }
        let byte_len = bytes.len() as u32;
        self.emit_event(
            &mut st,
            PtyEvent::ExternalInput {
                session_id: params.session_id,
                pty_id,
                run_generation,
                byte_len,
                from_session_id: params.from_session_id,
                from_host_id: params.from_host_id,
                is_remote: params.is_remote,
            },
        );
        Ok(SessionWriteInputResult {
            byte_len,
            run_generation,
        })
    }

    pub async fn write_guarded_input(
        &self,
        params: SessionWriteInputParams,
        guard: guarded_input::Guard,
    ) -> Result<SessionWriteInputResult, RpcError> {
        use guarded_input::Outcome;
        let bytes = decode_base64_bounded(&params.data_b64, MAX_INPUT_BYTES)
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        let text = String::from_utf8(bytes).map_err(|_| RpcError::invalid_params("input must be UTF-8"))?;
        if !guarded_input::valid_text(&text) {
            return Err(RpcError::invalid_params("input must be nonempty single-line text"));
        }
        let byte_len = text.len() as u32;
        let (pty_id, run_generation, reply) = {
            let mut st = self.lock();
            if !st.guarded_input_supported {
                return Err(RpcError::permission_denied("Holder cannot guard agent input"));
            }
            let pty = session_pty(&st, &params.session_id)?;
            let (pty_id, run_generation) = (pty.pty_id, pty.run_generation);
            if params.expect_run_generation != Some(run_generation) || guard.pty_id != pty_id {
                return Err(RpcError::generation_mismatch("guarded target run or PTY changed"));
            }
            if pty.control.current().is_some() || st.pending_guarded_input.contains_key(&pty_id)
                || st.pending_spawns.values().any(|spawn| spawn.session_id == params.session_id)
            {
                return Err(RpcError::control_denied("conflicting PTY input"));
            }
            if guard.foreground_pid != pty.pid || !pty.vt.bracketed_paste() {
                return Err(RpcError::permission_denied("cannot verify an interactive agent foreground"));
            }
            let id = self.next_scoped_id().map_err(|_| RpcError::permission_denied("Core ID namespace exhausted"))?;
            let (tx, rx) = oneshot::channel();
            st.pending_guarded_input.insert(pty_id, (id, tx));
            let frame = hproto::encode_json(guarded_input::WRITE, pty_id, &guarded_input::Write {
                id, run_generation, foreground_pid: guard.foreground_pid, text,
            });
            if !self.send_holder(frame) {
                st.pending_guarded_input.remove(&pty_id);
                return Err(RpcError::new(ErrorKind::Unavailable, "Holder disconnected before guarded input", None));
            }
            (pty_id, run_generation, rx)
        };
        match tokio::time::timeout(Duration::from_secs(3), reply).await {
            Ok(Ok(Outcome::Written)) => {},
            Ok(Ok(Outcome::Conflict)) => return Err(RpcError::control_denied("prior input may still be in the editor")),
            Ok(Ok(Outcome::ForegroundChanged)) => return Err(RpcError::permission_denied("verified interactive foreground changed")),
            _ => return Err(RpcError::new(ErrorKind::Unavailable, "agent input delivery uncertain; do not retry automatically", None)),
        }
        self.emit_event(&mut self.lock(), PtyEvent::ExternalInput {
            session_id: params.session_id, pty_id, run_generation, byte_len,
            from_session_id: params.from_session_id, from_host_id: params.from_host_id,
            is_remote: params.is_remote,
        });
        Ok(SessionWriteInputResult { byte_len, run_generation })
    }

    pub fn list_ptys(&self) -> Vec<PtyInfo> {
        let st = self.lock();
        let mut list: Vec<PtyInfo> = st.ptys.values().map(LivePty::info).collect();
        list.sort_by_key(|p| p.pty_id);
        list
    }

    pub fn subscribe(&self, conn: &Arc<Conn>) -> PtySubscribeResult {
        let mut st = self.lock();
        let channel = conn.new_channel();
        conn.with_outbox(|out| out.open_paused(channel));
        let mut ptys: Vec<PtyInfo> = st.ptys.values().map(LivePty::info).collect();
        ptys.sort_by_key(|p| p.pty_id);
        st.event_subs.push(EventSub {
            conn: conn.clone(),
            channel,
        });
        PtySubscribeResult {
            seq: st.event_seq,
            ptys,
            channel: Some(channel),
        }
    }

    pub fn heartbeat_all(&self) {
        let st = self.lock();
        let line = format!(
            "{}\n",
            serde_json::to_string(&Notification::new(
                "pty.heartbeat",
                json!({ "seq": st.event_seq }),
            ))
            .expect("serializable")
        );
        for sub in &st.event_subs {
            sub.conn.with_outbox(|out| {
                if out.queued(sub.channel) == 0 {
                    let _ = out.data(sub.channel, line.as_bytes());
                }
            });
        }
    }

    pub fn attach(
        &self,
        conn: &Arc<Conn>,
        params: PtyAttachParams,
    ) -> Result<PtyAttachResult, RpcError> {
        let mut st = self.lock();
        if params.want_control && st.pending_guarded_input.contains_key(&params.pty_id) {
            return Err(RpcError::control_denied("guarded input is in flight"));
        }
        let pty = st
            .ptys
            .get_mut(&params.pty_id)
            .ok_or_else(|| RpcError::not_found(format!("no live PTY with id {}", params.pty_id)))?;
        ensure_connection_open(conn)?;
        let (mode, control_epoch, control_changed) =
            pty.control.on_attach(conn.id, params.want_control);
        let mut resized = false;
        let has_valid_size = params.cols > 0 && params.rows > 0;
        let can_initial_readonly_fit = mode == ControlMode::Readonly
            && params.fit_initial_readonly
            && pty.control.current().is_none()
            && !pty.initial_viewport_fitted;
        if has_valid_size && (mode == ControlMode::Control || can_initial_readonly_fit) {
            pty.initial_viewport_fitted = true;
            let cols = params.cols.clamp(1, 500);
            let rows = params.rows.clamp(1, 300);
            if (cols, rows) != (pty.cols, pty.rows) {
                pty.cols = cols;
                pty.rows = rows;
                pty.vt.resize(cols, rows);
                self.send_holder(hproto::encode_json(
                    hproto::RESIZE,
                    pty.pty_id,
                    &hproto::HolderSize { cols, rows },
                ));
                for v in &pty.viewers {
                    v.conn.with_outbox(|out| out.resize(v.channel, cols, rows));
                }
                resized = true;
            }
        }
        let channel = conn.new_channel();
        let paint = pty.vt.paint(params.history_lines as usize);
        let (cols, rows) = (pty.cols, pty.rows);
        let control_event = control_changed.then(|| pty.control_event());
        let resize_event = resized.then(|| pty.resize_event());
        pty.viewers.push(Viewer {
            conn: conn.clone(),
            channel,
            granted_epoch: (mode == ControlMode::Control).then_some(control_epoch),
        });
        conn.with_outbox(|out| {
            out.open_paused(channel);
            out.resize(channel, cols, rows);
            let _ = out.data(channel, &paint);
        });
        for event in [control_event, resize_event].into_iter().flatten() {
            self.emit_event(&mut st, event);
        }
        Ok(PtyAttachResult {
            channel,
            mode,
            control_epoch,
            cols,
            rows,
        })
    }

    pub fn claim_control(
        &self,
        conn: &Arc<Conn>,
        params: PtyClaimControlParams,
    ) -> Result<PtyClaimControlResult, RpcError> {
        let mut st = self.lock();
        if st.pending_guarded_input.contains_key(&params.pty_id) {
            return Err(RpcError::control_denied("guarded input is in flight"));
        }
        let pty = st
            .ptys
            .get_mut(&params.pty_id)
            .ok_or_else(|| RpcError::not_found(format!("no live PTY with id {}", params.pty_id)))?;
        ensure_connection_open(conn)?;
        if params.force
            && pty
                .control
                .current()
                .is_some_and(|lease| lease.conn_id != conn.id)
            && pty.control.fence_active(self.fence_now())
        {
            return Err(fenced_control_denied());
        }
        let (epoch, changed) = pty
            .control
            .claim(conn.id, params.force)
            .map_err(RpcError::control_denied)?;
        for viewer in &mut pty.viewers {
            if viewer.conn.id == conn.id {
                viewer.granted_epoch = Some(epoch);
            }
        }
        if changed {
            let event = pty.control_event();
            self.emit_event(&mut st, event);
        }
        Ok(PtyClaimControlResult {
            control_epoch: epoch,
        })
    }

    pub fn lease_fence_acquire(
        &self,
        conn: &Arc<Conn>,
        params: PtyLeaseFenceAcquireParams,
    ) -> Result<PtyLeaseFenceAcquireResult, RpcError> {
        params.validate()?;
        let mut st = self.lock();
        if self.stopping.load(Ordering::Acquire)
            || conn.gone.load(Ordering::SeqCst)
            || conn.id != params.conn_id
            || st.current_ptys.get(&params.session_id) != Some(&params.pty_id)
        {
            return Err(fence_denied());
        }
        let pty = st.ptys.get_mut(&params.pty_id).ok_or_else(fence_denied)?;
        let lease = pty.control.current().ok_or_else(fence_denied)?;
        let now = self.fence_now();
        if pty.session_id != params.session_id
            || pty.run_generation != params.run_generation
            || lease.conn_id != conn.id
            || lease.epoch != params.expect_epoch
            || pty.control.fence_active(now)
        {
            return Err(fence_denied());
        }
        let fence_id = self
            .next_scoped_id()
            .map_err(|err| RpcError::new(ErrorKind::Unavailable, err.to_string(), None))?;
        pty.control.fence = Some(LeaseFence {
            id: fence_id,
            lease,
            deadline: now + Duration::from_millis(params.ttl_ms),
        });
        Ok(PtyLeaseFenceAcquireResult {
            fence_id,
            boot_generation: self.identity.boot_generation,
        })
    }

    pub fn lease_fence_commit_and_release(
        &self,
        conn: &Arc<Conn>,
        params: PtyLeaseFenceCommitAndReleaseParams,
    ) -> Result<PtyLeaseFenceCommitAndReleaseResult, RpcError> {
        let mut st = self.lock();
        if self.stopping.load(Ordering::Acquire) || conn.gone.load(Ordering::SeqCst) {
            return Err(fence_denied());
        }
        let CoreState {
            ptys, current_ptys, ..
        } = &mut *st;
        // The fence resides on the exact LivePty and in this Core only.
        let pty = ptys
            .values_mut()
            .find(|pty| {
                pty.control
                    .fence
                    .as_ref()
                    .is_some_and(|f| f.id == params.fence_id)
            })
            .ok_or_else(fence_denied)?;
        let fence = pty.control.fence.as_ref().unwrap();
        if fence.lease.conn_id != conn.id
            || pty.control.current() != Some(fence.lease)
            || current_ptys.get(&pty.session_id) != Some(&pty.pty_id)
            || self.fence_now() >= fence.deadline
        {
            return Err(fence_denied());
        }
        pty.control.fence = None;
        Ok(PtyLeaseFenceCommitAndReleaseResult { committed: true })
    }

    pub fn release_control(
        &self,
        conn: &Arc<Conn>,
        params: PtyReleaseControlParams,
    ) -> Result<PtyReleaseControlResult, RpcError> {
        let mut st = self.lock();
        let pty = st
            .ptys
            .get_mut(&params.pty_id)
            .ok_or_else(|| RpcError::not_found(format!("no live PTY with id {}", params.pty_id)))?;
        if pty
            .control
            .current()
            .is_some_and(|lease| lease.conn_id == conn.id)
            && pty.control.fence_active(self.fence_now())
        {
            return Err(fenced_control_denied());
        }
        let released = pty.control.release(conn.id);
        if released {
            for viewer in &mut pty.viewers {
                if viewer.conn.id == conn.id {
                    viewer.granted_epoch = None;
                }
            }
            let event = pty.control_event();
            self.emit_event(&mut st, event);
        }
        Ok(PtyReleaseControlResult { released })
    }

    pub async fn kill_pty(&self, params: PtyKillParams) -> Result<PtyKillResult, RpcError> {
        self.kill_pty_with_timeouts(
            params,
            #[cfg(unix)]
            KILL_HANGUP_GRACE,
            KILL_TERM_GRACE,
            KILL_REAP_TIMEOUT,
        )
        .await
    }

    async fn kill_pty_with_timeouts(
        &self,
        params: PtyKillParams,
        #[cfg(unix)] hangup_grace: Duration,
        term_grace: Duration,
        reap_timeout: Duration,
    ) -> Result<PtyKillResult, RpcError> {
        let pty_id = params.pty_id;
        let disconnected = || {
            RpcError::new(
                ErrorKind::Unavailable,
                "holder disconnected during kill",
                None,
            )
        };
        let reaped = |exit: hproto::HolderExit| PtyKillResult {
            exit_code: exit.code,
            signal: exit.signal,
        };
        let send_signal = |signal| {
            self.send_holder(hproto::encode_json(
                hproto::SIGNAL,
                pty_id,
                &hproto::HolderSignal { signal },
            ))
        };
        // Interactive Unix shells may ignore TERM, but honor a terminal hangup.
        #[cfg(unix)]
        let signal = crate::pty::HANGUP;
        #[cfg(not(unix))]
        let signal = crate::pty::TERMINATE;
        let mut rx = {
            let mut st = self.lock();
            if st.pending_guarded_input.contains_key(&pty_id) {
                return Err(RpcError::control_denied("guarded input is in flight"));
            }
            let pty = st
                .ptys
                .get_mut(&pty_id)
                .ok_or_else(|| RpcError::not_found(format!("no live PTY with id {pty_id}")))?;
            let session_id = pty.session_id.clone();
            if !send_signal(signal) {
                return Err(disconnected());
            }
            pty.control.fence = None;
            if st.current_ptys.get(&session_id) == Some(&pty_id) {
                st.current_ptys.remove(&session_id);
            }
            let (tx, rx) = oneshot::channel();
            st.pending_kills.entry(pty_id).or_default().push(tx);
            rx
        };
        for (grace, next_signal) in [
            #[cfg(unix)]
            (hangup_grace, crate::pty::TERMINATE),
            (term_grace, crate::pty::KILL),
        ] {
            if let Ok(exit) = tokio::time::timeout(grace, &mut rx).await {
                return exit.map(reaped).map_err(|_| disconnected());
            }
            let sent = {
                // EXITED and Holder disconnect both remove waiters under this lock.
                let st = self.lock();
                st.pending_kills.contains_key(&pty_id) && send_signal(next_signal)
            };
            if !sent {
                return rx.try_recv().map(reaped).map_err(|_| disconnected());
            }
        }
        match tokio::time::timeout(reap_timeout, rx).await {
            Ok(exit) => exit.map(reaped).map_err(|_| disconnected()),
            Err(_) => Err(RpcError::new(
                ErrorKind::Unavailable,
                "timed out waiting for PTY child reap",
                None,
            )),
        }
    }

    pub fn viewer_input(&self, conn: &Arc<Conn>, channel: u32, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let st = self.lock();
        let Some((pty_id, pty, viewer)) = find_viewer(&st, conn.id, channel) else {
            return;
        };
        match pty
            .control
            .verify(conn.id, viewer.granted_epoch.unwrap_or(0))
        {
            Ok(()) => {
                self.send_holder(hproto::encode_frame(hproto::INPUT, pty_id, bytes));
            }
            Err(reason) => {
                send_control_denied(conn, pty_id, &reason);
            }
        }
    }

    pub fn viewer_resize(&self, conn: &Arc<Conn>, channel: u32, cols: u16, rows: u16) {
        let has_valid_size = cols > 0 && rows > 0;
        let cols = cols.clamp(1, 500);
        let rows = rows.clamp(1, 300);
        let mut st = self.lock();
        let Some((pty_id, granted_epoch)) =
            find_viewer(&st, conn.id, channel).map(|(id, _, v)| (id, v.granted_epoch.unwrap_or(0)))
        else {
            return;
        };
        let pty = st.ptys.get_mut(&pty_id).expect("pty exists");
        if let Err(reason) = pty.control.verify(conn.id, granted_epoch) {
            send_control_denied(conn, pty_id, &reason);
            return;
        }
        pty.initial_viewport_fitted |= has_valid_size;
        if (pty.cols, pty.rows) == (cols, rows) {
            return;
        }
        pty.cols = cols;
        pty.rows = rows;
        pty.vt.resize(cols, rows);
        self.send_holder(hproto::encode_json(
            hproto::RESIZE,
            pty_id,
            &hproto::HolderSize { cols, rows },
        ));
        for v in &pty.viewers {
            if v.conn.id != conn.id || v.channel != channel {
                v.conn.with_outbox(|out| out.resize(v.channel, cols, rows));
            }
        }
        let event = pty.resize_event();
        self.emit_event(&mut st, event);
    }

    pub fn detach_channel(&self, conn: &Arc<Conn>, channel: u32) {
        let mut st = self.lock();
        st.event_subs
            .retain(|s| !(s.conn.id == conn.id && s.channel == channel));
        let mut events = Vec::new();
        for pty in st.ptys.values_mut() {
            let before = pty.viewers.len();
            pty.viewers
                .retain(|v| !(v.conn.id == conn.id && v.channel == channel));
            if pty.viewers.len() != before {
                let still_attached = pty.viewers.iter().any(|v| v.conn.id == conn.id);
                if !still_attached && pty.control.release(conn.id) {
                    events.push(pty.control_event());
                }
            }
        }
        let reason = serde_json::to_vec(&CloseReason::Detached).expect("serializable");
        conn.with_outbox(|out| out.close_now(channel, &reason));
        for event in events {
            self.emit_event(&mut st, event);
        }
    }

    pub fn disconnect_conn(&self, conn: &Arc<Conn>) {
        let mut st = self.lock();
        conn.gone.store(true, Ordering::SeqCst);
        st.event_subs.retain(|s| s.conn.id != conn.id);
        let mut events = Vec::new();
        for pty in st.ptys.values_mut() {
            pty.viewers.retain(|v| v.conn.id != conn.id);
            if pty.control.release(conn.id) {
                events.push(pty.control_event());
            }
        }
        for event in events {
            self.emit_event(&mut st, event);
        }
    }

    pub fn is_idle(&self) -> bool {
        let st = self.lock();
        st.ptys.is_empty() && st.pending_spawns.is_empty()
    }

    pub async fn goodbye_detach(&self) -> io::Result<()> {
        self.goodbye(hproto::HolderGoodbye::Detach).await
    }

    pub async fn goodbye(&self, mode: hproto::HolderGoodbye) -> io::Result<()> {
        {
            let _st = self.lock();
            self.stopping.store(true, Ordering::Release);
        }
        if !self.send_holder(hproto::encode_json(hproto::GOODBYE, 0, &mode)) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        tokio::time::timeout(DETACH_TIMEOUT, self.holder_bye.notified()).await?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
fn recover_ptys(
    stream: &mut LocalStream,
) -> io::Result<(HashMap<u32, LivePty>, u32, bool, String)> {
    let (ptys, next_id, welcome) = recover_holder(stream)?;
    let fg_pgrp = welcome
        .features
        .iter()
        .any(|feature| feature == "fg_pgrp_v1");
    Ok((ptys, next_id, fg_pgrp, welcome.instance))
}

fn recover_holder(
    stream: &mut LocalStream,
) -> io::Result<(HashMap<u32, LivePty>, u32, hproto::HolderWelcome)> {
    let mut welcome = match hproto::read_frame(stream)? {
        Some((hproto::WELCOME, _, payload)) => {
            hproto::parse_json::<hproto::HolderWelcome>(&payload)?
        }
        _ => return Err(io::Error::other("holder closed before WELCOME")),
    };
    if welcome.version != hproto::HOLDER_PROTO_VERSION {
        return Err(io::Error::other("incompatible Holder protocol"));
    }
    let mut live = HashMap::new();
    let mut max_id = 0;
    let tail_count = welcome.ptys.len();
    for held in welcome.ptys.drain(..) {
        max_id = max_id.max(held.pty_id);
        if held.exit.is_some() {
            stream.write_all(&hproto::encode_frame(hproto::RELEASE, held.pty_id, &[]))?;
        } else {
            live.insert(held.pty_id, held);
        }
    }

    let mut ptys = HashMap::new();
    for _ in 0..tail_count {
        let Some((hproto::TAIL, id, tail)) = hproto::read_frame(stream)? else {
            return Err(io::Error::other("holder closed before sending PTY tails"));
        };
        let Some(held) = live.remove(&id) else {
            continue;
        };
        let cols = held.cols.max(1);
        let rows = held.rows.max(1);
        let mut vt = Vt::new(cols, rows).map_err(io::Error::other)?;
        let mut relay = Relay::default();
        let _ = relay.feed_with_events(&mut vt, &tail, unix_now_ms(), true);
        let agent_status = relay.agent_status().cloned();
        ptys.insert(
            id,
            LivePty {
                pty_id: id,
                session_id: held.session_id,
                run_generation: held.run_generation,
                pid: held.pid,
                cols,
                rows,
                cwd: vt.pwd(),
                title: vt.title(),
                vt,
                relay,
                agent_status,
                foreground: None,
                foreground_sampled_at: None,
                status_coalescer: StatusCoalescer::default(),
                control: ControlState::default(),
                initial_viewport_fitted: true,
                viewers: Vec::new(),
            },
        );
    }
    if !live.is_empty() {
        return Err(io::Error::other("holder did not send all live PTY tails"));
    }
    Ok((ptys, max_id + 1, welcome))
}

fn session_pty<'a>(st: &'a CoreState, session: &str) -> Result<&'a LivePty, RpcError> {
    let id = st
        .current_ptys
        .get(session)
        .ok_or_else(|| RpcError::session_not_found(format!("no live PTY for session {session}")))?;
    Ok(&st.ptys[id])
}

fn find_viewer(st: &CoreState, conn_id: u64, channel: u32) -> Option<(u32, &LivePty, &Viewer)> {
    st.ptys.iter().find_map(|(&id, pty)| {
        pty.viewers
            .iter()
            .find(|v| v.conn.id == conn_id && v.channel == channel)
            .map(|v| (id, pty, v))
    })
}

fn send_control_denied(conn: &Arc<Conn>, pty_id: u32, reason: &str) {
    let notif = Notification::new(
        "pty.control_denied",
        json!({
            "pty_id": pty_id,
            "kind": ErrorKind::ControlDenied,
            "message": reason,
        }),
    );
    if let Ok(bytes) = serde_json::to_vec(&notif) {
        conn.with_outbox(|out| out.control_json(&bytes));
    }
}

fn connect_or_spawn_holder(
    paths: &Paths,
    bin_path: &std::path::Path,
) -> io::Result<(LocalStream, bool)> {
    if let Ok(stream) = connect(&paths.holder_sock) {
        return Ok((stream, true));
    }
    paths::remove_if_exists(&paths.holder_sock);
    holder::spawn_detached(
        paths,
        bin_path,
        std::process::Command::new(bin_path)
            .arg("holder")
            .arg("--socket")
            .arg(&paths.holder_sock),
        "holder.log",
    )?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(stream) = connect(&paths.holder_sock) {
            return Ok((stream, false));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    Err(io::Error::other("timed out waiting for holder socket"))
}

fn ensure_connection_open(conn: &Conn) -> Result<(), RpcError> {
    if conn.gone.load(Ordering::SeqCst) {
        return Err(RpcError::new(
            ErrorKind::Unavailable,
            "connection closed",
            None,
        ));
    }
    Ok(())
}

fn fence_denied() -> RpcError {
    RpcError::permission_denied("no matching live attachment commit fence or controller lease")
}

fn fenced_control_denied() -> RpcError {
    RpcError::new(
        ErrorKind::ControlDenied,
        "attachment commit fence active",
        None,
    )
}

fn load_or_bump_identity(paths: &Paths, adopted: bool) -> io::Result<ServerIdentity> {
    // Do not recycle a namespace when an existing identity cannot be read.
    let existing = match std::fs::read(&paths.server_json) {
        Ok(bytes) => {
            Some(serde_json::from_slice::<ServerIdentity>(&bytes).map_err(io::Error::other)?)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let mut identity = match existing {
        Some(mut id) => {
            if !adopted {
                id.boot_generation += 1;
            }
            id
        }
        None => ServerIdentity {
            server_id: paths::random_hex(),
            boot_generation: 1,
            core_generation: 0,
        },
    };
    identity.core_generation = identity
        .core_generation
        .checked_add(1)
        .ok_or_else(|| io::Error::other("Core generation exhausted"))?;
    let bytes = serde_json::to_vec_pretty(&identity).map_err(io::Error::other)?;
    paths::write_atomic(&paths.server_json, &bytes)?;
    Ok(identity)
}
