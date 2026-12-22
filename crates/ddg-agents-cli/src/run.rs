use crate::{
    agent,
    args::{Action, Args, placement_split},
    attach, config_path, connect, dimensions, session,
    output::{Error, Output, Result, cell, tab_error},
    selected,
};
use ddg_agents_proto::host::{
    Catalog, DEFAULT_SPLIT_RATIO_BP, RoomCreateParams, RoomVisibility, SessionCreateParams,
    SessionCreateResult, SessionMoveTarget, SessionSummary, TabCreateParams,
    view_control::{FEATURE_VIEW_PLACEMENT_V2, VIEW_CHILD_CREATE, ViewChildCreateParams, ViewLayout},
};
use ddg_agents_proto::rpc::error_code::TOKEN_INVALID;
use ddg_agents_transport::{HostClient, HostProfile};
use serde_json::json;

fn check_attach(background: bool, tty: bool, json: bool) -> Result {
    if !background && (!tty || json) {
        return Err(Error::usage("interactive attach requires a TTY; use --bg"));
    }
    Ok(())
}

fn caller_session(hello_host_id: &str, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    if env("DDG_HOST_ID").as_deref() == Some(hello_host_id) {
        // DDG_ROOM_ID is immutable even when a background session is promoted.
        env("DDG_SESSION_ID").filter(|id| !id.is_empty())
    } else {
        None
    }
}

fn caller_session_token(
    hello_host_id: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if env("DDG_HOST_ID").as_deref() == Some(hello_host_id) {
        env("DDG_SESSION_TOKEN").filter(|token| !token.is_empty())
    } else {
        None
    }
}

/// Only legacy unnamed, unscoped creates may fall back after token rejection.
pub(crate) async fn create_with_parent(
    client: &HostClient,
    params: &TabCreateParams,
    args: &Args<'_>,
) -> Result<Option<SessionSummary>> {
    let explicit_background = args.action == Action::Run && args.has("background");
    let env = |key: &str| std::env::var(key).ok();
    let invalid_token = || Error::new(TOKEN_INVALID, "invalid session token; rerun from an operator shell");
    let Some(hello) = client.hello() else { return Ok(None) };
    let token = if explicit_background
        && env("DDG_HOST_ID").as_deref() == Some(&hello.host_id)
        && (caller_session(&hello.host_id, env).is_some() || std::env::var_os("DDG_SESSION_TOKEN").is_some())
    {
        // A missing or malformed token in the current PTY is not an operator request.
        Some(std::env::var("DDG_SESSION_TOKEN").map_err(|_| invalid_token())?)
    } else {
        caller_session_token(&hello.host_id, env)
    };
    let Some(token) = token else { return Ok(None) };
    match client
        .session_create(SessionCreateParams {
            worktree_scope: params.worktree_scope.clone(),
            agent_profile: params.agent_profile.clone(),
            room_id: params.room_id.clone(),
            host_id: None,
            cwd: params.space_cwd.clone(),
            executor: Some(params.executor.clone()),
            name: params.name.clone(),
            title: params.title.clone(),
            idempotency_key: None,
            session_token: Some(token),
            // Let the host inherit any axis the caller did not explicitly set.
            cols: args.has("cols").then_some(params.cols),
            rows: args.has("rows").then_some(params.rows),
        })
        .await
    {
        Ok(result) => Ok(Some(result.session)),
        Err(error) => match error.data.code.as_deref() {
            Some(TOKEN_INVALID)
                if !explicit_background && params.name.is_none() && params.worktree_scope.is_none() => Ok(None),
            Some(TOKEN_INVALID) => Err(invalid_token()),
            _ => Err(error.into()),
        },
    }
}

fn current_visible_room<'a>(catalog: &'a Catalog, session_id: &str) -> Option<&'a str> {
    catalog
        .rooms
        .iter()
        .find(|room| {
            room.visibility == RoomVisibility::Visible
                && room.tabs.iter().any(|tab| tab.id == session_id)
        })
        .map(|room| room.id.as_str())
}

