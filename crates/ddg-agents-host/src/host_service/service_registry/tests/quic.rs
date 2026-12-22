use ddg_agents_mesh::{
    Error, Host, Lease, Stream,
    test_support::{LoopbackOperator, loopback_pair},
};
use serde_json::{Value, json};
use std::os::fd::AsFd;
use tokio::{io::unix::AsyncFd, sync::watch, task::JoinSet};

use super::*;
use crate::quic_listener;

struct Wire {
    mesh: Host,
    operator: LoopbackOperator,
    host: Arc<HostService>,
    consumer: Uuid,
    lease_live: Arc<AtomicBool>,
    stop: watch::Sender<bool>,
    tasks: JoinSet<()>,
}

impl Wire {
    async fn new(host: Arc<HostService>) -> Self {
        let (mesh, operator) = loopback_pair().await;
        Self {
            mesh,
            operator,
            host,
            consumer: Uuid::new_v4(),
            lease_live: Arc::new(AtomicBool::new(true)),
            stop: watch::channel(false).0,
            tasks: JoinSet::new(),
        }
    }

    async fn send(&mut self, op: &str, id: Option<&str>) -> Stream {
        self.send_for(PARENT, op, id).await
    }

    async fn connect(&mut self) -> Stream {
        let grant_id = Uuid::new_v4();
        let lease_live = self.lease_live.clone();
        let (renewal, live) = watch::channel(());
        let (client, authorized) = tokio::join!(self.operator.connect(grant_id), async {
            self.mesh
                .accept()
                .await
                .unwrap()
                .authorize(move |request| {
                    // Match production: the mesh renewal hook owns the only sender.
                    let _keep_alive = &renewal;
                    assert_eq!(request.grant_id, grant_id);
                    let allowed = lease_live.load(Relaxed);
                    async move {
                        allowed
                            .then(|| Lease {
                                operator_session_id: "test-operator".into(),
                                organization_id: "test-org".into(),
                                machine_id: "test-machine".into(),
                            })
                            .ok_or(())
                    }
                })
                .await
        });
        let (server, lease) = authorized.unwrap();
        let grant = OperatorGrant {
            lease,
            renewal: live,
            stop: self.stop.subscribe(),
        };
        let host = self.host.clone();
        self.tasks.spawn(async move {
            quic_listener::serve(host, server, grant).await;
        });
        client.unwrap()
    }

    async fn send_for(&mut self, parent: &str, op: &str, id: Option<&str>) -> Stream {
        let mut client = self.connect().await;
        let mut request =
            json!({"op":op,"parentSessionId":parent,"runGeneration":1,"consumerId":self.consumer});
        if let Some(id) = id {
            request["serviceId"] = json!(id);
        }
        let bytes = serde_json::to_vec(&request).unwrap();
        client.write_u8(0xFD).await.unwrap();
        client.write_u32(bytes.len() as u32).await.unwrap();
        client.write_all(&bytes).await.unwrap();
        client
    }

    async fn list(&mut self) -> Vec<Value> {
        let reply = response(&mut self.send("list", None).await).await;
        assert_eq!(reply["ok"], true);
        reply["services"].as_array().unwrap().clone()
    }

    async fn approve(&mut self, id: &str) -> Stream {
        let mut client = self.send("approve", Some(id)).await;
        assert_eq!(response(&mut client).await, json!({"ok":true}));
        client
    }

    async fn denied(&mut self, id: &str) {
        assert_eq!(
            response(&mut self.send("open", Some(id)).await).await,
            json!({"ok":false,"error":"denied"}),
        );
    }

    async fn open(&mut self, id: &str, listener: &TcpListener) -> (Stream, TcpStream) {
        let mut client = self.send("open", Some(id)).await;
        client.write_u8(b'a').await.unwrap();
        // Wait for the kernel accept queue to become readable without calling accept.
        {
            let fd = listener.as_fd().try_clone_to_owned().unwrap();
            // SAFETY: AsyncFd owns the duplicate, so it stays open and refers to
            // the same socket until deregistration on drop.
            let pending = unsafe { AsyncFd::register(fd) }.unwrap();
            let _readable = pending.readable().await.unwrap();
        }
        assert!(
            timeout(Duration::from_millis(35), client.read_u8())
                .await
                .is_err(),
            "Open replied before accept and reverse-tuple proof"
        );
        let (mut peer, _) = listener.accept().await.unwrap();
        assert_eq!(response(&mut client).await, json!({"ok":true}));
        assert_eq!(peer.read_u8().await.unwrap(), b'a');
        peer.write_u8(b'b').await.unwrap();
        assert_eq!(client.read_u8().await.unwrap(), b'b');
        (client, peer)
    }
}

