use crate::{
    args::{Action, Args, placement_split},
    connect, session,
    output::{Error, Output, Result},
};
use ddg_agents_proto::host::{browser_live::*, view_control::*};
use ddg_agents_proto::host::{
    BROWSER_AGENT_FAILED, BrowserAgentRequest, BrowserAgentResult, BrowserAgentSendParams,
    BrowserPointerAction, BrowserPointerSendParams, DEFAULT_SPLIT_RATIO_BP,
    SplitAxis,
};

fn pointer_action(args: &Args<'_>) -> Result<BrowserPointerAction> {
    let invalid = || Error::usage("browser pointer coordinates must be numbers in [0, 1)");
    let action = BrowserPointerAction {
        click: args.action == Action::BrowserClick,
        x: args.pos[0].parse().map_err(|_| invalid())?,
        y: args.pos[1].parse().map_err(|_| invalid())?,
    };
    if !action.is_normalized() {
        return Err(invalid());
    }
    Ok(action)
}

fn agent_request(args: &Args<'_>) -> Result<BrowserAgentRequest> {
    use BrowserAgentRequest::*;
    let invalid = || Error::usage("invalid browser request arguments; see ddg --help");
    let request = match args.pos.as_slice() {
        ["screenshot"] => Screenshot {},
        ["dom"] => Dom { selector: None },
        ["dom", selector] => Dom { selector: Some((*selector).into()) },
        ["css", selector] => Css { selector: (*selector).into() },
        ["console"] => Console {},
        ["network"] => Network {},
        ["text", text] => Text { text: (*text).into() },
        ["key", key] => Key { key: (*key).into() },
        ["scroll", dx, dy] => Scroll {
            dx: dx.parse().map_err(|_| invalid())?,
            dy: dy.parse().map_err(|_| invalid())?,
        },
        _ => return Err(invalid()),
    };
    if !request.valid() { return Err(invalid()); }
    Ok(request)
}

fn live_action(args: &[&str]) -> Result<BrowserLiveAgentAction> {
    use BrowserLiveAgentAction::*;
    let invalid = || Error::usage("invalid browser live action; see ddg --help");
    let coordinate = |value: &str| value.parse::<f32>().ok()
        .filter(|value| value.is_finite() && *value >= 0.).ok_or_else(invalid);
    let action = match args {
        ["probe"] => Probe,
        ["screenshot"] => Screenshot,
        ["dom"] => Dom { selector: None },
        ["dom", selector] if !selector.trim().is_empty() => Dom { selector: Some((*selector).into()) },
        ["css", selector] if !selector.trim().is_empty() => Css { selector: (*selector).into() },
        ["navigate", url] => Navigate { url: (*url).into() },
        ["click", x, y] => Click { x: coordinate(x)?, y: coordinate(y)? },
        ["text", text] => Text { text: (*text).into() },
        ["key", key] => Key { key: (*key).into() },
        ["scroll", dx, dy] => Scroll { dx: dx.parse().map_err(|_| invalid())?, dy: dy.parse().map_err(|_| invalid())? },
        _ => return Err(invalid()),
    };
    if action.observation().is_some_and(|request| !request.valid()) { return Err(invalid()); }
    Ok(action)
}

