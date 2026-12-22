use std::{
    future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

const GRANT: Uuid = Uuid::from_u128(0x12345678_1234_4abc_8123_123456789abc);
const PAYLOAD: &[u8] = &[0, 0xff, 0xfe, b'\n', 0, 1, 0x80];
const HELLO: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\"}\n";

#[test]
fn registered_operator_uses_shorter_quic_idle_timeout() {
    // iroh exposes the built config's idle timeout only through Debug.
    let registered = format!("{:?}", registered_transport_config());
    assert!(registered.contains("max_idle_timeout: Some(15000)"), "{registered}");
    for host in [false, true] {
        let default = format!("{:?}", transport_config(host).build());
        assert!(default.contains("max_idle_timeout: Some(30000)"), "{default}");
    }
}

async fn loopback(key: SecretKey, host: bool) -> Endpoint {
    endpoint(key, host, RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap()
}

async fn pair() -> (Host, Endpoint, EndpointAddr) {
    let host = Host(loopback(SecretKey::generate(), true).await, None);
    let operator = loopback(SecretKey::generate(), false).await;
    let target = EndpointAddr::new(host.0.id()).with_ip_addr(host.0.bound_sockets()[0]);
    (host, operator, target)
}

fn lease() -> Lease {
    Lease {
        operator_session_id: "session".into(),
        organization_id: "personal".into(),
        machine_id: "machine".into(),
    }
}

#[tokio::test]
async fn shared_endpoint_survives_stream_drop_and_uses_separate_grants() {
    let (host, ep, target) = pair().await;
    let expected_operator = hex::encode(ep.id().as_bytes());
    let mut streams = Vec::new();
    for grant in [GRANT, Uuid::from_u128(2)] {
        let expected_operator = expected_operator.clone();
        let (client, server) = tokio::join!(dial(ep.clone(), target.clone(), grant, None, None, &[]), async {
            host.accept().await.unwrap().authorize(move |request| {
                assert_eq!(request.grant_id, grant);
                assert_eq!(request.operator_endpoint_id, expected_operator);
                async { Ok::<_, ()>(lease()) }
            }).await
        });
        streams.push((client.unwrap(), server.unwrap().0));
    }
    streams.remove(0);
    drop(ep); // Retiring the registration owner must also leave existing connections alone.
    let (client, server) = &mut streams[0];
    client.write_u8(42).await.unwrap();
    assert_eq!(time::timeout(Duration::from_secs(2), server.read_u8()).await.unwrap().unwrap(), 42);
}

#[tokio::test]
async fn loopback_binary_and_active_revocation() {
    let (host, operator, target) = pair().await;
    let expected_host = host.endpoint_id();
    let expected_operator = hex::encode(operator.id().as_bytes());
    let revoked = Arc::new(AtomicBool::new(false));
    let authorization = revoked.clone();
    let accept = async {
        host.accept()
            .await
            .unwrap()
            .authorize(move |request| {
                assert_eq!(request.grant_id, GRANT);
                assert_eq!(request.host_endpoint_id, expected_host);
                assert_eq!(request.operator_endpoint_id, expected_operator);
                let allowed = !authorization.load(Ordering::SeqCst);
                async move { allowed.then(lease).ok_or(()) }
            })
            .await
            .unwrap()
    };
    let (mut client, (mut server, actual_lease)) = time::timeout(Duration::from_secs(10), async {
        let (client, server) =
            tokio::join!(dial(operator, target, GRANT, Some(Probe::Direct), None, HELLO), accept);
        (client.unwrap(), server)
    })
    .await
    .unwrap();
    assert!(actual_lease == lease());
    time::timeout(Duration::from_secs(2), async {
        let mut hello = [0; HELLO.len()];
        server.read_exact(&mut hello).await.unwrap();
        assert_eq!(hello, HELLO);
        client.write_all(PAYLOAD).await.unwrap();
        let prefix = server.read_u8().await.unwrap();
        server.replay_first_byte(prefix);
        assert_eq!(server.read(&mut []).await.unwrap(), 0);
        let mut input = [0; PAYLOAD.len()];
        server.read_exact(&mut input).await.unwrap();
        assert_eq!(input, PAYLOAD);
        server.write_all(&input).await.unwrap();
        let mut echoed = [0; PAYLOAD.len()];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, PAYLOAD);
    })
    .await
    .unwrap();
    time::timeout(Duration::from_secs(2), async {
        client.write_all(PAYLOAD).await.unwrap();
        client.shutdown().await.unwrap();
        // QUIC acknowledged these bytes, but the host application has not read them.
        assert_eq!(client.tx.stopped().await.unwrap(), None);
        let prefix = server.read_u8().await.unwrap();
        server.replay_first_byte(prefix);
    })
    .await
    .unwrap();
    revoked.store(true, Ordering::SeqCst);
    assert!(matches!(
        time::timeout(LEASE_PERIOD + Duration::from_secs(2), client.closed()).await,
        Ok(Error::Revoked)
    ));
    assert_revoked_io(&mut server).await;
}

async fn assert_revoked_io(server: &mut Stream) {
    let mut unread = Vec::new();
    assert_eq!(
        server.read_to_end(&mut unread).await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(unread.is_empty());
    assert_eq!(
        server.write_all(b"closed").await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        server.flush().await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        server.shutdown().await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[tokio::test]
async fn loopback_relay_probe_rejects_selected_direct_path() {
    let (host, operator, target) = pair().await;
    let (client, server) = tokio::join!(dial(operator, target, GRANT, Some(Probe::Relay), None, &[]), async {
        host.accept()
            .await
            .unwrap()
            .authorize(|_| async { Ok::<_, ()>(lease()) })
            .await
    });
    let _server = server.unwrap();
    assert!(matches!(client, Err(Error::ProbeTimeout("relay"))));
}

#[tokio::test]
async fn loopback_hello_and_catalog_follow_grant_but_dial_waits_for_ack() {
    const CATALOG: &[u8] = br#"{"jsonrpc":"2.0","id":2,"method":"host.catalog_subscribe","params":{}}"#;
    let mut frame = vec![0, 0, 0, 0, 0]; // control channel, DATA
    frame.extend((CATALOG.len() as u32).to_le_bytes());
    frame.extend_from_slice(CATALOG);
    let initial = [HELLO, frame.as_slice()].concat();
    let (host, operator, target) = pair().await;
    let client = dial(operator, target, GRANT, None, None, &initial);
    let peer = async {
        // Read directly from QUIC to inspect wire order, not application dispatch.
        let conn = host.accept().await.unwrap().incoming.await.unwrap();
        let (tx, mut rx) = conn.accept_bi().await.unwrap();
        let mut grant = [0; GRANT_BYTES];
        rx.read_exact(&mut grant).await.unwrap();
        assert_eq!(&grant, GRANT.as_bytes());
        let mut hello = [0; HELLO.len()];
        rx.read_exact(&mut hello).await.unwrap();
        assert_eq!(hello, HELLO);
        let mut catalog = vec![0; frame.len()];
        rx.read_exact(&mut catalog).await.unwrap();
        assert_eq!(catalog, frame);
        (conn, tx, rx)
    };
    tokio::pin!(client);
    let (_conn, mut tx, _rx) = tokio::select! {
        _ = &mut client => panic!("dial completed without ACCEPTED"),
        result = time::timeout(Duration::from_secs(2), peer) => result.unwrap(),
    };
    tokio::select! {
        biased;
        _ = &mut client => panic!("dial completed without ACCEPTED"),
        _ = future::ready(()) => {},
    }
    tx.write_all(&[&[ACCEPTED], PAYLOAD].concat()).await.unwrap();
    let mut stream = client.await.unwrap();
    let mut reply = [0; PAYLOAD.len()];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, PAYLOAD);
}

#[tokio::test]
async fn loopback_denies_before_exposing_a_stream() {
    let (host, operator, target) = pair().await;
    let hint = ReconnectHint::default();
    let (client, server) = tokio::join!(
        dial(operator, target, GRANT, None, Some((hint.clone(), "https://relay.example/".into())), HELLO),
        async {
            host.accept()
                .await
                .unwrap()
                .authorize(|_| async { Err::<Lease, _>(()) })
                .await
        }
    );
    assert!(matches!(server, Err(Error::Denied)));
    assert!(matches!(client, Err(Error::Denied)));
    assert!(hint.0.lock().unwrap().is_none());
}

#[tokio::test]
async fn loopback_renewal_timeout_closes_an_idle_stream() {
    let (host, operator, target) = pair().await;
    let first_check = AtomicBool::new(true);
    let (client, server) = tokio::join!(dial(operator, target, GRANT, None, None, &[]), async {
        host.accept()
            .await
            .unwrap()
            .authorize(move |_| {
                let first = first_check.swap(false, Ordering::SeqCst);
                async move {
                    if first {
                        Ok::<_, ()>(lease())
                    } else {
                        future::pending().await
                    }
                }
            })
            .await
    });
    let (server, _) = server.unwrap();
    let client = client.unwrap();
    assert!(matches!(
        time::timeout(
            LEASE_PERIOD + LEASE_TIMEOUT + Duration::from_secs(2),
            client.closed()
        )
        .await,
        Ok(Error::Revoked)
    ));
    drop(server);
}

#[tokio::test]
async fn loopback_panicking_renewal_closes_the_stream() {
    let (host, operator, target) = pair().await;
    let mut first = true;
    let (client, server) = tokio::join!(dial(operator, target, GRANT, None, None, &[]), async {
        host.accept()
            .await
            .unwrap()
            .authorize(move |_| {
                let first = std::mem::replace(&mut first, false);
                async move {
                    assert!(first, "synthetic renewal panic");
                    Ok::<_, ()>(lease())
                }
            })
            .await
    });
    let client = client.unwrap();
    let (mut server, _) = server.unwrap();
    assert!(matches!(
        time::timeout(LEASE_PERIOD + Duration::from_secs(2), client.closed()).await,
        Ok(Error::Revoked)
    ));
    assert_revoked_io(&mut server).await;
}

#[tokio::test]
async fn reconnect_hint_samples_selected_direct_path_on_drop() {
    let (host, operator, target) = pair().await;
    let relay = "https://relay.example/";
    let hint = ReconnectHint::default();
    let addr = *target.ip_addrs().next().unwrap();
    let (client, server) = tokio::join!(
        dial(operator, target, GRANT, None, Some((hint.clone(), relay.into())), &[]),
        async {
            host.accept()
                .await
                .unwrap()
                .authorize(|_| async { Ok::<_, ()>(lease()) })
                .await
                .unwrap()
        }
    );
    let client = client.unwrap();
    assert!(hint.0.lock().unwrap().is_none());
    // Match a path selected during the stream's lifetime without requiring it at dial time.
    time::timeout(
        Duration::from_secs(2),
        client.conn.paths_stream().wait_any(|p| p.is_selected() && p.is_ip()),
    )
    .await
    .unwrap()
    .unwrap();
    drop(client);
    assert_eq!(hint.take_candidate(host.0.id(), relay), Some(addr));
    drop(server);
}

#[test]
fn reconnect_hint_is_bound_expires_and_preserves_relay() {
    let host = SecretKey::generate().public();
    let other_host = SecretKey::generate().public();
    let relay = "https://relay.example/";
    let addr = "127.0.0.1:12345".parse().unwrap();
    let hint = ReconnectHint::default();
    let store = |expires_at| {
        *hint.0.lock().unwrap() = Some(DirectPath { host, relay: relay.into(), addr, expires_at });
    };
    let target = |host, relay, hint| dial_address(host, relay, relay_url(relay).unwrap(), hint);
    let relay_only = |target: EndpointAddr, relay| {
        assert_eq!(target.relay_urls().next(), Some(&relay_url(relay).unwrap()));
        assert!(target.ip_addrs().next().is_none());
    };
    store(Instant::now() + HINT_TTL);
    relay_only(target(other_host, relay, Some(&hint)), relay);
    // Even a spelling that normalizes to the same URL is not the exact granted relay.
    let other_relay = "https://relay.example";
    relay_only(target(host, other_relay, Some(&hint)), other_relay);
    let independent = ReconnectHint::default();
    relay_only(target(host, relay, Some(&independent)), relay);
    relay_only(target(host, relay, None), relay);

    let shared = hint.clone();
    let seeded = target(host, relay, Some(&shared));
    assert_eq!(seeded.id, host);
    assert_eq!(seeded.relay_urls().next(), Some(&relay_url(relay).unwrap()));
    assert_eq!(seeded.ip_addrs().copied().collect::<Vec<_>>(), [addr]);
    relay_only(target(host, relay, Some(&hint)), relay);

    store(Instant::now());
    relay_only(target(host, relay, Some(&hint)), relay);
    assert!(hint.0.lock().unwrap().is_none());
}

#[tokio::test]
async fn configured_relay_is_publishable_before_admission() {
    let relay = "https://127.0.0.1:1/";
    let host = Host::bind(Some(relay)).await.unwrap();
    assert!(
        !host
            .0
            .home_relay_status()
            .get()
            .iter()
            .any(|r| r.is_connected())
    );
    assert_eq!(host.relay_url().as_deref(), Some(relay));
    assert_eq!(endpoint_id(&host.endpoint_id()).unwrap(), host.0.id());
    host.close().await;
    assert!(matches!(
        Host::bind(Some("http://127.0.0.1/")).await,
        Err(Error::InvalidRelayUrl)
    ));
}

#[test]
fn validates_cloud_rendezvous_values() {
    let operator = Operator::default();
    let id = operator.endpoint_id();
    assert!(endpoint_id(&id).is_ok());
    assert!(endpoint_id(&id.to_uppercase()).is_err());
    assert!(endpoint_id(&id[..63]).is_err());
    assert!(relay_url("https://relay.example:443/").is_ok());
    assert!(relay_url("http://relay.example/").is_err());
    assert!(relay_url("https://user:password@relay.example/").is_err());
    assert!(relay_url("https://relay.example/?token=secret").is_err());
}
