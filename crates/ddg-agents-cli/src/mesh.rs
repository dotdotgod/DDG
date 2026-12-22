pub(crate) mod service;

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
    HostClient, HostEvent, HostProfile,
    mesh::OperatorDial,
    mesh_operator::{MeshOperator, Selection},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    io,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

tokio::task_local! {
    pub(crate) static SELECTED_CLOUD_DIAL: RefCell<Option<(HostProfile, OperatorDial)>>;
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::new("cloud_access_unavailable", e.to_string())
}
/// Cloud rows are optional only when listing machines without a Cloud selector.
async fn terminal_inventory() -> Result<Option<(MeshOperator, Selection, Vec<Machine>)>> {
    terminal_inventory_at(None).await
}

async fn terminal_inventory_at(raw: Option<&str>) -> Result<Option<(MeshOperator, Selection, Vec<Machine>)>> {
    let origin = resolve_cloud_origin(raw).map_err(err)?;
    let state = ddg_agents_os::paths::state_dir()?;
    let store = Store::platform(state).await.map_err(err)?;
    terminal_inventory_with(origin, store).await
}

async fn terminal_inventory_with(origin: Origin, store: Store) -> Result<Option<(MeshOperator, Selection, Vec<Machine>)>> {
    let cloud = Operator::new(Client::new(origin).map_err(err)?, store, OperatorKind::Cli);
    let mesh = MeshOperator::new(cloud.clone());
    let orgs = match cloud.organizations().await {
        Ok(orgs) => orgs,
        Err(ddg_agents_cloud::Error::SignedOut) => return Ok(None),
        Err(error) => return Err(err(error)),
    };
    let Some(org) = orgs.into_iter().find(|org| org.kind == "personal" && org.role == "owner") else {
        return Ok(None);
    };
    let selection = mesh.terminal_selection(&org).await.map_err(err)?;
    let machines = cloud.machines(org.id).await.map_err(err)?;
    Ok(Some((mesh, selection, machines)))
}

pub(crate) async fn discover_profile(id: &str) -> Result<(HostProfile, OperatorDial)> {
    let (mesh, selection, machines) = terminal_inventory().await?
        .ok_or_else(|| err("sign in to your personal Cloud organization"))?;
    let machine = machines
        .iter()
        .find(|m| m.machine_id.to_string().eq_ignore_ascii_case(id))
        .ok_or_else(|| err("Cloud machine not found"))?;
    mesh.terminal_dial(&selection, machine).map_err(err)
}

async fn target(
    id: &str,
    raw: Option<&str>,
) -> Result<(MeshOperator, Selection, Vec<Machine>, usize)> {
    let (mesh, selection, machines) = terminal_inventory_at(raw)
        .await?
        .ok_or_else(|| err("sign in to your personal Cloud organization"))?;
    let idx = machines
        .iter()
        .position(|m| m.machine_id.to_string().eq_ignore_ascii_case(id))
        .ok_or_else(|| err("Cloud machine not found"))?;
    Ok((mesh, selection, machines, idx))
}

fn selected_dial(profile: &HostProfile) -> Option<OperatorDial> {
    SELECTED_CLOUD_DIAL
        .try_with(|selected| {
            selected.borrow().as_ref().and_then(|(discovered, dial)| {
                (discovered == profile).then(|| dial.clone())
            })
        })
        .ok()
        .flatten()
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
    let (current, dial) = if let Some(dial) = selected_dial(profile) {
        (profile.clone(), dial)
    } else {
        let (mut current, dial) = discover_profile(id).await?;
        current.id = profile.id.clone();
        if current.transport != profile.transport
            || current.expected_host_id != profile.expected_host_id
        {
            return Err(err("Cloud machine identity changed"));
        }
        (current, dial)
    };
    // Reuse discovery, not authorization: connect_mesh still obtains a session-scoped grant.
    Ok(HostClient::connect_mesh(current, "ddg-cli", &dial, false).await?)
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
            (Some(host), None) if host["quicEnabled"].is_boolean() => Ok(Some(json!({
                "quicEnabled": host["quicEnabled"],
            }))),
            (None, Some(error)) => {
                // Use the RPC kind, not untrusted diagnostic text or custom codes.
                let error = ddg_agents_proto::rpc::RpcError::new(
                    error.data.kind,
                    "Local host rejected Cloud access status",
                    None,
                );
                Err(error.into())
            }
            _ => Err(invalid()),
        }
    })
    .await
    .map_err(|_| Error::new("cloud_admin_timeout", "Local Cloud access admin request timed out"))?
}

