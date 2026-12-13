use crate::{Action, Args, Error, Output, Result};
use ddg_agents_cloud::{
    auth::Operator,
    client::Client,
    enrollment::Machine,
    origin::{OperatorKind, Origin, resolve_cloud_origin},
    store::Store,
};
use ddg_agents_os::ipc::connect_async;
use ddg_agents_proto::rpc::{JSONRPC_VERSION, Request, Response};
use ddg_agents_transport::{
    HostClient, HostEvent, HostProfile, mesh,
    mesh_operator::{MeshOperator, Selection, Status},
};
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn err(e: impl std::fmt::Display) -> Error {
    Error::new("mesh_unavailable", e.to_string())
}
fn mesh_error(e: ddg_agents_transport::mesh_operator::Error) -> Error {
    match e {
        ddg_agents_transport::mesh_operator::Error::JoinPendingRetryAfterExpiry { .. } => {
            Error::new("join_pending_retry_after_expiry", e.to_string())
        }
        _ => err(e),
    }
}
async fn operator(origin: Origin) -> Result<(Operator, MeshOperator)> {
    let state = ddg_agents_os::paths::state_dir()?;
    let run = ddg_agents_os::paths::run_dir()?;
    let store = Store::platform(state.clone()).await.map_err(err)?;
    operators(origin, store, run, state)
}

fn operators(
    origin: Origin,
    store: Store,
    run: PathBuf,
    state: PathBuf,
) -> Result<(Operator, MeshOperator)> {
    let cloud = Operator::new(Client::new(origin).map_err(err)?, store, OperatorKind::Cli);
    Ok((cloud.clone(), MeshOperator::new(cloud, run, state)))
}

pub(crate) async fn inventory(
    raw: Option<&str>,
) -> Result<Option<(MeshOperator, Selection, Vec<Machine>)>> {
    let origin = resolve_cloud_origin(raw).map_err(err)?;
    // Mesh discovery has no results without a selected organization. Don't
    // touch the OS keyring on ordinary local-only machine listings.
    let active_org = ddg_agents_os::paths::state_dir()?.join("mesh-active-org.json");
    match tokio::fs::symlink_metadata(active_org).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let (_, mesh) = operator(origin).await?;
    inventory_with(mesh).await
}

async fn inventory_with(mesh: MeshOperator) -> Result<Option<(MeshOperator, Selection, Vec<Machine>)>> {
    let Some(selection) = selection(&mesh).await? else {
        return Ok(None);
    };
    let Some(machines) = selected_inventory(&mesh, &selection).await? else {
        return Ok(None);
    };
    Ok(Some((mesh, selection, machines)))
}

async fn selected_inventory(
    mesh: &MeshOperator,
    selection: &Selection,
) -> Result<Option<Vec<Machine>>> {
    signed_out_is_none(mesh.inventory(selection).await.map(Some))
}

async fn selection(mesh: &MeshOperator) -> Result<Option<Selection>> {
    signed_out_is_none(mesh.selection().await)
}

fn signed_out_is_none<T>(
    result: std::result::Result<Option<T>, ddg_agents_transport::mesh_operator::Error>,
) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(value),
        Err(ddg_agents_transport::mesh_operator::Error::Cloud(
            ddg_agents_cloud::Error::SignedOut,
        )) => Ok(None),
        Err(e) => Err(err(e)),
    }
}

pub(crate) async fn discover_profile(id: &str) -> Result<HostProfile> {
    let (mesh, selection, machines) = inventory(None)
        .await?
        .ok_or_else(|| err("select an active organization with ddg cloud org use"))?;
    let machine = machines
        .iter()
        .find(|m| m.machine_id.to_string() == id)
        .ok_or_else(|| err("Cloud machine not found"))?;
    let (mut profile, _) = mesh.dial(&selection, machine).map_err(err)?;
    profile.id = format!("cloud:{id}");
    Ok(profile)
}

async fn target(
    id: &str,
    raw: Option<&str>,
) -> Result<(MeshOperator, Selection, Vec<Machine>, usize)> {
    let (mesh, selection, machines) = inventory(raw)
        .await?
        .ok_or_else(|| err("no active mesh organization"))?;
    let idx = machines
        .iter()
        .position(|m| m.machine_id.to_string() == id)
        .ok_or_else(|| err("Cloud machine not found"))?;
    let selection = mesh
        .activate(selection, "DDG CLI")
        .await
        .map_err(mesh_error)?;
    Ok((mesh, selection, machines, idx))
}

