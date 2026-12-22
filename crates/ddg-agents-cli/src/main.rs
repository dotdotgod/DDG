mod agent;
mod args;
mod attach;
mod browser;
mod cloud;
mod mesh;
mod output;
mod plugin;
mod room;
mod run;
mod session;
mod skill;
mod update;
mod wait;
mod worktree;

use args::{Action, Args};
use ddg_agents_proto::host::{
    Catalog, RoomRecord, RoomVisibility, TabActivity, TabRecord, TabRuntimeState,
};
use ddg_agents_transport::{
    DialError, DialErrorKind, HostClient, HostEvent, HostProfile, HostsConfig,
};
use output::{Error, Output, Result, cell, table};
use serde::Serialize;
use serde_json::json;
use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    let raw = std::env::args_os().skip(1).collect::<Vec<_>>();
    if raw.len() == 1 && (raw[0] == "--version" || raw[0] == "-V") {
        println!("ddg {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let json = raw
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    let update = {
        let mut words = raw.iter().map(|arg| arg.to_string_lossy());
        loop {
            let Some(word) = words.next() else {
                break false;
            };
            match word.as_ref() {
                "--" => break false,
                "-H" | "--host" | "--config" | "--token" => {
                    words.next();
                }
                flag if flag.starts_with('-') => {}
                command => break matches!(command, "update" | "__update-apply-helper"),
            }
        }
    };
    let raw = raw
        .into_iter()
        .map(|arg| {
            arg.into_string()
                .map_err(|_| Error::usage("arguments must be valid UTF-8"))
        })
        .collect::<Result<Vec<_>>>();
    match raw.and_then(|raw| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(run(&raw))
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            Output(json).error(&error, update);
            ExitCode::FAILURE
        }
    }
}

async fn run(raw: &[String]) -> Result {
    let args = args::parse(raw)?;
    let stdin_tty = io::stdin().is_terminal();
    dispatch(
        args,
        stdin_tty && io::stdout().is_terminal(),
        stdin_tty && io::stderr().is_terminal(),
    )
    .await
}

async fn dispatch(args: Args<'_>, tty: bool, confirm_tty: bool) -> Result {
    let interactive = tty && !args.json && args.value("agent").is_some();
    mesh::SELECTED_CLOUD_DIAL
        .scope(
            std::cell::RefCell::new(None),
            agent::CREATE_HOOK.scope(
                std::cell::Cell::new((interactive, None)),
                dispatch_command(args, tty, confirm_tty),
            ),
        )
        .await
}