pub async fn run(args: &Args<'_>, out: Output) -> Result {
    let (sock, session_token) = session::in_session_context().ok_or_else(|| Error {
        code: "missing_env".into(),
        message: "ddg browser must run inside the parent DDG agent session (missing DDG_SESSION_TOKEN or DDG_HOST_SOCK)".into(),
    })?;
    if args.action == Action::BrowserLive {
        let action = live_action(&args.pos[2..])?;
        let (client, _events) = connect(&session::session_host_profile(sock)).await?;
        if !client.supports_feature(FEATURE_BROWSER_LIVE_V1) {
            return Err(Error::new("host_update_required", "host does not advertise browser_live_v1"));
        }
        let observation = action.observation();
        if observation.is_some() && !client.supports_feature(FEATURE_BROWSER_LIVE_OBSERVATION_V1) {
            return Err(Error::new("host_update_required", "host does not advertise browser_live_observation_v1"));
        }
        let params = BrowserLiveAgentParams { room_id: args.pos[0].into(), tab_id: args.pos[1].into(), session_token, action };
        let reply: BrowserLiveAgentReply = client.call(BROWSER_LIVE_AGENT, serde_json::json!(params)).await?;
        if let Some(request) = observation {
            let result = match reply {
                BrowserLiveAgentReply::Observation { result } => serde_json::from_value::<BrowserAgentResult>(result)
                    .unwrap_or_else(|_| BrowserAgentResult::failure())
                    .checked(matches!(request, BrowserAgentRequest::Screenshot {})),
                _ => BrowserAgentResult::failure(),
            };
            if matches!(result, BrowserAgentResult::Error(_)) {
                return Err(Error::new("browser_request_failed", BROWSER_AGENT_FAILED));
            }
            return out.show(&result, || format!("{}\n", serde_json::to_string(&result).expect("serializable result")));
        }
        if matches!(&reply, BrowserLiveAgentReply::Observation { .. }) {
            return Err(Error::new("browser_request_failed", BROWSER_AGENT_FAILED));
        }
        return out.show(&reply, || match &reply {
            BrowserLiveAgentReply::Probe { origin, width, height } => format!("{}\t{width}x{height}\n", origin.as_deref().unwrap_or("about:blank")),
            BrowserLiveAgentReply::Applied { .. } => "applied\n".into(),
            BrowserLiveAgentReply::Observation { .. } => unreachable!("unexpected observation was rejected"),
        });
    }
    if args.action == Action::BrowserRequest {
        let request = agent_request(args)?;
        let screenshot = matches!(request, BrowserAgentRequest::Screenshot {});
        let (client, _events) = connect(&session::session_host_profile(sock)).await?;
        let result = client.browser_agent_request(BrowserAgentSendParams { session_token, request })
            .await?.checked(screenshot);
        if matches!(result, BrowserAgentResult::Error(_)) {
            return Err(Error { code: "browser_request_failed".into(), message: BROWSER_AGENT_FAILED.into() });
        }
        return out.show(&result, || format!("{}\n", serde_json::to_string(&result).expect("serializable result")));
    }
    let action = pointer_action(args)?;
    let (client, _events) = connect(&session::session_host_profile(sock)).await?;
    let result = client
        .browser_pointer_send(BrowserPointerSendParams {
            session_token,
            action,
        })
        .await?;
    out.show(&result, || "queued browser pointer action\n".into())
}

fn view_command(args: &Args<'_>) -> Result<ViewCommand> {
    let layout = || -> Result<ViewLayout> {
        if args.has("tab") {
            return Ok(ViewLayout::Tab);
        }
        if args.has("modal") {
            return Ok(ViewLayout::Modal);
        }
        let axis = if args.action == Action::BrowserOpen {
            placement_split(args.value("split"))
        } else {
            match args.value("split") {
                Some("horizontal") => Some(SplitAxis::Horizontal),
                Some("vertical") => Some(SplitAxis::Vertical),
                _ => None,
            }
        };
        if let Some(axis) = axis {
            Ok(ViewLayout::Split { axis, ratio_bp: args.number::<u16>("ratio")?.map_or(DEFAULT_SPLIT_RATIO_BP, |ratio| ratio * 100) })
        } else if args.has("background") || args.action == Action::BrowserOpen {
            Ok(ViewLayout::Background)
        } else {
            Ok(ViewLayout::Single)
        }
    };
    let id = || args.pos[0].to_owned();
    Ok(match args.action {
        Action::BrowserCreate => ViewCommand::Create { parent: args.string("parent"), url: args.string("url"), layout: layout()? },
        Action::BrowserOpen => ViewCommand::Create { parent: args.string("parent"), url: Some(id()), layout: layout()? },
        Action::BrowserLs => ViewCommand::List,
        Action::SessionFocus => ViewCommand::Focus { id: id() },
        Action::SessionLayout => ViewCommand::Layout { id: id(), layout: layout()? },
        Action::SessionBackground => ViewCommand::Background { id: id() },
        Action::SessionClose => ViewCommand::Close { id: id() },
        _ => unreachable!(),
    })
}

fn layout_label(layout: ViewLayout) -> String {
    match layout {
        ViewLayout::Single => "single".into(),
        ViewLayout::Tab => "tab".into(),
        ViewLayout::Modal => "modal".into(),
        ViewLayout::Background => "background".into(),
        ViewLayout::Split { axis, ratio_bp } => {
            let direction = if axis == SplitAxis::Horizontal { "right" } else { "bottom" };
            format!("split:{direction}:{ratio_bp}bp")
        }
    }
}

