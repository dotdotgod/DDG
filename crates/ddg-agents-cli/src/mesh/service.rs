use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
};

use ddg_agents_transport::service_bridge::{run_browser, validate_services};
use tokio::sync::oneshot;

use crate::{Action, Args, Error, Output, Result};

fn error(message: impl AsRef<str>) -> Error {
    Error::new("service_unavailable", message)
}

fn caller_allowed(is_set: impl Fn(&str) -> bool) -> bool {
    ![
        "DDG_SESSION_TOKEN",
        "DDG_SESSION_ID",
        "DDG_HOST_SOCK",
        "DDG_TERMINAL_SOCK",
        "DDG_PLUGIN_CONTEXT_CWD",
    ]
    .into_iter()
    .any(is_set)
}

fn check_caller(args: &Args<'_>, tty: bool, is_set: impl Fn(&str) -> bool) -> Result {
    if !caller_allowed(is_set) {
        return Err(error(
            "service commands require an operator shell outside DDG sessions and plugins",
        ));
    }
    if args.host.is_some() || args.config.is_some() {
        return Err(Error::usage(
            "service commands take an explicit cloud:<machine-id>, not -H or --config",
        ));
    }
    if args.action == Action::ServiceBrowser && (!tty || args.json) {
        return Err(error(
            "browser approval requires stdin and stderr TTYs without --json",
        ));
    }
    Ok(())
}

pub(crate) async fn run(args: &Args<'_>, out: Output, tty: bool) -> Result {
    check_caller(args, tty, |name| env::var_os(name).is_some())?;
    let browser = args.action == Action::ServiceBrowser;
    let selector = args.pos[0];
    let machine_id = selector
        .strip_prefix("cloud:")
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::usage("expected cloud:<machine-id>"))?;
    let parent = args.pos[1];
    let generation = args.pos[2]
        .parse::<u64>()
        .map_err(|_| Error::usage("expected a numeric parent run generation"))?;
    let paths = if browser {
        Some((
            absolute_file(args.value("node"), "node")?,
            absolute_file(args.value("entry"), "entry")?,
        ))
    } else {
        None
    };
    let (mesh, selection, machines, index) = super::target(machine_id, None).await?;
    let machine = &machines[index];
    let target = mesh
        .service_target(&selection, machine, parent, generation)
        .map_err(super::err)?;
    let catalog = target.list().await.map_err(super::err)?;
    let Some((node, entry)) = paths else {
        return out.show(&catalog, || {
            catalog
                .iter()
                .map(|s| {
                    format!(
                        "{}\t{}\t{}\n",
                        s.service_id.escape_debug(),
                        s.protocol.escape_debug(),
                        s.port
                    )
                })
                .collect()
        });
    };
    let services = validate_services(&catalog, &args.pos[3..]).map_err(|err| {
        if err.kind() == io::ErrorKind::InvalidInput {
            Error::usage(err.to_string())
        } else {
            error(err.to_string())
        }
    })?;
    eprintln!(
        "Machine: {:?} ({selector:?})\nParent: {parent:?}\nRun generation: {generation}\nNode: {node:?}\nTrusted browser entry: {entry:?}",
        machine.display_name
    );
    for service in &services {
        eprintln!("  {} TCP {}", service.service_id, service.port);
    }
    eprint!(
        "Allow this browser to connect to exactly these services until it closes? Type 'approve': "
    );
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if answer.trim_end_matches(['\r', '\n']) != "approve" {
        return Err(error("service approval declined"));
    }
    let (cancel, stop) = oneshot::channel();
    let browser = run_browser(Some(target), services, node, entry, stop);
    tokio::pin!(browser);
    tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            let _ = cancel.send(());
            let result = browser.await;
            signal?;
            result.map_err(|err| error(err.to_string()))
        }
        result = &mut browser => result.map_err(|err| error(err.to_string())),
    }
}

fn absolute_file(value: Option<&str>, flag: &str) -> Result<PathBuf> {
    let path = value
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| Error::usage(format!("--{flag} requires an absolute path")))?;
    let path = path.canonicalize()?;
    if !path.is_file() {
        return Err(Error::usage(format!("--{flag} must refer to a file")));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_requires_operator_tty_without_json() {
        let argv = [
            "service",
            "browser",
            "cloud:machine",
            "ses_parent",
            "1",
            "svc_test",
            "--node",
            "/node",
            "--entry",
            "/entry",
        ]
        .map(str::to_owned);
        let mut args = crate::args::parse(&argv).unwrap();
        assert!(check_caller(&args, true, |_| false).is_ok());
        assert!(check_caller(&args, false, |_| false).is_err());
        args.json = true;
        assert!(check_caller(&args, true, |_| false).is_err());
        args.json = false;
        for marker in [
            "DDG_SESSION_ID",
            "DDG_SESSION_TOKEN",
            "DDG_HOST_SOCK",
            "DDG_TERMINAL_SOCK",
            "DDG_PLUGIN_CONTEXT_CWD",
        ] {
            assert!(check_caller(&args, true, |name| name == marker).is_err());
        }
        assert!(absolute_file(Some("relative"), "entry").is_err());
    }
}