fn child_layout(args: &Args<'_>) -> Option<ViewLayout> {
    if args.has("tab") {
        Some(ViewLayout::Tab)
    } else if args.has("modal") {
        Some(ViewLayout::Modal)
    } else {
        placement_split(args.value("split")).map(|axis| ViewLayout::Split {
            axis,
            ratio_bp: DEFAULT_SPLIT_RATIO_BP,
        })
    }
}

async fn run_child(args: &Args<'_>, out: Output, layout: ViewLayout) -> Result {
    if args.host.is_some() || args.config.is_some() {
        return Err(Error::usage("explicit child placement uses the current session; omit --host and --config"));
    }
    let (sock, token) = session::in_session_context().ok_or_else(|| {
        Error::new("missing_env", "explicit child placement requires a managed DDG session")
    })?;
    let host = session::session_host_profile(sock);
    let size = dimensions(args)?;
    let launch = agent::resolve(&agent::load(args)?, args.pos.first().copied(), args, &host)?;
    let (client, _events) = connect(&host).await?;
    if !client.hello().is_some_and(|hello| {
        std::env::var("DDG_HOST_ID").ok().as_deref() == Some(hello.host_id.as_str())
    }) {
        return Err(Error::new("host_id_mismatch", "explicit child placement requires the current session's host"));
    }
    if !client.supports_feature(FEATURE_VIEW_PLACEMENT_V2) {
        return Err(Error::new("host_update_required", "host does not advertise view_placement_v2"));
    }
    let result: SessionCreateResult = client.call(VIEW_CHILD_CREATE, json!(ViewChildCreateParams {
        session_token: token,
        layout,
        cwd: launch.cwd,
        name: args.string("name"),
        agent_profile: launch.agent_profile,
        executor: launch.executor,
        cols: args.has("cols").then_some(size.cols),
        rows: args.has("rows").then_some(size.rows),
    })).await?;
    let session = result.session;
    out.show(&json!({
        "session_id": session.session_id,
        "room_id": session.room_id,
        "run_generation": session.run_generation,
        "parent_session_id": session.parent_session_id,
        "layout": layout,
    }), || format!("{}\n", cell(&session.session_id)))
}

pub async fn run(args: &Args<'_>, out: Output, tty: bool) -> Result {
    if let Some(layout) = child_layout(args) {
        return run_child(args, out, layout).await;
    }
    let background = args.has("bg") || args.has("background");
    check_attach(background, tty, args.json)?;
    let size = dimensions(args)?;
    let config = crate::load_selected_config(args, &config_path(args)?).await?;
    let host: &HostProfile = selected(args, &config)?;
    let launch = agent::resolve(&agent::load(args)?, args.pos.first().copied(), args, host)?;
    let (client, events) = connect(host).await?;
    let mut room_id = args.string("room");
    if !background
        && !args.has("new-room")
        && room_id.is_none()
        && let Some(hello) = client.hello()
        && let Some(session_id) = caller_session(&hello.host_id, |key| std::env::var(key).ok())
    {
        let subscription = client.catalog_subscribe().await?;
        room_id = current_visible_room(&subscription.catalog, &session_id).map(str::to_owned);
        if let Some(channel) = subscription.channel {
            client.detach_channel(channel);
        }
    }
    if !background
        && room_id
            .as_deref()
            .is_none_or(|id| ddg_agents_proto::id::parse_standard_room_id(id).is_ok())
        && let Some(provider) = agent::hook_provider(&launch)
    {
        agent::ensure_resume_hook(&client, provider).await;
    }
    let room_name = args.string("room-name");
    let in_new_room = !background && room_id.is_none();
    let name = args.string("name");
    let params = TabCreateParams {
        worktree_scope: None,
        source_tab_id: None,
        default_home_cwd: false,
        agent_profile: launch.agent_profile,
        request_id: None,
        room_id,
        background: false,
        space_cwd: launch.cwd,
        title: name.clone(),
        name,
        executor: launch.executor,
        cols: size.cols,
        rows: size.rows,
        default_size: size.default_size,
    };
    let session = create_with_parent(&client, &params, args).await?;
    let (id, promote) = if let Some(session) = session {
        (session.session_id, in_new_room)
    } else if in_new_room && params.name.is_none() {
        let room = client
            .room_create_with_agent(RoomCreateParams {
                default_home_cwd: false,
                agent_profile: params.agent_profile,
                request_id: None,
                name: room_name.clone(),
                space_cwd: params.space_cwd,
                executor: params.executor,
                cols: size.cols,
                rows: size.rows,
                default_size: size.default_size,
            })
            .await?
            .room;
        let tab = room
            .tabs
            .into_iter()
            .next()
            .ok_or_else(|| Error::new("internal", "created room has no session"))?;
        (tab.id, false)
    } else {
        // shortcut: room_create cannot name the first tab; promote after creating it.
        let result = client.tab_create_with_agent(params).await?;
        (result.tab.id, in_new_room)
    };
    if promote {
        client
            .tab_move(id.clone(), SessionMoveTarget::NewRoom { name: room_name })
            .await
            .map_err(|error| {
                let mut error = tab_error(error, &host.id);
                error.message.push_str(&format!(
                    "; could not confirm promotion of {} (check ddg session ls --include-hidden)",
                    cell(&id)
                ));
                error
            })?;
    }
    if background {
        return out.show(&json!({"session_id": id, "background": true}), || {
            format!("{}\tbackground\n", cell(&id))
        });
    }
    attach::run(&client, events, &id, false, false, 2000, out).await?;
    let config_hint = if args.config.is_some() {
        " (with the same --config)"
    } else {
        ""
    };
    eprintln!(
        "[ddg] detaching does not stop the session. If still running, reconnect: ddg -H {} session attach {}{config_hint}",
        cell(&host.id),
        cell(&id)
    );
    Ok(())
}