pub async fn run_control(args: &Args<'_>, out: Output) -> Result {
    let command = view_command(args)?;
    let (host, session_token) = if let Some((sock, token)) = session::in_session_context() {
        if args.host.is_some() || args.config.is_some() {
            return Err(Error::usage("inside DDG, view controls use the current session; omit --host and --config"));
        }
        (session::session_host_profile(sock), Some(token))
    } else {
        let config = crate::load_config(&crate::config_path(args)?)?;
        let host = crate::selected(args, &config).map_err(|e| {
            if args.host.is_some_and(|id| id.starts_with("cloud:")) {
                Error::new("unsupported_transport", "Cloud Browser requires service approval in DDG Native")
            } else { e }
        })?;
        if !matches!(host.transport, ddg_agents_transport::HostTransport::Local { .. }) {
            return Err(Error::new("unsupported_transport", "view controls require local DDG Native; open Cloud Browser in Native to approve services"));
        }
        (host.clone(), None)
    };
    let (client, _events) = connect(&host).await?;
    if !client.supports_feature(FEATURE_VIEW_CONTROL_V1) {
        return Err(Error::new("host_update_required", "host does not advertise view_control_v1"));
    }
    let v2 = client.supports_feature(FEATURE_VIEW_PLACEMENT_V2);
    let explicit = args.action == Action::BrowserOpen || args.has("tab") || args.has("modal");
    if explicit && !v2 {
        return Err(Error::new("host_update_required", "host does not advertise view_placement_v2"));
    }
    let method = if explicit || (v2 && args.action == Action::BrowserLs) {
        VIEW_CONTROL_RUN_V2
    } else {
        VIEW_CONTROL_RUN
    };
    let result: ViewControlResult = client.call(method, serde_json::json!(ViewControlParams { session_token, command })).await?;
    out.show(&result, || match &result {
        ViewControlResult::Browser { browser } => format!("{}\n", browser.id),
        ViewControlResult::Browsers { browsers } => browsers.iter()
            .map(|b| format!("{}\t{}\t{}\t{}\n", b.id, b.parent.session_id, b.parent.run_generation, layout_label(b.layout))).collect(),
        ViewControlResult::Changed { id } => format!("{id}\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::parse;

    #[test]
    fn view_control_flags_keep_placement_and_pty_split_distinct() {
        let words = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        let command = |s: &str| parse(&words(s)).and_then(|args| view_command(&args));
        assert!(matches!(
            command("--json browser create --url https://example.test --split vertical --ratio 15").unwrap(),
            ViewCommand::Create { layout: ViewLayout::Split { axis: ddg_agents_proto::host::SplitAxis::Vertical, ratio_bp: 1500 }, .. }
        ));
        assert!(matches!(command("session layout ses_test --single").unwrap(), ViewCommand::Layout { layout: ViewLayout::Single, .. }));
        assert!(matches!(command("browser create --background").unwrap(), ViewCommand::Create { layout: ViewLayout::Background, .. }));
        assert_eq!(parse(&words("session split ses_test --vertical --ratio 60")).unwrap().action, Action::SessionSplit);
        for input in [
            "browser create --background --split horizontal", "browser create --ratio 50",
            "browser create --split diagonal", "session layout ses_test", "session layout ses_test --single --split horizontal",
            "session layout ses_test --single --ratio 50", "session layout ses_test --split horizontal --ratio 86",
        ] {
            assert!(parse(&words(input)).is_err(), "{input}");
        }
    }

    #[test]
    fn browser_open_uses_explicit_placement_and_defaults_to_background() {
        for (flags, expected) in [
            (&[][..], ViewLayout::Background),
            (&["--background"][..], ViewLayout::Background),
            (&["--tab"][..], ViewLayout::Tab),
            (&["--modal"][..], ViewLayout::Modal),
            (&["--split", "right"][..], ViewLayout::Split { axis: SplitAxis::Horizontal, ratio_bp: 5000 }),
            (&["--split", "bottom"][..], ViewLayout::Split { axis: SplitAxis::Vertical, ratio_bp: 5000 }),
        ] {
            let words = ["browser", "open", "https://example.test"].into_iter().chain(flags.iter().copied())
                .map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(view_command(&parse(&words).unwrap()).unwrap(), ViewCommand::Create {
                parent: None, url: Some("https://example.test".into()), layout: expected,
            });
        }
        for invalid in ["browser open", "browser open https://example.test --tab --modal", "browser open https://example.test --split horizontal"] {
            assert!(parse(&invalid.split_whitespace().map(str::to_owned).collect::<Vec<_>>()).is_err(), "{invalid}");
        }
        let legacy = ["browser", "create"].map(str::to_owned);
        assert!(matches!(view_command(&parse(&legacy).unwrap()).unwrap(), ViewCommand::Create { layout: ViewLayout::Single, .. }));
    }

    #[test]
    fn browser_agent_commands_validate_mode_independent_argument_limits() {
        let parse_request = |args: &[&str]| {
            let words = args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            parse(&words).and_then(|args| agent_request(&args)).map(|r| serde_json::to_value(r).unwrap())
        };
        for (args, expected) in [
            (&["browser", "screenshot"][..], serde_json::json!({"kind":"screenshot"})),
            (&["browser", "dom"], serde_json::json!({"kind":"dom"})),
            (&["browser", "css", "main"], serde_json::json!({"kind":"css","selector":"main"})),
            (&["browser", "scroll", "-4096", "90"], serde_json::json!({"kind":"scroll","dx":-4096,"dy":90})),
            (&["browser", "text", "--", "--flag-shaped"], serde_json::json!({"kind":"text","text":"--flag-shaped"})),
        ] {
            assert_eq!(parse_request(args).unwrap(), expected);
        }
        for args in [
            &["browser", "css"][..], &["browser", "text", &"é".repeat(513)],
            &["browser", "dom", &"é".repeat(129)], &["browser", "key", "Escape+Shift"],
            &["browser", "scroll", "4097", "0"], &["browser", "console", "-H", "local"],
        ] {
            assert!(parse_request(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn browser_live_commands_are_typed_and_session_only() {
        let parse_live = |s: &str| {
            let words = s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
            let args = parse(&words)?;
            assert_eq!(args.action, Action::BrowserLive);
            live_action(&args.pos[2..])
        };
        let action = parse_live("browser live rm_example tab-1 scroll -20 5").unwrap();
        assert_eq!(serde_json::to_value(action).unwrap(), serde_json::json!({"op":"scroll","dx":-20,"dy":5}));
        assert!(parse_live("browser live rm_example tab-1 probe").is_ok());
        assert!(parse_live("browser live rm_example tab-1 probe -H local").is_err());
        for (suffix, expected) in [
            ("screenshot", serde_json::json!({"op":"screenshot"})),
            ("dom", serde_json::json!({"op":"dom"})),
            ("dom main", serde_json::json!({"op":"dom","selector":"main"})),
            ("css main", serde_json::json!({"op":"css","selector":"main"})),
        ] {
            let action = parse_live(&format!("browser live rm_example tab-1 {suffix}")).unwrap();
            assert_eq!(serde_json::to_value(action).unwrap(), expected);
        }
        assert!(parse_live("browser live rm_example tab-1 screenshot extra").is_err());
        assert!(parse_live("browser live rm_example tab-1 css").is_err());
        assert!(parse_live(&format!("browser live rm_example tab-1 dom {}", "é".repeat(129))).is_err());
        assert!(parse_live("browser live rm_example tab-1 click nan 3").is_err());
    }

    #[test]
    fn browser_pointer_commands_are_session_only_and_normalized() {
        let words = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        for (command, click) in [("move", false), ("click", true)] {
            let input = words(&format!("--json browser {command} 0 0.75"));
            let args = parse(&input).unwrap();
            assert_eq!(
                pointer_action(&args).unwrap(),
                BrowserPointerAction {
                    click,
                    x: 0.0,
                    y: 0.75
                }
            );
        }
        for input in [
            "browser click 1 0",
            "browser move nan 0",
            "browser click -0.1 0",
            "browser move 0 inf",
            "browser move 0",
            "browser click 0 0 -H local",
            "--config arbitrary browser move 0 0",
        ] {
            assert!(
                parse(&words(input))
                    .and_then(|args| pointer_action(&args))
                    .is_err(),
                "{input}"
            );
        }
    }
}
