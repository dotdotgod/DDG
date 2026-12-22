use crate::{
    CatalogSnapshot, ResolvedSize, agent,
    args::{Action, Args},
    attach, connect, dimensions,
    output::{Error, Output, Result, cell, tab_error, table},
    partial_errors, room_name, selected, snapshots, visible,
};
use ddg_agents_proto::{
    host::{
        RecoverySnapshotParams, ResumeAvailability, ResumeTrigger, SessionMoveTarget,
        SessionWriteParams, SplitAxis,
        TabCreateParams, TabCreateResult, TabResumeParams, TabResumeResult, TabRuntimeState,
        TabSplitParams, WorktreeScope, runtime_agent,
    },
    id::encode_base64,
    process_name::{strip_bare_backup_title, strip_update_backup_suffix},
    rpc::ErrorKind,
    terminal::{AgentState, BlockedKind, ForegroundHint},
};
use ddg_agents_transport::{HostClient, HostProfile, HostTransport, HostsConfig};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::HashMap,
    ffi::OsString,
    io::{self, Read},
};

#[derive(Serialize)]
pub struct SessionRow<'a> {
    host: &'a str,
    session_id: &'a str,
    room_id: &'a str,
    room_name: &'a str,
    title: &'a str,
    name: Option<&'a str>,
    state: &'static str,
    pid: Option<u32>,
    run_generation: u64,
    cwd: Option<&'a str>,
    agent_profile: Option<&'a str>,
    agent_state: Option<AgentState>,
    blocked_kind: Option<BlockedKind>,
    unseen: bool,
    foreground: Option<ForegroundHint>,
    runtime_agent: Option<&'static str>,
}

pub fn rows<'a>(
    snapshot: &'a CatalogSnapshot,
    include_hidden: bool,
    room_id: Option<&str>,
) -> Vec<SessionRow<'a>> {
    let activities: HashMap<_, _> = snapshot
        .activities
        .iter()
        .map(|activity| {
            (
                (activity.tab_id.as_str(), activity.run_generation),
                activity,
            )
        })
        .collect();
    snapshot
        .catalog
        .rooms
        .iter()
        .filter(|room| visible(room, include_hidden) && room_id.is_none_or(|id| room.id == id))
        .flat_map(|room| {
            let activities = &activities;
            room.tabs.iter().map(move |tab| {
                let activity = activities.get(&(tab.id.as_str(), tab.run_generation));
                let status = activity.and_then(|a| a.agent_status.as_ref());
                let (state, pid) = match tab.runtime {
                    TabRuntimeState::Running { pid, .. } => ("running", Some(pid)),
                    TabRuntimeState::Exited { .. } => ("exited", None),
                    TabRuntimeState::StoppedAfterReboot => ("stopped_after_reboot", None),
                };
                SessionRow {
                    host: &snapshot.profile.id,
                    session_id: &tab.id,
                    room_id: &room.id,
                    room_name: room_name(room),
                    title: &tab.title,
                    name: tab.name.as_deref(),
                    state,
                    pid,
                    run_generation: tab.run_generation,
                    cwd: tab.last_cwd.as_deref().or(tab.space_cwd.as_deref()),
                    agent_profile: tab.agent_profile.as_deref(),
                    agent_state: status.map(|s| s.state),
                    blocked_kind: status.and_then(|s| s.kind),
                    unseen: activity.is_some_and(|a| a.activity_seq > a.seen_seq),
                    foreground: activity.and_then(|a| a.foreground.as_ref()).map(|fg| ForegroundHint {
                        pid: fg.pid,
                        comm: strip_update_backup_suffix(&fg.comm).to_owned(),
                        script_hint: fg.script_hint.as_deref().map(strip_update_backup_suffix).map(str::to_owned),
                    }),
                    runtime_agent: if matches!(tab.runtime, TabRuntimeState::Running { .. })
                        && tab.plugin_origin.is_none()
                    {
                        runtime_agent(&tab.id, tab.run_generation, activity.copied())
                    } else {
                        None
                    },
                }
            })
        })
        .collect()
}