#[cfg(test)]
mod agent_and_run_logic {
    #[test]
    fn explicit_run_placement_is_distinct_from_attach_and_legacy_background() {
        for (flags, expected) in [
            (&["--tab"][..], Some(ViewLayout::Tab)),
            (&["--modal"][..], Some(ViewLayout::Modal)),
            (&["--split", "right"][..], Some(ViewLayout::Split {
                axis: ddg_agents_proto::host::SplitAxis::Horizontal, ratio_bp: 5000,
            })),
            (&["--split", "bottom"][..], Some(ViewLayout::Split {
                axis: ddg_agents_proto::host::SplitAxis::Vertical, ratio_bp: 5000,
            })),
            (&["--bg"][..], None),
        ] {
            let words = ["--json", "run", "pi"].into_iter().chain(flags.iter().copied())
                .map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(child_layout(&parse(&words).unwrap()), expected);
        }
        for invalid in ["run pi --modal --tab", "run pi --tab --background", "run pi --bg --split right", "run pi --tab --room rm_demo", "run pi --split vertical"] {
            assert!(parse(&invalid.split_whitespace().map(str::to_owned).collect::<Vec<_>>()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn foreign_host_does_not_even_read_the_session_token() {
        let foreign = |key: &str| match key {
            "DDG_HOST_ID" => Some("other-host".into()),
            _ => panic!("read a credential for a foreign host"),
        };
        assert_eq!(super::caller_session_token("this-host", foreign), None);
        let empty = |key: &str| {
            Some(
                if key == "DDG_HOST_ID" {
                    "this-host"
                } else {
                    ""
                }
                .into(),
            )
        };
        assert_eq!(super::caller_session_token("this-host", empty), None);
    }

    use super::*;
    use crate::args::parse;
    use ddg_agents_proto::host::ExecutorSpec;
    use ddg_agents_transport::agent::{AgentHostOverride, AgentProfile, AgentsConfig};

    #[test]
    fn launch_uses_default_and_only_profile_env_with_remote_cwd_precedence() {
        let mut config = AgentsConfig::default();
        let raw = ["run", "--bg", "--", "--fast"].map(str::to_owned);
        let args = parse(&raw).unwrap();
        let mut host = HostProfile::local_default();
        host.id = "remote".into();
        host.transport = ddg_agents_transport::HostTransport::CloudMesh {
            machine_id: "demo".into(), organization_id: "org".into(), cloud_origin: "origin".into(),
        };
        assert_eq!(
            agent::resolve(&config, None, &args, &host)
                .err()
                .unwrap()
                .code,
            "no_default_agent"
        );
        assert_eq!(
            agent::resolve(&config, Some("missing"), &args, &host)
                .err()
                .unwrap()
                .code,
            "agent_not_found"
        );
        config.default_agent_id = Some("pi".into());
        config.agents.push(AgentProfile {
            id: "pi".into(),
            label: "Pi".into(),
            argv: vec!["pi".into()],
            default_cwd: None,
            env: [("KEEP".into(), "profile".into())].into(),
            icon: None,
            host_overrides: Default::default(),
        });
        let launch = agent::resolve(&config, None, &args, &host).unwrap();
        assert_eq!(launch.agent_profile.as_deref(), Some("pi"));
        assert_eq!(launch.cwd, None);
        // An exact match rejects any inherited env, including OPENAI_API_KEY and DDG_SESSION_TOKEN.
        assert_eq!(
            launch.executor,
            ExecutorSpec::Command {
                argv: vec!["pi".into(), "--fast".into()],
                env: [("KEEP".into(), "profile".into())].into(),
            }
        );
        let local = HostProfile::local_default();
        assert_eq!(
            agent::resolve(&config, None, &args, &local).unwrap().cwd,
            Some(
                std::env::current_dir()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
        config.agents[0].default_cwd = Some("/base".into());
        assert_eq!(
            agent::resolve(&config, None, &args, &host)
                .unwrap()
                .cwd
                .as_deref(),
            Some("/base")
        );
        config.agents[0].host_overrides.insert(
            "remote".into(),
            AgentHostOverride {
                argv: Some(vec!["remote-pi".into()]),
                cwd: Some("/override".into()),
                env: [("KEEP".into(), None)].into(),
            },
        );
        assert_eq!(
            agent::resolve(&config, None, &args, &host)
                .unwrap()
                .cwd
                .as_deref(),
            Some("/override")
        );
        let raw = ["run", "PI", "--bg", "--cwd=/explicit", "--", "--fast"].map(str::to_owned);
        let launch = agent::resolve(&config, Some("PI"), &parse(&raw).unwrap(), &host).unwrap();
        assert_eq!(launch.cwd.as_deref(), Some("/explicit"));
        assert_eq!(
            launch.executor,
            ExecutorSpec::Command {
                argv: vec!["remote-pi".into(), "--fast".into()],
                env: Default::default(),
            }
        );
    }

    #[test]
    fn uses_live_visible_room_for_promoted_session_and_not_a_foreign_host() {
        use serde_json::json;
        let session = "ses_aaaaaaaaaaaaaaaaaaaaaaaaaa";
        let env = |key: &str| match key {
            "DDG_HOST_ID" => Some("live".into()),
            "DDG_SESSION_ID" => Some(session.into()),
            "DDG_ROOM_ID" => Some("rm_bg_original".into()),
            _ => None,
        };
        let mut catalog = Catalog::empty("live");
        catalog.rooms.push(serde_json::from_value(json!({
            "id": "rm_promoted", "kind": "standard", "visibility": "visible", "auto_name": "live",
            "tabs": [{ "id": session, "run_generation": 1, "runtime": {"state": "running", "pty_id": 1, "pid": 2} }],
        })).unwrap());
        let caller = caller_session("live", env).unwrap();
        assert_eq!(current_visible_room(&catalog, &caller), Some("rm_promoted"));
        assert_eq!(caller_session("other", env), None);
        assert_eq!(current_visible_room(&catalog, "ses_missing"), None);
        catalog.rooms[0].visibility = RoomVisibility::Hidden;
        assert_eq!(current_visible_room(&catalog, &caller), None);
    }

    #[test]
    fn interactive_run_requires_tty_non_json_unless_background() {
        for (bg, tty, json) in [
            (false, false, false),
            (false, true, true),
            (false, false, true),
        ] {
            let error = check_attach(bg, tty, json).unwrap_err();
            assert_eq!(error.code, "invalid_params");
            assert_eq!(error.message, "interactive attach requires a TTY; use --bg");
        }
        assert!(check_attach(false, true, false).is_ok());
        assert!(check_attach(true, false, true).is_ok());
    }
}