pub(crate) async fn run(args: &Args<'_>, out: Output) -> Result {
    let raw = args.value("origin");
    let value = match args.action {
        Action::MeshStatus => {
            resolve_cloud_origin(raw).map_err(err)?;
            let host = host_status(&ddg_agents_os::paths::run_dir()?).await?
                .ok_or_else(|| err("the local host is not running"))?;
            json!({"host": host})
        }
        Action::MeshEnable | Action::MeshDisable => {
            let origin = resolve_cloud_origin(raw).map_err(err)?;
            let method = if args.action == Action::MeshEnable { "mesh.quic_enable" } else { "mesh.quic_disable" };
            crate::cloud::admin(method, json!({"cloudOrigin":origin.as_str()})).await?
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

    #[tokio::test]
    async fn selected_dial_requires_the_exact_profile_and_command_scope() {
        use ddg_agents_transport::{HostTransport, mesh::Scope};

        let dir = tempfile::tempdir().unwrap();
        let origin = resolve_cloud_origin(Some("https://cloud.example")).unwrap();
        let selection = Selection {
            scope: Scope {
                cloud_origin: origin.as_str().into(),
                account_id: "00000000-0000-4000-8000-000000000001".into(),
                organization_id: "00000000-0000-4000-8000-000000000002".into(),
                operator_session_id: "00000000-0000-4000-8000-000000000003".into(),
            },
            org_kind: "personal".into(),
        };
        let mesh = MeshOperator::new(Operator::new(
            Client::new(origin).unwrap(),
            Store::fixture(dir.path().join("secrets")),
            OperatorKind::Cli,
        ));
        let machine = Machine {
            machine_id: "00000000-0000-4000-8000-000000000004".parse().unwrap(),
            organization_id: selection.scope.organization_id.parse().unwrap(),
            host_id: "pinned-host".into(),
            display_name: "test machine".into(),
            os: None,
            arch: None,
            host_version: None,
            created_at: String::new(),
            last_seen_at: None,
            contact_status: ddg_agents_cloud::enrollment::ContactStatus::Recent,
        };
        let (profile, dial) = mesh.terminal_dial(&selection, &machine).unwrap();
        SELECTED_CLOUD_DIAL
            .scope(RefCell::new(Some((profile.clone(), dial))), async {
                assert!(selected_dial(&profile).is_some());
                let mut changed = profile.clone();
                changed.expected_host_id = Some("different-host".into());
                assert!(selected_dial(&changed).is_none());

                let mut changed = profile.clone();
                changed.id.push('x');
                assert!(selected_dial(&changed).is_none());

                let mut changed = profile.clone();
                let HostTransport::CloudMesh { organization_id, .. } = &mut changed.transport else {
                    unreachable!();
                };
                organization_id.push('x');
                assert!(selected_dial(&changed).is_none());
            })
            .await;
        assert!(selected_dial(&profile).is_none());
    }

    #[tokio::test]
    async fn signed_out_inventory_makes_no_cloud_requests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let raw = format!("http://{}", listener.local_addr().unwrap());
        let origin = resolve_cloud_origin(Some(&raw)).unwrap();
        assert!(terminal_inventory_with(origin, Store::fixture(root.join("secrets"))).await.unwrap().is_none());
        assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn access_status_only_projects_consent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(host_status(dir.path()).await.unwrap().is_none());
        let expected = json!({"quicEnabled":true});
        let mut wire = expected.clone();
        wire["sidecar"] = json!("legacy-field");
        let host = host_reply(dir.path(), format!("{}\n", json!(Response::ok(json!(1), wire))));
        assert_eq!(host_status(dir.path()).await.unwrap(), Some(expected));
        host.await.unwrap();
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
            let error = host_status(run).await.unwrap_err();
            assert_eq!(error.code, code);
            assert!(!error.message.contains("must-not-echo-fixture-secret"));
            h.await.unwrap();
        }
    }
}