async fn dispatch_command(args: Args<'_>, tty: bool, confirm_tty: bool) -> Result {
    let out = Output(args.json);
    match args.action {
        Action::Help => return out.show(&json!({"help": args::HELP}), || args::HELP.into()),
        Action::Version => {
            let version = env!("CARGO_PKG_VERSION");
            return out.show(&json!({"version": version}), || format!("ddg {version}\n"));
        }
        Action::Skill | Action::SkillInstall | Action::SkillStatus | Action::SkillUpdate => {
            return skill::run(&args, out);
        }
        Action::SessionSend => {
            if let Some(()) = session::send_in_session(&args, out).await? {
                return Ok(());
            }
        }
        Action::BrowserMove | Action::BrowserClick | Action::BrowserRequest | Action::BrowserLive => return browser::run(&args, out).await,
        Action::BrowserCreate | Action::BrowserOpen | Action::BrowserLs | Action::SessionFocus
        | Action::SessionLayout | Action::SessionBackground => return browser::run_control(&args, out).await,
        Action::SessionClose if args.pos[0].starts_with(ddg_agents_proto::id::BROWSER_PREFIX) => {
            return browser::run_control(&args, out).await;
        }
        Action::CloudLogin | Action::CloudStatus | Action::CloudLogout | Action::CloudOrgLs
        | Action::CloudEnroll | Action::CloudMachineStatus | Action::CloudMachineLs | Action::CloudUnenroll => {
            return cloud::run(&args, out).await;
        }
        Action::MeshEnable | Action::MeshDisable | Action::MeshStatus => return mesh::run(&args, out).await,
        Action::ServiceLs | Action::ServiceBrowser => return mesh::service::run(&args, out, confirm_tty).await,
        Action::AgentPresets => return agent::run_presets(&args, out).await,
        Action::ResumeHooksStatus | Action::ResumeHooksInstall | Action::ResumeHooksUninstall => {
            return agent::run_resume_hooks(&args, out, confirm_tty).await;
        }
        Action::AgentAdd if args.has("detected") => return agent::run_presets(&args, out).await,
        Action::AgentLs
        | Action::AgentShow
        | Action::AgentAdd
        | Action::AgentSet
        | Action::AgentDefault
        | Action::AgentRm => return agent::run(args, out),
        Action::Run => return run::run(&args, out, tty).await,
        Action::PluginLs | Action::PluginInspect | Action::PluginCall | Action::PluginReload
        | Action::PluginLink | Action::PluginUnlink | Action::PluginTrust | Action::PluginRevoke
        | Action::PluginInstall | Action::PluginUninstall => {
            return plugin::run(&args, out).await;
        }
        Action::UpdateStatus
        | Action::UpdateCheck
        | Action::UpdateApply
        | Action::UpdateRollback
        | Action::UpdateConfig
        | Action::UpdateApplyHelper => return update::run(&args, out).await,
        _ => {}
    }
    let path = config_path(&args)?;
    let config = load_selected_config(&args, &path).await?;
    use Action::*;
    match args.action {
        Overview => overview(&args, &config, out).await,
        MachineTest => {
            let local = profile(&config, "local")?;
            let start = std::time::Instant::now();
            let host_id = tokio::time::timeout(CONNECT_TIMEOUT, ddg_agents_transport::dial(local, "ddg-cli-test"))
                .await.map_err(|_| Error::new("unavailable", "connection timed out"))??.hello.host_id;
            let latency = start.elapsed().as_millis();
            out.show(&json!({"id":local.id,"host_id":host_id,"latency_ms":latency}), || {
                format!("local: {} ({latency} ms)\n", cell(&host_id))
            })
        }
        RoomLs | RoomCreate | RoomEdit | RoomRename | RoomClose => room::run(args, &config, out).await,
                WorktreeLs | WorktreeAdd | WorktreeRm => {
            worktree::run(&args, &config, out).await
        }
        SessionLs | SessionCreate | SessionSplit | SessionRead | SessionSend | SessionMove
        | SessionRestart | SessionResume | SessionClose | SessionAttach => {
            session::run(args, &config, out).await
        }
        SessionWait => wait::run(&args, &config, out).await,
        Help | Version | Skill | SkillInstall | SkillStatus | SkillUpdate | Run
        | BrowserMove | BrowserClick | BrowserRequest | BrowserLive | BrowserCreate | BrowserOpen | BrowserLs
        | SessionFocus | SessionLayout | SessionBackground
        | AgentLs | AgentShow | AgentPresets | AgentAdd | AgentSet | AgentDefault | AgentRm
        | ResumeHooksStatus | ResumeHooksInstall | ResumeHooksUninstall
        | CloudLogin | CloudStatus | CloudLogout | CloudOrgLs | CloudEnroll | CloudMachineStatus | CloudMachineLs | CloudUnenroll
        | MeshEnable | MeshDisable | MeshStatus
        | ServiceLs | ServiceBrowser
        | UpdateStatus | UpdateCheck | UpdateApply | UpdateRollback | UpdateConfig
        | UpdateApplyHelper | PluginLs | PluginInspect | PluginCall | PluginReload
        | PluginLink | PluginUnlink | PluginTrust | PluginRevoke | PluginInstall | PluginUninstall => {
            unreachable!()
        }
    }
}