pub fn render(rows: &[SessionRow<'_>]) -> String {
    table(
        [
            "HOST",
            "SESSION_ID",
            "ROOM_ID",
            "ROOM",
            "TITLE",
            "STATE",
            "PID",
            "GEN",
            "CWD",
            "AGENT_PROFILE",
            "AGENT_STATE",
            "BLOCKED_KIND",
            "UNSEEN",
            "FOREGROUND",
            "RUNTIME_AGENT",
        ],
        rows.iter().map(|s| {
            [
                s.host.into(),
                s.session_id.into(),
                s.room_id.into(),
                s.room_name.into(),
                s.name.unwrap_or_else(|| strip_bare_backup_title(s.title)).into(),
                s.state.into(),
                s.pid.map_or_else(|| "-".into(), |pid| pid.to_string()),
                s.run_generation.to_string(),
                s.cwd.unwrap_or("-").into(),
                s.agent_profile.unwrap_or("-").into(),
                json!(s.agent_state).as_str().unwrap_or("-").into(),
                json!(s.blocked_kind).as_str().unwrap_or("-").into(),
                s.unseen.to_string(),
                s.foreground.as_ref()
                    .map_or("-", |fg| fg.script_hint.as_deref().unwrap_or(&fg.comm))
                    .into(),
                s.runtime_agent.unwrap_or("-").into(),
            ]
        }),
    )
}

const MAX_INPUT: usize = 65_536;

pub(crate) fn in_session_context() -> Option<(String, String)> {
    session_credentials(|name| std::env::var_os(name))
}

fn session_credentials(env: impl Fn(&str) -> Option<OsString>) -> Option<(String, String)> {
    let value = |name| env(name)?.into_string().ok().filter(|value| !value.is_empty());
    Some((value("DDG_HOST_SOCK")?, value("DDG_SESSION_TOKEN")?))
}

pub(crate) fn session_host_profile(sock: String) -> HostProfile {
    HostProfile {
        transport: HostTransport::Local {
            sock_path: Some(sock),
        },
        ..HostProfile::local_default()
    }
}

fn send_context(
    args: &Args<'_>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<(String, String)>> {
    let Some(credentials) = session_credentials(&env) else {
        if [
            "DDG_SESSION_ID",
            "DDG_HOST_SOCK",
            "DDG_SESSION_TOKEN",
            "DDG_HOST_ID",
            "DDG_ROOM_ID",
            "DDG_TERMINAL_SOCK",
        ]
        .into_iter()
        .any(|name| env(name).is_some())
        {
            return Err(Error::new(
                "missing_env",
                "session send requires both DDG_HOST_SOCK and DDG_SESSION_TOKEN inside a DDG session",
            ));
        }
        return Ok(None);
    };
    if args.config.is_some() || args.host.is_some_and(|host| host != "local") {
        return Err(ambiguous_send_host());
    }
    Ok(Some(credentials))
}

fn ambiguous_send_host() -> Error {
    Error::usage("session send inside DDG must use the current host; omit --host and --config")
}

pub(crate) async fn send_in_session(args: &Args<'_>, out: Output) -> Result<Option<()>> {
    let Some((sock, token)) = send_context(args, |name| std::env::var_os(name))? else {
        return Ok(None);
    };
    let mut host = session_host_profile(sock.clone());
    if args.host == Some("local") {
        // Honor the explicit selection only if it names the same socket, without
        // starting or dialing a different daemon with the caller's credentials.
        let config = crate::load_config(&crate::config_path(args)?)?;
        let profile = selected(args, &config)?;
        let HostTransport::Local { sock_path } = &profile.transport else {
            return Err(ambiguous_send_host());
        };
        let selected_sock = match sock_path {
            Some(path) => std::path::PathBuf::from(path),
            None => ddg_agents_transport::dial::default_local_host_sock()?,
        };
        if selected_sock != std::path::Path::new(&sock) {
            return Err(ambiguous_send_host());
        }
        host.expected_host_id = profile.expected_host_id.clone();
    }
    send_input(args, &host, Some(token), out).await?;
    Ok(Some(()))
}

async fn send_input(
    args: &Args<'_>,
    host: &HostProfile,
    token: Option<String>,
    out: Output,
) -> Result {
    let id = args.pos[0];
    let generation = args.number("expect-gen")?;
    let enter = args.has("enter");
    let bridge = token.is_some();
    let data = if args.has("stdin") {
        input_data(io::stdin().lock(), enter, bridge)?
    } else {
        input_data(args.pos.get(1).unwrap_or(&"").as_bytes(), enter, bridge)?
    };
    let (client, _events) = connect(host).await?;
    let result = if let Some(session_token) = token {
        client
            .session_write(SessionWriteParams {
                session_token,
                session_id: id.into(),
                host_id: None,
                data_b64: data,
                expect_run_generation: generation,
            })
            .await
            .map_err(|error| {
                let unavailable = error.data.kind == ErrorKind::Unavailable;
                let mut error = tab_error(error, &host.id);
                if unavailable {
                    error.message.push_str("; input delivery may be uncertain, check the target before retrying");
                }
                error
            })?
    } else {
        client
            .tab_write(id.into(), data, generation)
            .await
            .map_err(|error| tab_error(error, &host.id))?
    };
    out.show(&result, || {
        format!("sent {} bytes to {}\n", result.byte_len, cell(id))
    })
}

fn input_data(mut input: impl Read, enter: bool, bridge: bool) -> Result<String> {
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() + usize::from(enter) > MAX_INPUT {
        return Err(Error::usage(
            "input must not exceed 65536 bytes including --enter",
        ));
    }
    if bridge {
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| Error::usage("session input must be UTF-8 text"))?;
        if text.chars().any(|ch| ch.is_control() && ch != '\n') {
            return Err(Error::usage("session input must not contain control characters"));
        }
        // LF can submit input in a PTY just like CR; only --enter may submit.
        for byte in &mut bytes {
            if *byte == b'\n' {
                *byte = b' ';
            }
        }
    }
    if enter {
        bytes.push(b'\r');
    }
    if bytes.is_empty() {
        return Err(Error::usage(
            "input is empty; pass text, --stdin or --enter",
        ));
    }
    Ok(encode_base64(&bytes))
}

