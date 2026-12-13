//! A lease check binds the exact bearer generation to the sidecar's request clock.
use ddg_agents_cloud::{ApiCode, Error, enrollment::MeshCredential, mesh::Lease};
use ddg_agents_transport::mesh;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Begin {
    host_boot_id: String,
    request_started_at_monotonic: u64,
    active_streams: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
enum Verdict {
    Active,
    TransientError,
    DefinitiveRevoked,
}

fn verdict(reply: ddg_agents_cloud::Result<Lease>, node: Uuid) -> (Verdict, Vec<String>) {
    match reply {
        Ok(lease) if !lease.active || lease.mesh_node_id != Some(node) => {
            (Verdict::DefinitiveRevoked, vec![])
        }
        Ok(lease) if lease.lease_ttl_seconds == 30 => {
            (Verdict::Active, lease.allowed_operator_keys)
        }
        Err(Error::Api {
            status: 401,
            code: ApiCode::MachineRevoked,
        }) => (Verdict::DefinitiveRevoked, vec![]),
        _ => (Verdict::TransientError, vec![]),
    }
}

async fn refresh(
    socket: &Path,
    credential: &MeshCredential,
    node: Uuid,
    seq: u64,
) -> Result<(Begin, Verdict), mesh::Error> {
    let begin: Begin = mesh::call(socket, "begin_lease", json!({})).await?;
    let reply = tokio::time::timeout(Duration::from_secs(2), credential.lease())
        .await
        .unwrap_or(Err(Error::Transport));
    let (verdict, keys) = verdict(reply, node);
    if !mesh::call::<bool>(
        socket,
        "apply_lease",
        json!({
            "hostBootId": begin.host_boot_id,
            "credentialGeneration": credential.generation,
            "leaseSeq": seq,
            "requestStartedAtMonotonic": begin.request_started_at_monotonic,
            "verdict": verdict,
            "allowedOperatorKeys": keys,
        }),
    )
    .await?
    {
        return Err(mesh::Error::Denied);
    }
    Ok((begin, verdict))
}

/// Runs for one sidecar incarnation. Dropping the future also drops the subscription.
pub async fn run(
    socket: &Path,
    host: &ddg_agents_cloud::enrollment::Host,
    machine: Uuid,
    node: Uuid,
    diagnostics: tokio::sync::watch::Sender<Value>,
) -> Result<(), mesh::Error> {
    let (ok, mut events) = mesh::open::<bool>(
        socket,
        "subscribe_lease_requests",
        json!({}),
        Duration::from_secs(2),
    )
    .await?;
    if !ok {
        return Err(mesh::Error::Denied);
    }
    let mut event = Box::pin(mesh::event::<Value>(&mut events));
    for seq in 1..=u64::MAX {
        let credential = host
            .mesh_credential(machine)
            .await
            .map_err(|_| mesh::Error::Unavailable)?;
        let started = tokio::time::Instant::now();
        let (begin, verdict) = refresh(socket, &credential, node, seq).await?;
        diagnostics.send_replace(json!({"verdict":verdict,"credentialGeneration":credential.generation,"leaseSeq":seq,"requestStartedAtMonotonic":begin.request_started_at_monotonic}));
        if verdict == Verdict::DefinitiveRevoked {
            return Err(mesh::Error::Denied);
        }
        let mut active = begin.active_streams > 0;
        let mut next_probe = started + Duration::from_secs(2);
        // Idle Cloud polling stays at 15s; local probes notice a fresh first dial.
        let received = loop {
            if active || next_probe >= started + Duration::from_secs(15) {
                next_probe = started + Duration::from_secs(if active { 2 } else { 15 });
            }
            tokio::select! {
                reply = &mut event => {
                    let frame = reply?.ok_or(mesh::Error::Unavailable)?;
                    if frame["event"] != "lease_refresh" || frame["hostBootId"] != begin.host_boot_id {
                        return Err(mesh::Error::Stale);
                    }
                    break true;
                }
                _ = tokio::time::sleep_until(next_probe) => {
                    if active || next_probe >= started + Duration::from_secs(15) { break false; }
                    let status: Begin = mesh::call(socket, "status", json!({})).await?;
                    if status.host_boot_id != begin.host_boot_id { return Err(mesh::Error::Stale); }
                    if status.active_streams > 0 { break false; }
                    active = false;
                    next_probe += Duration::from_secs(2);
                }
            }
        };
        if received {
            drop(event);
            event = Box::pin(mesh::event::<Value>(&mut events));
        }
    }
    Err(mesh::Error::Stale)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_echoes_sidecar_clock_and_rejects_stale_apply() {
        use crate::cloud_worker::tests::{fixture_dir, reply, seed_enrollment};
        use ddg_agents_cloud::{client::Client, enrollment::Host, origin::Origin, store::Store};
        use tokio::io::{AsyncWriteExt, BufReader};
        let dir = fixture_dir();
        let socket = dir.path().join("mesh-host.sock");
        let ipc = ddg_agents_os::ipc::LocalListener::bind(&socket)
            .unwrap()
            .into_tokio()
            .unwrap();
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Origin::parse(&format!("http://{}", http.local_addr().unwrap())).unwrap();
        let host = Host::new(
            Client::new(origin).unwrap(),
            Store::fixture(dir.path().canonicalize().unwrap()),
            "lease-fixture",
        )
        .unwrap();
        let machine = Uuid::from_u128(1);
        seed_enrollment(&host, &http, machine).await;
        let credential = host.mesh_credential(machine).await.unwrap();
        for (seq, old) in [(9, false), (8, true)] {
            let (result, ()) = tokio::join!(refresh(&socket, &credential, machine, seq), async {
                let (begin, _) = ipc.accept().await.unwrap();
                let mut begin = BufReader::new(begin);
                assert_eq!(
                    mesh::event::<Value>(&mut begin).await.unwrap().unwrap()["method"],
                    "begin_lease"
                );
                begin.write_all(b"{\"result\":{\"hostBootId\":\"fixture\",\"requestStartedAtMonotonic\":317,\"activeStreams\":1}}\n").await.unwrap();
                reply(&http, "GET /v1/host/mesh/lease", "200 OK", json!({"active":true,"meshNodeId":machine,"leaseTtlSeconds":30,"allowedOperatorKeys":[]})).await;
                let (apply, _) = ipc.accept().await.unwrap();
                let mut apply = BufReader::new(apply);
                assert_eq!(
                    mesh::event::<Value>(&mut apply).await.unwrap().unwrap(),
                    json!({"method":"apply_lease","params":{"hostBootId":"fixture","requestStartedAtMonotonic":317,"credentialGeneration":1,"leaseSeq":seq,"verdict":"Active","allowedOperatorKeys":[]}})
                );
                apply
                    .write_all(if old {
                        b"{\"error\":\"stale_context\"}\n"
                    } else {
                        b"{\"result\":true}\n"
                    })
                    .await
                    .unwrap();
            });
            if old {
                assert_eq!(result.err(), Some(mesh::Error::Stale));
            } else {
                assert_eq!(result.unwrap().1, Verdict::Active);
            }
        }
    }

    #[test]
    fn only_definitive_revocation_or_absent_incarnation_revokes() {
        let node = Uuid::from_u128(1);
        for (code, expected) in [
            (ApiCode::CredentialUnknown, Verdict::TransientError),
            (ApiCode::CredentialSuperseded, Verdict::TransientError),
            (ApiCode::MachineRevoked, Verdict::DefinitiveRevoked),
        ] {
            assert_eq!(
                verdict(Err(Error::Api { status: 401, code }), node),
                (expected, vec![])
            );
        }
        for (id, expected) in [
            (node, Verdict::Active),
            (Uuid::from_u128(2), Verdict::DefinitiveRevoked),
        ] {
            assert_eq!(
                verdict(
                    Ok(Lease {
                        active: true,
                        lease_ttl_seconds: 30,
                        mesh_node_id: Some(id),
                        allowed_operator_keys: vec![]
                    }),
                    node
                )
                .0,
                expected
            );
        }
    }
}