async fn response(client: &mut Stream) -> Value {
    let len = client.read_u32().await.unwrap() as usize;
    assert!(len <= 65_536);
    let mut bytes = vec![0; len];
    client.read_exact(&mut bytes).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn id_for(services: &[Value], port: u16) -> &str {
    let id = services
        .iter()
        .find(|s| s["protocol"] == "tcp" && s["port"] == port)
        .expect("real TCP listener missing from List")["serviceId"]
        .as_str()
        .unwrap();
    let uuid = id.strip_prefix("svc_").unwrap();
    let parsed = Uuid::parse_str(uuid).unwrap();
    assert_eq!(parsed.get_version_num(), 4);
    assert_eq!(parsed.to_string(), uuid);
    id
}

async fn closed(client: &Stream) {
    assert!(matches!(
        client.closed().await,
        Error::Closed | Error::Revoked
    ));
}

#[tokio::test]
async fn retired_preview_prefix_closes_without_waiting_for_a_payload() {
    let f = Fixture::new(fixture_catalog()).await;
    let mut wire = Wire::new(f.host.clone()).await;
    let mut client = wire.connect().await;
    client.write_u8(0xFE).await.unwrap();
    timeout(Duration::from_secs(2), closed(&client)).await.unwrap();
}

#[tokio::test]
async fn real_quic_service_lifecycle() {
    timeout(Duration::from_secs(15), async {
        let mut catalog = fixture_catalog();
        let parent = &mut catalog.rooms[0].tabs[0];
        let pid = std::process::id();
        parent.runtime = TabRuntimeState::Running {
            pty_id: parent.pty_id.unwrap(),
            pid,
        };
        let parent = parent.clone();
        let f = Fixture::new(catalog).await;
        {
            let mut host = f.host.lock();
            host.ops.services.capture_root(&parent);
            assert_eq!(host.service_root(&Run::from(&parent)).unwrap().pid, pid);
        }
        let mut wire = Wire::new(f.host.clone()).await;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let sibling = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let services = wire.list().await;
        let id = id_for(&services, addr.port());
        let sibling_id = id_for(&services, sibling.local_addr().unwrap().port());
        wire.denied(id).await;

        let consent = wire.approve(id).await;
        let sibling_consent = wire.approve(sibling_id).await;
        let (client, mut peer) = wire.open(id, &listener).await;
        let (mut sibling_client, mut sibling_peer) = wire.open(sibling_id, &sibling).await;
        assert_eq!(
            response(&mut wire.send("revoke", Some(id)).await).await,
            json!({"ok":true})
        );
        within(async {
            tokio::join!(closed(&client), closed(&consent));
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        })
        .await;
        sibling_client.write_u8(42).await.unwrap();
        assert_eq!(sibling_peer.read_u8().await.unwrap(), 42);
        assert!(
            timeout(Duration::from_millis(35), sibling_consent.closed())
                .await
                .is_err()
        );

        let consent = wire.approve(id).await;
        let (client, mut peer) = wire.open(id, &listener).await;
        drop(listener);
        let rebound = TcpListener::bind(addr).await.unwrap();
        within(async {
            tokio::join!(closed(&client), closed(&consent));
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        })
        .await;
        wire.denied(id).await;
        let services = wire.list().await;
        assert!(!services.iter().any(|s| s["serviceId"] == id));
        let new_id = id_for(&services, addr.port());
        assert_ne!(new_id, id);
        wire.denied(new_id).await;

        let consent = wire.approve(new_id).await;
        let (client, mut peer) = wire.open(new_id, &rebound).await;
        wire.lease_live.store(false, Relaxed);
        // Allow the mesh renewal interval, then require both QUIC and TCP teardown.
        timeout(Duration::from_secs(5), async {
            tokio::join!(
                closed(&client),
                closed(&consent),
                closed(&sibling_client),
                closed(&sibling_consent)
            );
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(sibling_peer.read(&mut [0]).await.unwrap(), 0);
            while let Some(result) = wire.tasks.join_next().await {
                result.unwrap();
            }
        })
        .await
        .expect("lease loss did not stop approvals and relays");
        wire.mesh.close().await;
    })
    .await
    .expect("real QUIC service lifecycle deadline");
}

#[tokio::test]
async fn cooperative_datagram_handoff_and_revocation_on_real_quic() {
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        net::UnixStream,
    };

    async fn register(host: Arc<HostService>, token: &str) -> (BufReader<UnixStream>, Value) {
        let (adapter, server) = UnixStream::pair().unwrap();
        tokio::spawn(crate::server::handle_client(host, server));
        let mut adapter = BufReader::new(adapter);
        let request = json!({"jsonrpc":"2.0","id":1,"method":"host.service_datagram_register","params":{"sessionToken":token}});
        adapter
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        adapter.read_line(&mut line).await.unwrap();
        (adapter, serde_json::from_str(&line).unwrap())
    }

    timeout(Duration::from_secs(15), async {
        let mut catalog = fixture_catalog();
        let parent = &mut catalog.rooms[0].tabs[0];
        parent.runtime = TabRuntimeState::Running {
            pty_id: parent.pty_id.unwrap(),
            pid: std::process::id(),
        };
        let parent = parent.clone();
        let f = Fixture::new(catalog).await;
        let token = {
            let mut st = f.host.lock();
            st.ops.services.capture_root(&parent);
            st.tokens.issue(PARENT, 1).unwrap()
        };
        let (mut rejected, denied) = register(f.host.clone(), "invalid-token").await;
        assert!(denied["error"].is_object());
        assert_eq!(rejected.read(&mut [0]).await.unwrap(), 0);
        let mut wire = Wire::new(f.host.clone()).await;
        for end in ["revoke", "bad-size", "peer-eof", "client-cancel"] {
            let (mut adapter, registered) = register(f.host.clone(), &token).await;
            let id = registered["result"]["serviceId"].as_str().unwrap();
            assert!(
                wire.list()
                    .await
                    .iter()
                    .any(|s| s["serviceId"] == id && s["protocol"] == "datagram" && s["port"] == 0)
            );
            let wrong_parent = response(&mut wire.send_for(CHILD, "approve", Some(id)).await).await;
            assert_eq!(wrong_parent["error"], "denied");
            let denied = response(&mut wire.send("openDatagram", Some(id)).await).await;
            assert_eq!(denied["error"], "denied");
            let start = Instant::now();
            let consent = wire.approve(id).await;
            let approve = start.elapsed();
            assert_eq!(
                response(&mut wire.send("open", Some(id)).await).await["error"],
                "unsupported"
            );
            let open_start = Instant::now();
            let mut client = wire.send("openDatagram", Some(id)).await;
            assert_eq!(response(&mut client).await["ok"], true);
            let open = open_start.elapsed();
            assert_eq!(adapter.read_u8().await.unwrap(), 1);
            assert_eq!(
                response(&mut wire.send("openDatagram", Some(id)).await).await["error"],
                "denied"
            );
            let round_trip = Instant::now();
            client.write_all(&[0, 2, 7, 8]).await.unwrap();
            assert_eq!(adapter.read_u32().await.unwrap(), 0x0002_0708);
            adapter.write_all(&[0, 1, 3, 0, 0]).await.unwrap();
            assert_eq!(client.read_u16().await.unwrap(), 1);
            assert_eq!(client.read_u8().await.unwrap(), 3);
            eprintln!(
                "local QUIC datagram: approve={approve:?}; open={open:?}; framed RTT={:?}",
                round_trip.elapsed()
            );
            assert_eq!(client.read_u16().await.unwrap(), 0);
            match end {
                "revoke" => {
                    assert_eq!(
                        response(&mut wire.send("revoke", Some(id)).await).await["ok"],
                        true
                    );
                }
                "bad-size" => client.write_u16(u16::MAX).await.unwrap(),
                "client-cancel" => client.close(),
                _ => adapter.shutdown().await.unwrap(),
            }
            tokio::join!(closed(&client), closed(&consent));
            assert_eq!(adapter.read(&mut [0]).await.unwrap(), 0);
            assert!(!wire.list().await.iter().any(|s| s["serviceId"] == id));
        }
        let (mut idle, registered) = register(f.host.clone(), &token).await;
        let id = registered["result"]["serviceId"].as_str().unwrap();
        let consent = wire.approve(id).await;
        let (mut silent, socket) = UnixStream::pair().unwrap();
        let silent_client = tokio::spawn(crate::server::handle_client(f.host.clone(), socket));
        // Let the connection reach its first-line read without sending any bytes.
        tokio::task::yield_now().await;
        f.host.stop.notify_waiters();
        assert_eq!(silent.read(&mut [0]).await.unwrap(), 0);
        silent_client.await.unwrap().unwrap();
        assert_eq!(idle.read(&mut [0]).await.unwrap(), 0);
        closed(&consent).await;
        wire.mesh.close().await;
    })
    .await
    .expect("cooperative datagram lifecycle deadline");
}