#[cfg(all(test, unix))]
mod resume_hook_dispatch_tests {
    use super::*;
    use ddg_agents_proto::{
        frame::{CONTROL_CHANNEL, Frame, FrameKind, HEADER_LEN, decode_header},
        host::FEATURE_AGENT_RESUME_V1,
        rpc::{Request, Response, RpcError},
    };
    use ddg_agents_transport::HostTransport;
    use std::fs;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };

    type Step = (
        &'static str,
        Option<serde_json::Value>,
        std::result::Result<serde_json::Value, RpcError>,
    );

    async fn exercise(command: &str, tty: bool, feature: bool, steps: Vec<Step>) -> Result {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("h.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let host = HostProfile {
            id: "target".into(),
            transport: HostTransport::Local {
                sock_path: Some(sock.display().to_string()),
            },
            expected_host_id: Some("mock-host".into()),
            ..HostProfile::local_default()
        };
        let path = dir.path().join("hosts.json");
        fs::write(&path, json!({"schema_version": 1, "default_host_id": "local", "hosts": [HostProfile::local_default(), host]}).to_string()).unwrap();
        let provider = if command.contains("opencode") { "opencode" } else { "pi" };
        let preset = ddg_agents_transport::presets::find_agent_preset(provider)
            .unwrap()
            .to_profile();
        fs::write(
            dir.path().join("agents.json"),
            json!({"schema_version": 1, "default_agent_id": provider, "agents": [preset]}).to_string(),
        )
        .unwrap();
        let mut raw = vec![
            "--config".into(),
            path.display().to_string(),
            "-H".into(),
            "target".into(),
        ];
        raw.extend(command.split_ascii_whitespace().map(str::to_owned));
        let args = args::parse(&raw)?;
        if steps.is_empty() {
            return tokio::select! {
                result = dispatch(args, tty, false) => result,
                _ = listener.accept() => panic!("rejected command attempted to connect"),
                _ = tokio::time::sleep(Duration::from_secs(4)) => panic!("command did not fail promptly"),
            };
        }
        let server = async {
            let mut peer = BufReader::new(listener.accept().await.unwrap().0);
            let mut hello = String::new();
            peer.read_line(&mut hello).await.unwrap();
            let req: Request = serde_json::from_str(&hello).unwrap();
            assert_eq!(req.method, "hello");
            let mut features = vec!["agent_activity_v1"];
            if feature {
                features.push(FEATURE_AGENT_RESUME_V1);
            }
            let response = Response::ok(
                req.id,
                json!({"protocol_version": 1, "host_id": "mock-host", "conn_id": 1, "boot_generation": 1, "features": features}),
            );
            peer.write_all(
                format!("{response_json}\n", response_json = json!(response)).as_bytes(),
            )
            .await
            .unwrap();
            for (method, params, reply) in steps {
                let mut header = [0; HEADER_LEN];
                peer.read_exact(&mut header).await.unwrap();
                let (channel, kind, len) = decode_header(&header).unwrap();
                assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
                let mut bytes = vec![0; len];
                peer.read_exact(&mut bytes).await.unwrap();
                let req: Request = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(req.method, method);
                if let Some(params) = params {
                    assert_eq!(req.params, params);
                } else {
                    assert_eq!(req.params["executor"]["argv"][0], provider);
                }
                let reply = match reply {
                    Ok(value) => Response::ok(req.id, value),
                    Err(err) => Response::err(req.id, err),
                };
                let bytes = Frame::data(CONTROL_CHANNEL, serde_json::to_vec(&reply).unwrap())
                    .encode()
                    .unwrap();
                peer.write_all(&bytes).await.unwrap();
            }
            peer
        };
        let (result, _peer) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(dispatch(args, tty, false), server)
        })
        .await
        .unwrap_or_else(|_| panic!("mock timed out: {command}"));
        result
    }

    fn status(provider: &str, state: &str, approved: bool, auto: bool) -> serde_json::Value {
        json!({"auto_link_future_detected": auto, "providers": [{"provider":provider, "state": state, "approved": approved, "supports_auto_resume": true}]})
    }

    #[tokio::test]
    async fn approved_and_auto_link_hooks_are_ensured_before_all_interactive_spawns() {
        for (command, spawn, approved, provider) in [
            ("run opencode --new-room -- --session ses_fixture", "host.room_create", true, "opencode"),
            ("room create --agent opencode", "host.room_create", false, "opencode"),
            (
                "session create --room rm_00000000000000000000000001 --agent pi",
                "host.tab_create",
                true,
                "pi",
            ),
            (
                "session split ses_00000000000000000000000001 --agent pi",
                "host.tab_split",
                true,
                "pi",
            ),
        ] {
            let err = exercise(
                command,
                true,
                true,
                vec![
                    (
                        "host.resume_hooks_status",
                        Some(json!({})),
                        Ok(status(provider, "not_installed", approved, !approved)),
                    ),
                    (
                        "host.resume_hooks_install",
                        Some(json!({"providers":[provider], "grant_consent":false})),
                        Ok(status(provider, "installed", approved, !approved)),
                    ),
                    (
                        spawn,
                        None,
                        Err(RpcError::invalid_params("mock spawn reached")),
                    ),
                ],
            )
            .await
            .unwrap_err();
            assert_eq!(err.message, "mock spawn reached");
        }
    }

    #[tokio::test]
    async fn hook_failures_and_ineligible_launches_do_not_stop_create() {
        for (command, tty, feature, hook_status, install) in [
            ("room create --agent pi", true, false, None, false),
            ("room create --agent pi -- -p", true, true, None, false),
            ("room create --agent pi --json", true, true, None, false),
            ("room create --agent pi", false, true, None, false),
            ("room create -- pi", true, true, None, false),
            ("run --bg", true, true, None, false),
            (
                "session create --background --agent pi",
                true,
                true,
                None,
                false,
            ),
            (
                "room create --agent pi",
                true,
                true,
                Some(Err(RpcError::permission_denied("private fixture text"))),
                false,
            ),
            (
                "room create --agent pi",
                true,
                true,
                Some(Ok(status("pi", "not_installed", false, false))),
                false,
            ),
            (
                "room create --agent pi",
                true,
                true,
                Some(Ok(status("pi", "installed", true, false))),
                false,
            ),
            (
                "room create --agent pi",
                true,
                true,
                Some(Ok(status("pi", "not_installed", true, false))),
                true,
            ),
        ] {
            let mut steps = Vec::new();
            if let Some(reply) = hook_status {
                steps.push(("host.resume_hooks_status", Some(json!({})), reply));
            }
            if install {
                steps.push((
                    "host.resume_hooks_install",
                    Some(json!({"providers":["pi"], "grant_consent":false})),
                    Err(RpcError::permission_denied("private fixture text")),
                ));
            }
            let spawn = if command.starts_with("room") {
                "host.room_create"
            } else {
                "host.tab_create"
            };
            steps.push((
                spawn,
                None,
                Err(RpcError::invalid_params("mock spawn reached")),
            ));
            let err = exercise(command, tty, feature, steps).await.unwrap_err();
            assert_eq!(err.message, "mock spawn reached");
        }
    }

    #[tokio::test]
    async fn explicit_hook_commands_send_only_confirmed_mutations_to_selected_host() {
        assert_eq!(
            exercise(
                "agent resume-hooks install opencode --auto-link --json",
                false,
                true,
                vec![]
            )
            .await
            .unwrap_err()
            .code,
            "approval_required"
        );
        for command in [
            "install ../pi --yes",
            "uninstall PI",
            "install agy --yes",
            "status -H all",
            "status pi",
            "uninstall --auto-link",
        ] {
            assert_eq!(
                exercise(
                    &format!("agent resume-hooks {command}"),
                    false,
                    true,
                    vec![]
                )
                .await
                .unwrap_err()
                .code,
                "invalid_params"
            );
        }
        for (command, method, params) in [
            ("status --json", "host.resume_hooks_status", json!({})),
            (
                "install opencode --yes --json",
                "host.resume_hooks_install",
                json!({"providers":["opencode"], "grant_consent":true}),
            ),
            (
                "install --auto-link --yes --json",
                "host.resume_hooks_install",
                json!({"providers":[], "grant_consent":true, "auto_link_future_detected":true}),
            ),
            (
                "uninstall opencode --revoke --json",
                "host.resume_hooks_uninstall",
                json!({"providers":["opencode"], "revoke_consent":true}),
            ),
        ] {
            exercise(
                &format!("agent resume-hooks {command}"),
                false,
                true,
                vec![(method, Some(params), Ok(status("opencode", "installed", true, false)))],
            )
            .await
            .unwrap();
        }
    }
}