pub(crate) async fn connect(
    profile: &HostProfile,
) -> Result<(
    Arc<HostClient>,
    tokio::sync::mpsc::UnboundedReceiver<HostEvent>,
)> {
    let id = profile
        .id
        .strip_prefix("cloud:")
        .ok_or_else(|| err("invalid Cloud selector"))?;
    let (mesh, selection, machines, idx) = target(id, None).await?;
    let (mut current, dial) = mesh.dial(&selection, &machines[idx]).map_err(err)?;
    current.id = profile.id.clone();
    if current.transport != profile.transport
        || current.expected_host_id != profile.expected_host_id
    {
        return Err(err("Cloud machine identity changed"));
    }
    mesh.sync_routes(&selection, &machines).await.map_err(err)?;
    let result = HostClient::connect_mesh(current, "ddg-cli", &dial, false).await?;
    tokio::spawn(async move {
        let _ = mesh.report_events(&selection).await;
    });
    Ok(result)
}

async fn host_status(run: &Path) -> Result<Option<Value>> {
    // The shared Cloud admin helper maps every connect failure to host_not_running.
    tokio::time::timeout(Duration::from_secs(35), async {
        let mut stream = match connect_async(&run.join("host-admin.sock")).await {
            Ok(stream) => stream,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut request = serde_json::to_vec(&Request::new(1, "mesh.status", json!({})))?;
        request.push(b'\n');
        stream.write_all(&request).await?;
        let mut line = String::new();
        BufReader::new(stream)
            .take(16 * 1024)
            .read_line(&mut line)
            .await?;
        let invalid = || Error::new("invalid_response", "Invalid local mesh admin response");
        let response: Response = serde_json::from_str(&line).map_err(|_| invalid())?;
        if !line.ends_with('\n') || response.id != 1 || response.jsonrpc != JSONRPC_VERSION {
            return Err(invalid());
        }
        match (response.result, response.error) {
            (Some(host), None) if host["enabled"].is_boolean() => Ok(Some(host)),
            (None, Some(error)) => {
                // Use the RPC kind, not untrusted diagnostic text or custom codes.
                let error = ddg_agents_proto::rpc::RpcError::new(
                    error.data.kind,
                    "Local host rejected mesh status",
                    None,
                );
                Err(error.into())
            }
            _ => Err(invalid()),
        }
    })
    .await
    .map_err(|_| Error::new("cloud_admin_timeout", "Local mesh admin request timed out"))?
}

async fn operator_status(run: &Path) -> Result<Option<Status>> {
    let socket = run.join("mesh-operator.sock");
    // Sidecar IPC's Unavailable also covers timeouts, early EOF, and other failures.
    #[cfg(unix)]
    let endpoint = std::fs::symlink_metadata(&socket).map(|_| ());
    #[cfg(windows)]
    let endpoint = connect_async(&socket).await.map(drop);
    match endpoint {
        Ok(()) => mesh::call(&socket, "status", json!({}))
            .await
            .map(Some)
            .map_err(err),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(e)),
    }
}

async fn status(run: &Path, origin: Origin) -> Result<Value> {
    let (host, daemon) = tokio::join!(host_status(run), operator_status(run));
    let (host, daemon) = (host?, daemon?);
    if host.is_none() && daemon.is_none() {
        return Err(err(
            "neither the local host nor the mesh operator is running",
        ));
    }

    let mut selected = None;
    let mut peers = vec![];
    let mut proxy =
        json!({"state":if daemon.is_some() { "unknown" } else { "inactive" },"port":null});
    // A host-only or idle-operator query does not need Cloud credentials.
    if daemon.as_ref().is_some_and(|d| d.has_active_org) {
        let (_, mesh) = operator(origin).await?;
        selected = selection(&mesh).await?;
        if let Some(s) = &selected
            && let Some(machines) = selected_inventory(&mesh, s).await?
        {
            peers = machines
                .iter()
                .map(|m| json!({"machineId":m.machine_id,"label":m.display_name,"mesh":m.mesh}))
                .collect();
            if s.node.as_ref().is_some_and(|n| n.confirmed.is_some())
                && let Ok(urls) = mesh.sync_routes(s, &machines).await
                && let Some(port) = urls
                    .values()
                    .next()
                    .and_then(|url| url::Url::parse(url).ok())
                    .and_then(|url| url.port())
            {
                proxy = json!({"state":"available","port":port});
            }
        } else {
            selected = None;
        }
    }

    let daemon = match daemon {
        Some(status) => serde_json::to_value(status)?,
        None => json!({"state":"not_running"}),
    };
    Ok(
        json!({"daemon":daemon,"proxy":proxy,"operator":daemon,"previewProxy":proxy,
        "selection":selected,"host":host,"peers":peers}),
    )
}