async fn resume(
    client: &HostClient,
    id: &str,
    expect_gen: Option<u64>,
    expect_rev: Option<u64>,
    size: ResolvedSize,
) -> Result<TabResumeResult> {
    let snapshot = client.recovery_snapshot(RecoverySnapshotParams {}).await?;
    let candidate = snapshot
        .candidates
        .into_iter()
        .find(|candidate| candidate.tab_id == id)
        .ok_or_else(|| {
            Error::new(
                "resume_unavailable",
                "session is not a stopped recovery candidate",
            )
        })?;
    let binding = candidate.resume.ok_or_else(|| {
        Error::new(
            "resume_unavailable",
            "session has no saved conversation binding",
        )
    })?;
    match binding.availability {
        ResumeAvailability::Ready => {}
        ResumeAvailability::Unavailable => {
            return Err(Error::new(
                "resume_unavailable",
                "saved conversation is unavailable",
            ));
        }
        ResumeAvailability::Stale => {
            return Err(Error::new(
                "resume_stale",
                "saved conversation binding is stale",
            ));
        }
        ResumeAvailability::ManualPickerOnly => {
            return Err(Error::new(
                "manual_picker_only",
                "DDG cannot safely reopen this conversation; use the provider's picker manually",
            ));
        }
    }
    // The host rechecks both revisions atomically; the snapshot only fills omitted guards.
    Ok(client
        .tab_resume(TabResumeParams {
            tab_id: id.into(),
            expected_run_generation: expect_gen.unwrap_or(candidate.run_generation),
            expected_binding_rev: expect_rev.unwrap_or(binding.binding_rev),
            cols: size.cols,
            rows: size.rows,
            default_size: size.default_size,
            trigger: ResumeTrigger::Manual,
            recovery_epoch: None,
        })
        .await?)
}