fn config_path(args: &Args<'_>) -> Result<PathBuf> {
    Ok(match &args.config {
        Some(path) if path.is_relative() => std::env::current_dir()?.join(path),
        Some(path) => path.clone(),
        None => HostsConfig::default_path()?,
    })
}

fn load_config(path: &Path) -> Result<HostsConfig> {
    load_config_for_selector(path, None)
}

fn load_config_for_selector(path: &Path, selector: Option<&str>) -> Result<HostsConfig> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HostsConfig::default()),
        Err(e) => return Err(e.into()),
    };
    let (config, retired) = HostsConfig::from_bytes_with_retired(&bytes)
        .map_err(|_| Error::new("invalid_config", "invalid hosts.json or duplicate profiles"))?;
    if let Some(id) = selector
        && ddg_agents_transport::mesh_operator::is_machine_id(id)
        && (config.find(id).is_some() || retired.contains(&id.to_ascii_lowercase()))
    {
        return Err(Error::usage("ambiguous device ID; use cloud:<machine-id>"));
    }
    Ok(config)
}

async fn load_selected_config(args: &Args<'_>, path: &Path) -> Result<HostsConfig> {
    let mut config = load_config_for_selector(path, args.host)?;
    if let Some(id) = args.host.and_then(cloud_id) {
        let (profile, dial) = mesh::discover_profile(id).await?;
        config.hosts.push(profile.clone());
        let _ = mesh::SELECTED_CLOUD_DIAL.try_with(|selected| {
            selected.replace(Some((profile, dial)));
        });
    }
    Ok(config)
}