pub(crate) async fn run(args: &Args<'_>, out: Output) -> Result {
    let raw = args.value("origin");
    let value = match args.action {
        Action::CloudOrgUse => {
            let (cloud, mesh) = operator(resolve_cloud_origin(raw).map_err(err)?).await?;
            let orgs = cloud.organizations().await.map_err(err)?;
            let org = orgs
                .iter()
                .find(|o| {
                    if args.pos[0] == "personal" {
                        o.kind == "personal"
                    } else {
                        o.id.to_string() == args.pos[0]
                    }
                })
                .ok_or_else(|| err("organization not found"))?;
            let selected = mesh.switch(org).await.map_err(mesh_error)?;
            json!({"organization":org,"epoch":selected.scope.epoch,"state":if org.kind == "team" {"inactive_team_org"} else {"active"}})
        }
        Action::MeshStatus => {
            let origin = resolve_cloud_origin(raw).map_err(err)?;
            status(&ddg_agents_os::paths::run_dir()?, origin).await?
        }
        Action::MeshEnable | Action::MeshDisable => {
            let origin = resolve_cloud_origin(raw).map_err(err)?;
            let method = if args.action == Action::MeshEnable {
                "mesh.enable"
            } else {
                "mesh.disable"
            };
            crate::cloud::admin(method, json!({"cloudOrigin":origin.as_str()})).await?
        }
        Action::PreviewExpose => {
            let port: u16 = args.pos[1]
                .parse()
                .map_err(|_| Error::usage("invalid local port"))?;
            crate::cloud::admin("mesh.expose", json!({"slug":args.pos[0],"port":port,"protocol":args.value("protocol").unwrap_or("http"),"label":args.value("label")})).await?
        }
        Action::PreviewUnexpose => {
            crate::cloud::admin("mesh.unexpose", json!({"slug":args.pos[0]})).await?
        }
        Action::PreviewLs => match args.host {
            None | Some("local") => {
                resolve_cloud_origin(raw).map_err(err)?;
                crate::cloud::admin("mesh.routes_list", json!({})).await?
            }
            Some(host) => {
                let id = host
                    .strip_prefix("cloud:")
                    .ok_or_else(|| Error::usage("expected -H cloud:<machine-id>"))?;
                let (mesh, selection, machines, idx) = target(id, raw).await?;
                let urls = mesh.sync_routes(&selection, &machines).await.map_err(err)?;
                let routes: Vec<_> = machines[idx]
                    .mesh
                    .iter()
                    .flat_map(|m| &m.routes)
                    .map(|r| json!({"route":r,"url":urls.get(&r.route.exposure_id.to_string())}))
                    .collect();
                json!({"routes":routes})
            }
        },
        Action::Forward => {
            let id = args.pos[0]
                .strip_prefix("cloud:")
                .ok_or_else(|| Error::usage("expected cloud:<machine-id>"))?;
            let port = args
                .value("local-port")
                .unwrap_or("0")
                .parse()
                .map_err(|_| Error::usage("invalid local port"))?;
            let (mesh, selection, machines, idx) = target(id, raw).await?;
            eprintln!(
                "TCP forwarding opens a loopback port without HTTP Origin or CSRF protection."
            );
            let (value, mut stream) = mesh
                .forward(&selection, &machines[idx], args.pos[1], port)
                .await
                .map_err(err)?;
            show(out, &value)?;
            let mut end = [0];
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                r = stream.read(&mut end) => { r?; },
                result = mesh.report_events(&selection) => { result.map_err(err)?; },
            }
            return Ok(());
        }
        _ => unreachable!(),
    };
    show(out, &value)
}

