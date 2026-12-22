use super::*;
use serde_json::json;

const SESSION: &str = "ses_00000000000000000000000001";

fn request(method: &str) -> RelayEnvelope {
    RelayEnvelope {
        hop: 1,
        request_id: "1".into(),
        method: method.into(),
        from_host_id: "forged".into(),
        params: json!({"from_session_id": SESSION, "session_token": "must not cross"}),
    }
}

#[test]
fn hub_requires_exact_opt_in() {
    for value in [None, Some(""), Some("0"), Some(" 1 "), Some("true")] {
        assert!(!enabled(value));
    }
    assert!(enabled(Some("1")));
}

#[test]
fn relay_checks_hop_allowlist_self_and_replaces_origin() {
    for method in [
        "host.session_create",
        "host.session_list",
        "host.session_move",
        "host.session_close",
        "host.session_restart",
        "host.session_screen",
        "host.relay_session_write_v1",
        "host.list_hosts",
    ] {
        let mut envelope = request(method);
        let caller = validate_relay(&mut envelope, "hub", Some("pinned-peer")).unwrap();
        assert_eq!(envelope.from_host_id, "pinned-peer");
        assert_eq!(caller.host_id, "pinned-peer");
        assert_eq!(caller.session_id, SESSION);
        assert!(caller.is_remote);
        assert!(envelope.params.get("session_token").is_none());
    }
    let mut envelope = request("host.session_list");
    for hop in [0, 2, 255] {
        envelope.hop = hop;
        assert_eq!(
            validate_relay(&mut envelope, "hub", Some("peer"))
                .unwrap_err()
                .data
                .code
                .as_deref(),
            Some("invalid_params")
        );
    }
    assert_eq!(
        validate_relay(&mut request("host.msg_recv"), "hub", Some("peer"))
            .unwrap_err()
            .data
            .code
            .as_deref(),
        Some("permission_denied")
    );
    assert_eq!(
        validate_relay(&mut request("host.session_list"), "hub", Some("hub"))
            .unwrap_err()
            .data
            .code
            .as_deref(),
        Some("host_security_blocked")
    );
}

#[test]
fn outbound_relay_strips_credentials_and_canonicalizes_destination() {
    let caller = Caller {
        session_id: SESSION.into(),
        sender_name: Some("Real name".into()),
        host_id: "authenticated".into(),
        is_remote: false,
    };
    let params = json!({"host_id":"peer", "session_token":"secret", "from_host_id":"forged", "from_session_id":"forged", "is_remote":false});
    for upstream in [true, false] {
        let (link, _) = Link::new(upstream);
        let envelope = link.envelope("host.session_list", params.clone(), &caller);
        assert_eq!(envelope.hop, 1);
        assert_eq!(envelope.from_host_id, "authenticated");
        let expected = if upstream {
            json!({"host_id":"peer", "from_session_id":SESSION})
        } else {
            json!({"from_session_id":SESSION})
        };
        assert_eq!(envelope.params, expected);
    }
}

// The host fixture uses a Unix domain socket for its terminal peer.
#[cfg(unix)]
#[tokio::test]
async fn named_remote_create_never_reaches_an_older_relay_peer() {
    use crate::host_service::tests::{Fixture, fixture_catalog};

    let f = Fixture::new(fixture_catalog()).await;
    let caller = || Caller {
        session_id: SESSION.into(),
        sender_name: None,
        host_id: f.host.host_id.clone(),
        is_remote: false,
    };
    for upstream in [false, true] {
        let mut relay = Relay::default();
        let mut calls = if upstream {
            let mut wire = relay.attach(1, 1, mpsc::unbounded_channel().0, true, || false).unwrap();
            wire.calls.take().unwrap()
        } else {
            let (link, calls) = Link::new(false);
            relay.peers = Some(vec![Peer {
                profile: HostProfile {
                    id: "alias".into(),
                    expected_host_id: Some("peer".into()),
                    ..HostProfile::local_default()
                },
                state: Mutex::new(PeerState::Connected { host_id: "peer".into(), link }),
            }]);
            calls
        };
        let params = json!({"host_id": if upstream {"peer"} else {"alias"}, "name":null});
        let (result, _) = tokio::join!(
            relay.route(&f.host, "host.session_create", params.clone(), caller()),
            async {
                let call = tokio::time::timeout(Duration::from_secs(2), calls.recv())
                    .await.unwrap().unwrap();
                assert_eq!(call.envelope.method, "host.session_create");
                assert_eq!(call.envelope.params["name"], Value::Null);
                // A permissive older peer would create for either request.
                call.reply.send(Ok(json!({"spawned":true}))).unwrap();
            },
        );
        assert_eq!(result.unwrap()["spawned"], true);
        for name in ["worker", "   ", ""] {
            let mut params = params.clone();
            params["name"] = json!(name);
            let denied = tokio::time::timeout(
                Duration::from_secs(2),
                relay.route(&f.host, "host.session_create", params, caller()),
            )
            .await.unwrap().unwrap_err();
            assert_eq!(denied.data.code.as_deref(), Some("permission_denied"));
            assert!(matches!(calls.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
    }
}

#[test]
fn relay_attach_requires_a_non_hub_token_free_framed_connection() {
    for (hub, token, framed, code) in [
        (true, false, true, "permission_denied"),
        (false, true, true, "permission_denied"),
        (false, false, false, "invalid_params"),
    ] {
        assert_eq!(
            attach_allowed(hub, token, framed)
                .unwrap_err()
                .data
                .code
                .as_deref(),
            Some(code)
        );
    }
    assert!(attach_allowed(false, false, true).is_ok());
}

#[test]
fn replacement_stops_reconnect_and_list_hosts_has_only_summary_fields() {
    assert!(peer_end(StreamError::Closed(CloseReason::RelayReplaced)).1);
    assert!(!peer_end(StreamError::Disconnected).1);
    let list = Relay::default().summaries("hub");
    assert_eq!(
        json!(list),
        json!({"hosts": [{"host_id": "hub", "label": "local", "status": "connected"}]})
    );
}