fn cloud_id(selector: &str) -> Option<&str> {
    selector.strip_prefix("cloud:").or_else(|| {
        ddg_agents_transport::mesh_operator::is_machine_id(selector).then_some(selector)
    })
}

fn profile<'a>(config: &'a HostsConfig, id: &str) -> Result<&'a HostProfile> {
    let cloud;
    let id = if let Some(machine) = cloud_id(id) {
        cloud = format!("cloud:{machine}");
        &cloud
    } else {
        id
    };
    config.find(id).ok_or_else(|| {
        Error::new(
            "host_not_found",
            format!("unknown machine profile: {}", cell(id)),
        )
    })
}

fn selected<'a>(args: &Args<'_>, config: &'a HostsConfig) -> Result<&'a HostProfile> {
    profile(config, args.host.unwrap_or(&config.default_host_id))
}

async fn connect(
    profile: &HostProfile,
) -> std::result::Result<(Arc<HostClient>, mpsc::UnboundedReceiver<HostEvent>), DialError> {
    let connected = tokio::time::timeout(
        CONNECT_TIMEOUT,
        async {
            if matches!(profile.transport, ddg_agents_transport::HostTransport::CloudMesh { .. }) {
                mesh::connect(profile).await.map_err(|error| DialError::new(DialErrorKind::Unavailable, error.message))
            } else {
                HostClient::connect_once(profile.clone(), "ddg-cli").await
            }
        },
    )
    .await
    .map_err(|_| DialError::new(DialErrorKind::Unavailable, "connection timed out"))??;
    if let Ok(Some(provider)) = agent::CREATE_HOOK.try_with(|pending| pending.take().1) {
        agent::ensure_resume_hook(&connected.0, provider).await;
    }
    Ok(connected)
}

#[derive(Serialize)]
struct HostError {
    host: String,
    status: &'static str,
    error: Error,
}

struct CatalogSnapshot {
    profile: HostProfile,
    catalog: Catalog,
    activities: Vec<TabActivity>,
}

async fn snapshot(profile: HostProfile) -> std::result::Result<CatalogSnapshot, HostError> {
    let host = profile.id.clone();
    let (client, _events) = connect(&profile).await.map_err(|error| HostError {
        host: host.clone(),
        status: output::dial_status(error.kind),
        error: error.into(),
    })?;
    let result = client.catalog_subscribe().await;
    client.close();
    let result = result.map_err(|error| HostError {
        host,
        status: "unavailable",
        error: error.into(),
    })?;
    Ok(CatalogSnapshot {
        profile,
        catalog: result.catalog,
        activities: result.activities,
    })
}

async fn snapshots(
    args: &Args<'_>,
    config: &HostsConfig,
) -> Result<(Vec<CatalogSnapshot>, Vec<HostError>)> {
    let all = args.host.map_or(args.action == Action::Overview, |id| {
        id.trim().eq_ignore_ascii_case("all")
    });
    if !all {
        return snapshot(selected(args, config)?.clone())
            .await
            .map(|value| (vec![value], Vec::new()))
            .map_err(|error| error.error);
    }
    let mut jobs = JoinSet::new();
    for (idx, profile) in config.hosts.iter().cloned().enumerate() {
        jobs.spawn(async move { (idx, snapshot(profile).await) });
    }
    let results = ordered(jobs).await?;
    let (mut snapshots, mut errors) = (Vec::new(), Vec::new());
    for result in results {
        match result {
            Ok(value) => snapshots.push(value),
            Err(error) => errors.push(error),
        }
    }
    Ok((snapshots, errors))
}