fn show(out: Output, value: &Value) -> Result {
    out.show(value, || {
        format!("{}\n", serde_json::to_string_pretty(value).unwrap())
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ddg_agents_os::ipc::LocalListener;
    use ddg_agents_proto::rpc::RpcError;
    use tokio::task::JoinHandle;

    fn reply(run: &Path, socket: &str, expected: Value, wire: String) -> JoinHandle<()> {
        let listener = LocalListener::bind(&run.join(socket))
            .unwrap()
            .into_tokio()
            .unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), expected);
            stream.get_mut().write_all(wire.as_bytes()).await.unwrap();
        })
    }

    fn host_reply(run: &Path, wire: String) -> JoinHandle<()> {
        reply(
            run,
            "host-admin.sock",
            json!(Request::new(1, "mesh.status", json!({}))),
            wire,
        )
    }

    fn operator_reply(run: &Path, wire: String) -> JoinHandle<()> {
        reply(
            run,
            "mesh-operator.sock",
            json!({"method":"status","params":{}}),
            wire,
        )
    }

    fn fixture_origin() -> Origin {
        resolve_cloud_origin(Some("https://fixture.invalid")).unwrap()
    }

    #[tokio::test]
    async fn signed_out_inventory_and_selection_make_no_cloud_requests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let raw = format!("http://{}", listener.local_addr().unwrap());
        let origin = resolve_cloud_origin(Some(&raw)).unwrap();
        // Even if a sidecar has an active org, this operator has no credentials.
        std::fs::write(root.join("mesh-active-org.json"), "not readable as selection").unwrap();
        let (_, mesh) = operators(origin, Store::fixture(root.join("secrets")), root.clone(), root).unwrap();
        assert!(selection(&mesh).await.unwrap().is_none());
        assert!(inventory_with(mesh).await.unwrap().is_none());
        assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn mesh_status_queries_host_and_operator_independently() {
        let host = json!({"enabled":true,"node":{"meshNodeId":"fixture-node","headscaleNodeId":"12","meshIp":"100.64.0.12"},
            "sidecar":{"activeStreams":1},"lease":{"verdict":"Active","leaseSeq":3},"routeRevision":3,"publishedRevision":3});
        let operator = json!({"state":"inactive","daemonBootId":"fixture-boot","epoch":7,"hasActiveOrg":false});
        for (has_host, has_operator) in [(true, false), (false, true), (true, true), (false, false)]
        {
            let dir = tempfile::tempdir().unwrap();
            let run = dir.path();
            let h = has_host.then(|| {
                host_reply(
                    run,
                    format!("{}\n", json!(Response::ok(json!(1), host.clone()))),
                )
            });
            let o = has_operator
                .then(|| operator_reply(run, format!("{}\n", json!({"result":operator}))));
            // No store is needed for host-only or idle operator status.
            let result = status(run, fixture_origin()).await;
            for task in [h, o].into_iter().flatten() {
                task.await.unwrap();
            }
            if !has_host && !has_operator {
                assert_eq!(result.unwrap_err().code, "mesh_unavailable");
                continue;
            }
            let value = result.unwrap();
            assert_eq!(
                value["host"],
                if has_host { host.clone() } else { Value::Null }
            );
            assert_eq!(
                value["daemon"],
                if has_operator {
                    operator.clone()
                } else {
                    json!({"state":"not_running"})
                }
            );
            assert_eq!(
                value["proxy"],
                json!({"state":if has_operator { "unknown" } else { "inactive" },"port":null})
            );
            assert_eq!(value["operator"], value["daemon"]);
            assert_eq!(value["previewProxy"], value["proxy"]);
            assert_eq!(value["selection"], Value::Null);
            assert_eq!(value["peers"], json!([]));
        }
    }

    #[tokio::test]
    async fn mesh_status_does_not_treat_bad_ipc_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let denied = json!(Response::err(
            json!(1),
            RpcError::permission_denied("must-not-echo-fixture-secret"),
        ));
        for (host_wire, code) in [
            ("garbage\n".into(), "invalid_response"),
            (format!("{denied}\n"), "permission_denied"),
        ] {
            let h = host_reply(run, host_wire);
            let o = operator_reply(run, "{\"result\":{\"state\":\"inactive\",\"daemonBootId\":\"fixture\",\"epoch\":1,\"hasActiveOrg\":false}}\n".into());
            let error = status(run, fixture_origin()).await.unwrap_err();
            assert_eq!(error.code, code);
            assert!(!error.message.contains("must-not-echo-fixture-secret"));
            h.await.unwrap();
            o.await.unwrap();
        }
        for operator_wire in ["{\"result\":{}}\n", "{\"error\":\"access_denied\"}\n", ""] {
            let h = host_reply(
                run,
                format!(
                    "{}\n",
                    json!(Response::ok(json!(1), json!({"enabled":false})))
                ),
            );
            let o = operator_reply(run, operator_wire.into());
            assert_eq!(
                status(run, fixture_origin()).await.unwrap_err().code,
                "mesh_unavailable"
            );
            h.await.unwrap();
            o.await.unwrap();
        }
    }
}