pub async fn run(mut args: Args<'_>, config: &HostsConfig, out: Output) -> Result {
    use Action::*;
    if args.action == SessionLs {
        let (snapshots, errors) = snapshots(&args, config).await?;
        let sessions = snapshots
            .iter()
            .flat_map(|s| rows(s, args.has("include-hidden"), args.value("room")))
            .collect::<Vec<_>>();
        partial_errors(out, &errors);
        return out.show(&json!({"sessions": sessions, "errors": errors}), || {
            render(&sessions)
        });
    }
    let host = selected(&args, config)?;
    let id = args.pos.first().copied().unwrap_or_default();
    match args.action {
        SessionCreate => {
            let size = dimensions(&args)?;
            let launch = agent::for_create(&mut args, host)?;
            let (client, _events) = connect(host).await?;
            let room = args.string("room");
            let worktree_scope =
                args.string("repo")
                    .zip(args.string("worktree"))
                    .map(|(repo_id, worktree_path)| WorktreeScope {
                        repo_id,
                        worktree_path,
                    });
            let cwd = if worktree_scope.is_some() {
                args.string("cwd")
            } else {
                launch.cwd
            };
            let name = args.string("name");
            let params = TabCreateParams {
                worktree_scope,
                source_tab_id: None,
                default_home_cwd: false,
                agent_profile: launch.agent_profile,
                request_id: None,
                room_id: room.clone(),
                background: false,
                space_cwd: cwd,
                title: name.clone(),
                name,
                executor: launch.executor,
                cols: size.cols,
                rows: size.rows,
                default_size: size.default_size,
            };
            let plain = |id: &str| {
                format!(
                    "{}\t{}\n",
                    cell(id),
                    room.as_deref().map_or_else(|| "background".into(), cell)
                )
            };
            if let Some(session) = crate::run::create_with_parent(&client, &params, &args).await? {
                if !args.json {
                    return out.show(&(), || plain(&session.session_id));
                }
                let subscription = client.catalog_subscribe().await?;
                if let Some(channel) = subscription.channel {
                    client.detach_channel(channel);
                }
                let tab = subscription
                    .catalog
                    .rooms
                    .into_iter()
                    .flat_map(|room| room.tabs)
                    .find(|tab| tab.id == session.session_id)
                    .ok_or_else(|| {
                        Error::new(
                            "session_not_found",
                            format!(
                                "created session {} is no longer in the catalog",
                                cell(&session.session_id)
                            ),
                        )
                    })?;
                out.show(&TabCreateResult { tab }, String::new)
            } else {
                let result = client.tab_create_with_agent(params).await?;
                out.show(&result, || plain(&result.tab.id))
            }
        }
        SessionSplit => {
            let size = dimensions(&args)?;
            let axis = if args.has("vertical") {
                SplitAxis::Vertical
            } else {
                SplitAxis::Horizontal
            };
            let launch = agent::for_create(&mut args, host)?;
            let (client, _events) = connect(host).await?;
            let result = client
                .tab_split_with_agent(TabSplitParams {
                    agent_profile: launch.agent_profile,
                    request_id: None,
                    anchor_tab_id: id.into(),
                    as_child: false,
                    axis,
                    ratio_bp: args.number::<u16>("ratio")?.map(|ratio| ratio * 100),
                    space_cwd: launch.cwd,
                    title: None,
                    executor: launch.executor,
                    cols: size.cols,
                    rows: size.rows,
                    default_size: size.default_size,
                })
                .await
                .map_err(|e| tab_error(e, &host.id))?;
            out.show(&result, || {
                format!("{}\t{}\n", cell(&result.tab.id), cell(&result.room.id))
            })
        }
        SessionRead => {
            let lines = args.number("lines")?.unwrap_or(24);
            let max_bytes = args.number("max-bytes")?.unwrap_or(262_144);
            let (client, _events) = connect(host).await?;
            let result = client
                .tab_screen(id.into(), lines, max_bytes)
                .await
                .map_err(|e| tab_error(e, &host.id))?;
            out.show(&result, || result.text.clone())
        }
        SessionSend => send_input(&args, host, None, out).await,
        SessionMove => {
            let target = match args.string("room") {
                Some(room_id) => SessionMoveTarget::ExistingRoom { room_id },
                None => SessionMoveTarget::NewRoom {
                    name: args.string("new-room"),
                },
            };
            let (client, _events) = connect(host).await?;
            let result = client
                .tab_move(id.into(), target)
                .await
                .map_err(|e| tab_error(e, &host.id))?;
            out.show(&result, || {
                format!(
                    "{}\t{}\n",
                    cell(&result.session.session_id),
                    cell(&result.session.room_id)
                )
            })
        }
        SessionRestart => {
            let size = dimensions(&args)?;
            let (client, _events) = connect(host).await?;
            let result = client
                .tab_restart_with_default_size(id.into(), size.cols, size.rows, size.default_size)
                .await?;
            out.show(&result, || {
                format!(
                    "restarted {} (generation {})\n",
                    cell(id),
                    result.tab.run_generation
                )
            })
        }
        SessionResume => {
            let size = dimensions(&args)?;
            let expect_gen = args.number("expect-gen")?;
            let expect_rev = args.number("expect-rev")?;
            let (client, _events) = connect(host).await?;
            let result = resume(&client, id, expect_gen, expect_rev, size).await?;
            out.show(&result, || {
                format!(
                    "resumed {} (generation {})\n",
                    cell(id),
                    result.tab.run_generation
                )
            })
        }
        SessionClose => {
            let (client, _events) = connect(host).await?;
            let result = client.tab_close(id.into(), None).await?;
            out.show(&result, || format!("closed {}\n", cell(id)))
        }
        SessionAttach => {
            let history = args.number("history")?.unwrap_or(2000);
            let (client, events) = connect(host).await?;
            attach::run(
                &client,
                events,
                id,
                args.has("readonly"),
                args.has("force"),
                history,
                out,
            )
            .await
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_uses_manual_rpc_and_never_restarts_on_failure() {
        use ddg_agents_os::ipc::LocalListener;
        use ddg_agents_proto::{
            frame::{CONTROL_CHANNEL, Frame, FrameKind, HEADER_LEN, decode_header},
            host::FEATURE_AGENT_RESUME_V1,
            rpc::{ErrorKind, Request, Response, RpcError},
            terminal::PROTOCOL_VERSION,
        };
        use ddg_agents_transport::{HostProfile, HostTransport};
        use tokio::io::{
            AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
        };

        async fn reply(
            peer: &mut (impl AsyncBufRead + AsyncWrite + Unpin),
            method: &str,
            params: serde_json::Value,
            response: impl FnOnce(Request) -> Response,
        ) {
            let mut header = [0; HEADER_LEN];
            peer.read_exact(&mut header).await.unwrap();
            let (channel, kind, len) = decode_header(&header).unwrap();
            assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
            let mut data = vec![0; len];
            peer.read_exact(&mut data).await.unwrap();
            let request: Request = serde_json::from_slice(&data).unwrap();
            assert_eq!(request.method, method);
            assert_eq!(request.params, params);
            let frame = Frame::data(channel, serde_json::to_vec(&response(request)).unwrap());
            peer.write_all(&frame.encode().unwrap()).await.unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("h.sock");
        let listener = LocalListener::bind(&socket).unwrap().into_tokio().unwrap();
        let profile = HostProfile {
            transport: HostTransport::Local {
                sock_path: Some(socket.to_str().unwrap().into()),
            },
            ..HostProfile::local_default()
        };
        for (supported, availability, guards, error) in [
            (false, None, (None, None), Some("host_update_required")),
            (true, None, (None, None), Some("resume_unavailable")),
            (
                true,
                Some("unavailable"),
                (None, None),
                Some("resume_unavailable"),
            ),
            (true, Some("stale"), (None, None), Some("resume_stale")),
            (
                true,
                Some("manual_picker_only"),
                (None, None),
                Some("manual_picker_only"),
            ),
            (
                true,
                Some("ready"),
                (Some(2), None),
                Some("generation_mismatch"),
            ),
            (
                true,
                Some("ready"),
                (None, Some(6)),
                Some("binding_rev_mismatch"),
            ),
            (true, Some("ready"), (None, None), None),
        ] {
            let operator = async {
                let (client, _events) = connect(&profile).await.unwrap();
                let result = resume(
                    &client,
                    "ses_test",
                    guards.0,
                    guards.1,
                    ResolvedSize {
                        cols: 90,
                        rows: 30,
                        default_size: false,
                    },
                )
                .await;
                client.close();
                if let Some(code) = error {
                    let err = result.unwrap_err();
                    assert_eq!(err.code, code);
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&Output(true).error_line(&err))
                            .unwrap()["error"]["code"],
                        code
                    );
                } else {
                    let result = serde_json::to_value(result.unwrap()).unwrap();
                    assert_eq!(result["tab"]["run_generation"], 4);
                    assert_eq!(result["tab"]["executor"]["kind"], "default_shell");
                }
            };
            let server = async {
                let mut peer = BufReader::new(listener.accept().await.unwrap().0);
                let mut hello = String::new();
                peer.read_line(&mut hello).await.unwrap();
                assert_eq!(
                    serde_json::from_str::<Request>(&hello).unwrap().method,
                    "hello"
                );
                let features = if supported {
                    vec![FEATURE_AGENT_RESUME_V1]
                } else {
                    vec![]
                };
                let hello = Response::ok(
                    json!(1),
                    json!({"protocol_version": PROTOCOL_VERSION,
                    "host_id": "mock", "boot_generation": 1, "conn_id": 1, "features": features}),
                );
                peer.write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
                    .await
                    .unwrap();
                if supported {
                    let mut candidate =
                        json!({"tab_id": "ses_test", "room_id": "rm_test", "run_generation": 3});
                    if let Some(availability) = availability {
                        candidate["resume"] = json!({"provider": "opencode", "availability": availability, "binding_rev": 7});
                    }
                    reply(&mut peer, "host.recovery_snapshot", json!({}), |request| Response::ok(request.id,
                        json!({"host_id": "mock", "policy": "off", "cancelled": true, "candidates": [candidate]}))).await;
                    if availability == Some("ready") {
                        reply(&mut peer, "host.tab_resume", json!({"tab_id": "ses_test",
                            "expected_run_generation": guards.0.unwrap_or(3), "expected_binding_rev": guards.1.unwrap_or(7),
                            "trigger": "manual", "cols": 90, "rows": 30, "default_size": false}), |request| {
                                match error {
                                    Some(code) => Response::err(request.id, RpcError::with_code(ErrorKind::Conflict, code, "resume guard mismatch", None)),
                                    None => Response::ok(request.id, json!({"tab": {"id": "ses_test", "run_generation": 4,
                                        "executor": {"kind": "default_shell"}, "runtime": {"state": "running", "pty_id": 1, "pid": 2}}})),
                                }
                            }).await;
                    }
                }
                // No retry, picker, or restart RPC, even after a host-side guard error.
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            };
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(operator, server);
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn lists_activity_for_the_current_run_only() {
        let snapshot = CatalogSnapshot {
            profile: ddg_agents_transport::HostProfile::local_default(),
            catalog: serde_json::from_value(json!({
                "schema_version": 2, "host_id": "host", "rooms": [{
                    "id": "rm_one", "kind": "standard", "visibility": "visible", "auto_name": "One",
                    "tabs": [{"id": "ses_pi", "run_generation": 3, "agent_profile": "pi", "title": "agy.1795852973143363000.old", "name": "My tab", "runtime": {"state": "running", "pty_id": 1, "pid": 5}}]
                }]
            })).unwrap(),
            activities: serde_json::from_value(json!([{
                "tab_id": "ses_pi", "run_generation": 3, "activity_seq": 2, "seen_seq": 1,
                "agent_status": {"state": "blocked", "kind": "permission", "records": [], "status_ms": 0},
                "foreground": {"pid": 5, "comm": "node.1795852973143363000.old", "script_hint": "pi.exe.1795852973143.OLD"}
            }])).unwrap(),
        };
        let sessions = rows(&snapshot, false, None);
        let json = serde_json::to_value(&sessions[0]).unwrap();
        assert_eq!(json["agent_profile"], "pi");
        assert_eq!(json["runtime_agent"], "pi");
        assert_eq!(json["agent_state"], "blocked");
        assert_eq!(json["blocked_kind"], "permission");
        assert_eq!(json["unseen"], true);
        assert_eq!(json["name"], "My tab");
        assert_eq!(json["title"], "agy.1795852973143363000.old");
        assert_eq!(json["foreground"]["pid"], 5);
        assert_eq!(json["foreground"]["comm"], "node");
        assert_eq!(json["foreground"]["script_hint"], "pi");
        let table = render(&sessions);
        assert!(table.contains("\tMy tab\trunning"));
        assert!(table.contains("\tpi\tblocked\tpermission\ttrue\tpi\tpi\n"));

        let mut snapshot = snapshot;
        snapshot.catalog.rooms[0].tabs[0].agent_profile = None;
        assert_eq!(rows(&snapshot, false, None)[0].runtime_agent, Some("pi"));
        snapshot.catalog.rooms[0].tabs[0].agent_profile = Some("pi".into());
        snapshot.catalog.rooms[0].tabs[0].name = None;
        snapshot.activities[0].foreground.as_mut().unwrap().script_hint = None;
        let cleared = rows(&snapshot, false, None);
        assert!(render(&cleared).contains("\tagy\trunning"));
        assert!(render(&cleared).ends_with("\ttrue\tnode\t-\n"));
        let row = serde_json::to_value(&cleared[0]).unwrap();
        assert!(row.get("name").unwrap().is_null());
        assert!(row["foreground"].get("script_hint").is_none());

        snapshot.activities[0].run_generation = 2;
        let stale = rows(&snapshot, false, None);
        assert_eq!(stale[0].agent_profile, Some("pi"));
        assert_eq!(stale[0].agent_state, None);
        assert!(!stale[0].unseen);
        assert!(stale[0].foreground.is_none());
        assert!(stale[0].runtime_agent.is_none());
        assert!(serde_json::to_value(&stale[0]).unwrap()["foreground"].is_null());
    }

    #[test]
    fn input_bounds_include_enter_and_reject_empty() {
        assert_eq!(input_data(&b"abc"[..], true, false).unwrap(), "YWJjDQ==");
        assert!(input_data(&[][..], false, false).is_err());
        assert!(input_data(&vec![b'x'; MAX_INPUT][..], false, false).is_ok());
        assert!(input_data(&vec![b'x'; MAX_INPUT][..], true, false).is_err());
        assert!(input_data(&vec![b'x'; MAX_INPUT + 1][..], false, false).is_err());
    }

    #[test]
    fn session_send_requires_complete_credentials_even_with_selectors() {
        for (selector, allow_bridge) in [
            (&[][..], true),
            (&["-H", "local"][..], true),
            (&["-H", "remote"][..], false),
            (&["--config", "test.json"][..], false),
        ] {
            let argv = ["session", "send", "ses_test", "hello"]
                .into_iter()
                .chain(selector.iter().copied())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let args = crate::args::parse(&argv).unwrap();
            assert_eq!(send_context(&args, |_| None).unwrap(), None);
            let terminal_only = |key: &str| {
                (key == "DDG_TERMINAL_SOCK").then(|| "terminal.sock".into())
            };
            assert_eq!(send_context(&args, terminal_only).unwrap_err().code, "missing_env");
            for missing in ["DDG_HOST_SOCK", "DDG_SESSION_TOKEN"] {
                let partial = |key: &str| match key {
                    "DDG_HOST_SOCK" | "DDG_SESSION_TOKEN" if key != missing => Some("fixture".into()),
                    _ => None,
                };
                assert_eq!(send_context(&args, partial).unwrap_err().code, "missing_env");
            }
            let managed = |key: &str| match key {
                "DDG_HOST_SOCK" => Some("test.sock".into()),
                "DDG_SESSION_TOKEN" => Some("test-token".into()),
                _ => None,
            };
            if allow_bridge {
                assert!(send_context(&args, managed).unwrap().is_some());
            } else {
                assert_eq!(send_context(&args, managed).unwrap_err().code, "invalid_params");
            }
        }
    }

    #[test]
    fn session_input_submits_only_with_explicit_enter() {
        for (enter, expected) in [(false, &b"one two "[..]), (true, &b"one two \r"[..])] {
            assert_eq!(
                input_data(&b"one\ntwo\n"[..], enter, true).unwrap(),
                encode_base64(expected),
            );
        }
        for bytes in [&b"x\r"[..], b"\x1b[201~", b"\x03", b"\x7f", b"\xff", "\u{85}".as_bytes()] {
            assert!(input_data(bytes, false, true).is_err());
            assert_eq!(input_data(bytes, false, false).unwrap(), encode_base64(bytes));
        }
        assert_eq!(input_data(&b"\n"[..], false, false).unwrap(), "Cg==");
        assert_eq!(input_data(&[][..], true, true).unwrap(), "DQ==");
    }
}