async fn ordered<T: Send + 'static>(mut jobs: JoinSet<(usize, T)>) -> Result<Vec<T>> {
    let mut results = Vec::new();
    while let Some(job) = jobs.join_next().await {
        results.push(job.map_err(|_| Error::new("internal", "host task did not complete"))?);
    }
    results.sort_unstable_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, value)| value).collect())
}

fn partial_errors(out: Output, errors: &[HostError]) {
    if !out.0 {
        for e in errors {
            eprintln!(
                "ddg: {}: {} ({})",
                output::diagnostic(&e.host),
                e.error.message,
                e.status
            );
        }
    }
}

fn running(tabs: &[TabRecord]) -> usize {
    tabs.iter()
        .filter(|tab| matches!(tab.runtime, TabRuntimeState::Running { .. }))
        .count()
}

fn room_name(room: &RoomRecord) -> &str {
    room.name.as_deref().unwrap_or(&room.auto_name)
}

async fn overview(args: &Args<'_>, config: &HostsConfig, out: Output) -> Result {
    let (snapshots, errors) = snapshots(args, config).await?;
    let mut hosts = Vec::new();
    let mut rooms = Vec::new();
    let mut sessions = Vec::new();
    let mut host_rows = Vec::new();
    for snapshot in &snapshots {
        let host_rooms = room::rows(snapshot, false);
        let host_sessions = session::rows(snapshot, false, None);
        let count = host_rooms.len();
        let running = host_rooms.iter().map(|r| r.running).sum::<usize>();
        host_rows.push([
            snapshot.profile.id.clone(),
            snapshot.profile.label.clone(),
            "connected".into(),
            snapshot.catalog.host_id.clone(),
            count.to_string(),
            running.to_string(),
        ]);
        hosts.push(json!({
            "host": snapshot.profile.id,
            "label": snapshot.profile.label,
            "status": "connected",
            "host_id": snapshot.catalog.host_id,
            "room_count": count,
            "running": running,
            "rooms": host_rooms,
            "sessions": host_sessions,
        }));
        rooms.extend(host_rooms);
        sessions.extend(host_sessions);
    }
    for e in &errors {
        host_rows.push([
            e.host.clone(),
            "-".into(),
            e.status.into(),
            "-".into(),
            "-".into(),
            "-".into(),
        ]);
    }
    partial_errors(out, &errors);
    out.show(&json!({"hosts": hosts, "errors": errors}), || {
        let mut text = table(
            ["HOST", "LABEL", "STATUS", "HOST_ID", "ROOMS", "RUNNING"],
            host_rows,
        );
        text.push_str(&room::render(&rooms));
        text.push_str(&session::render(&sessions));
        text
    })
}

struct ResolvedSize {
    cols: u16,
    rows: u16,
    default_size: bool,
}

fn dimensions(args: &Args<'_>) -> Result<ResolvedSize> {
    resolve_size(
        args.number("cols")?,
        args.number("rows")?,
        attach::measured_terminal_size(),
    )
}

fn resolve_size(
    cols: Option<u16>,
    rows: Option<u16>,
    measured: Option<(u16, u16)>,
) -> Result<ResolvedSize> {
    let default_size = cols.is_none() && rows.is_none() && measured.is_none();
    let base = measured.unwrap_or((80, 24));
    let (cols, rows) = (cols.unwrap_or(base.0), rows.unwrap_or(base.1));
    if cols == 0 || rows == 0 {
        return Err(Error::usage("cols and rows must be positive"));
    }
    Ok(ResolvedSize {
        cols,
        rows,
        default_size,
    })
}

#[test]
fn default_size_requires_both_fallback_axes() {
    for (cols, rows, measured, expected) in [
        (None, None, None, (80, 24, true)),
        (Some(80), Some(24), None, (80, 24, false)),
        (None, Some(24), None, (80, 24, false)),
        (Some(80), None, Some((100, 40)), (80, 40, false)),
        (None, None, Some((80, 24)), (80, 24, false)),
    ] {
        let size = resolve_size(cols, rows, measured).unwrap();
        assert_eq!((size.cols, size.rows, size.default_size), expected);
    }
    assert!(resolve_size(Some(0), None, None).is_err());
}

