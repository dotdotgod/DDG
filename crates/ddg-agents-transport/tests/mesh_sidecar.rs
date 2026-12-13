#![cfg(unix)]

use ddg_agents_transport::{mesh, mesh_operator::Status};
use serde_json::{Value, json};
use std::{net::TcpListener, path::PathBuf, process::Stdio, time::Duration};

// Explicit fixture only: never discover a live daemon or bind the product port.
#[ignore = "requires DDG_MESH_FIXTURE_BIN (a non-installed G1 build)"]
#[tokio::test]
async fn real_operator_ipc_switches_and_rejects_old_scope() {
    let binary = PathBuf::from(std::env::var_os("DDG_MESH_FIXTURE_BIN").unwrap());
    assert!(binary.is_absolute());
    let root = std::env::temp_dir().join(format!("mop-{}", std::process::id()));
    ddg_agents_os::fs::ensure_private_dir(&root).unwrap();
    let socket = root.join("mesh-operator.sock");
    let reservation = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let mut child = tokio::process::Command::new(binary)
        .arg("operator-serve")
        .arg("--run-dir")
        .arg(&root)
        .arg("--state-dir")
        .arg(&root)
        .arg("--preview-port")
        .arg(port.to_string())
        .env_clear()
        .env("HOME", &root)
        .env("TMPDIR", &root)
        .env("TS_LOGS_DIR", &root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status: Status = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Ok(status) = mesh::call(&socket, "status", json!({})).await {
                break status;
            }
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let org = "00000000-0000-0000-0000-000000000001";
    let account = "00000000-0000-0000-0000-000000000002";
    let origin = "https://fixture.invalid";
    let switch = |epoch, kind| json!({"expectedDaemonBootId":status.daemon_boot_id,"expectedEpoch":epoch,"cloudOrigin":origin,"accountId":account,"organizationId":org,"orgKind":kind});
    let personal: Status = mesh::call(&socket, "switch_org", switch(status.epoch, "personal"))
        .await
        .unwrap();
    assert_eq!(personal.state, "active");
    let team: Status = mesh::call(&socket, "switch_org", switch(personal.epoch, "team"))
        .await
        .unwrap();
    assert_eq!(team.state, "inactive_team_org");
    assert_eq!(team.epoch, personal.epoch + 1);
    assert_eq!(
        mesh::call::<Value>(&socket, "switch_org", switch(personal.epoch, "personal"))
            .await
            .unwrap_err(),
        mesh::Error::Stale
    );
    assert_eq!(mesh::call::<bool>(&socket, "activate_session", json!({"daemonBootId":status.daemon_boot_id,"epoch":personal.epoch,"cloudOrigin":origin,"accountId":account,"organizationId":org,"operatorSessionId":"00000000-0000-0000-0000-000000000003"})).await.unwrap_err(), mesh::Error::Stale);
    child.kill().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