fn visible(room: &RoomRecord, include_hidden: bool) -> bool {
    include_hidden || room.visibility == RoomVisibility::Visible
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_uuid_collisions_are_rejected_before_cloud_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let id = "dada5c00-cc4a-495a-8330-a263a410ba11";
        for kind in ["local", "ssh", "container_ssh", "docker_exec"] {
            let bytes = serde_json::to_vec(&json!({
                "schema_version": 1, "default_host_id": "local", "hosts": [
                    HostProfile::local_default(),
                    {"id":id.to_ascii_uppercase(), "label":"Saved", "transport":{"kind":kind}}
                ]
            })).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(load_config_for_selector(&path, Some(id)).unwrap_err().code, "invalid_params");
            load_config_for_selector(&path, Some(&format!("cloud:{id}"))).unwrap();
            load_config_for_selector(&path, Some("dada5c00-cc4a-495a-8330-a263a410ba12")).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn selectors_never_redirect_old_or_cloud_targets_to_local() {
        let mut config = HostsConfig::default();
        let id = "dada5c00-cc4a-495a-8330-a263a410ba11";
        for target in ["old", id, "cloud:unknown"] {
            assert_eq!(profile(&config, target).unwrap_err().code, "host_not_found");
        }
        config.hosts.push(HostProfile {
            id: format!("cloud:{id}"),
            label: "Cloud".into(),
            expected_host_id: Some("pinned".into()),
            transport: ddg_agents_transport::HostTransport::CloudMesh {
                machine_id: id.into(), organization_id: "org".into(), cloud_origin: "origin".into(),
            },
        });
        assert_eq!(profile(&config, id).unwrap(), &config.hosts[1]);
        assert_eq!(profile(&config, &format!("cloud:{id}")).unwrap(), &config.hosts[1]);
        assert_eq!(profile(&config, "local").unwrap(), &config.hosts[0]);
    }

    #[test]
    fn skill_frontmatter_and_operator_commands() {
        let skill = include_str!("SKILL.md").replace("\r\n", "\n");
        let (meta, body) = skill
            .strip_prefix("---\n")
            .unwrap()
            .split_once("\n---\n")
            .unwrap();
        let description = meta.strip_prefix("name: ddg\ndescription: ").unwrap().to_lowercase();
        for term in ["ddg", "device", "room", "terminal", "agent", "browser", "annotation", "cloud", "service"] {
            assert!(description.contains(term), "missing from description: {term}");
        }
        for body in [body, include_str!("references/orchestration.md")] {
            let examples = body
                .split_once("```sh\n")
                .unwrap()
                .1
                .split_once("```")
                .unwrap()
                .0;
            for line in examples.lines() {
                let command = line.split_once(" | ").map_or(line, |(_, command)| command);
                let args = command
                    .strip_prefix("ddg ")
                    .unwrap()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                args::parse(&args).unwrap_or_else(|err| panic!("{line}: {}", err.message));
            }
        }
    }

    #[test]
    fn skill_covers_help_commands() {
        let manual = skill::manual(Some("all")).unwrap();
        let commands = args::HELP.split_once("Commands:\n").unwrap().1.split("\n\n").next().unwrap();
        for line in commands.lines().filter_map(|line| line.strip_prefix("  ")) {
            if !line.starts_with(|c: char| c.is_ascii_lowercase()) {
                continue;
            }
            // Expand grouped usage such as cloud machine status [--sync] | ls | unenroll.
            let line = line.replace("(a)", "").replace("(r)", "").replace("(s)", "").replace("(m)", "");
            let mut prefix = String::new();
            for (i, branch) in line.split('|').enumerate() {
                let words = branch.split_whitespace()
                    .take_while(|word| word.starts_with(|c: char| c.is_ascii_lowercase())
                        && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
                    .collect::<Vec<_>>();
                if words.is_empty() {
                    break;
                }
                let command = words.join(" ");
                let command = if i == 0 || prefix.is_empty() || command.starts_with(&prefix) {
                    command
                } else {
                    format!("{prefix}{command}")
                };
                let needle = format!("ddg {command}");
                assert!(manual.match_indices(&needle).any(|(start, _)| {
                    manual[start + needle.len()..].starts_with([' ', '\x60', '\n'])
                }), "missing from skill: {command}");
                // Verbs after browser live's positional IDs are arguments, not subcommands.
                if command == "browser live" {
                    break;
                }
                if i == 0 && words.len() > 1 {
                    prefix = format!("{} ", words[..words.len() - 1].join(" "));
                }
            }
        }
    }
}
