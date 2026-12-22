use super::*;
use crate::host_service::tests::{CHILD, Fixture, PARENT, fixture_catalog};
use std::sync::{atomic::{AtomicBool, Ordering::Relaxed}, mpsc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::{TcpListener, UdpSocket},
    sync::oneshot,
    task::JoinHandle,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod quic;

const ROOT: Process = Process { pid: 100, start: 42 };

fn key(proto: Protocol, port: u16, socket_token: u64) -> ListenerKey {
    ListenerKey { owner: ROOT, proto, port, socket_token, bind_addr: Ipv4Addr::LOCALHOST }
}

fn scope() -> ParentScope {
    ParentScope { host: "host".into(), run: Run { session: PARENT.into(), generation: 1 } }
}

fn add(registry: &Registry, scope: &ParentScope, key: ListenerKey) -> ServiceId {
    registry.reconcile(scope, HashMap::from([(key, (scope.run.clone(), key.owner))]));
    registry.snapshot(scope).pop().unwrap().id
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(3), work).await.expect("test deadline")
}

#[tokio::test]
async fn port_rebind_revokes_id_and_denies_wrong_scope_or_protocol() {
    let registry = Registry::default();
    let scope = scope();
    let first = key(Protocol::Tcp, 9010, 11);
    let old = add(&registry, &scope, first);
    let wire = serde_json::to_value(&registry.snapshot(&scope)[0]).unwrap();
    let raw = wire["serviceId"].as_str().unwrap().strip_prefix("svc_").unwrap();
    let parsed = Uuid::parse_str(raw).unwrap();
    assert_eq!(parsed.get_version_num(), 4);
    assert_eq!(parsed.to_string(), raw);
    assert_eq!(wire["port"], 9010);
    assert_eq!(wire["protocol"], "tcp");
    assert_eq!(old, add(&registry, &scope, first));
    let (_, _, mut live) = registry.open_tcp(&scope, &old).unwrap();
    let new = add(&registry, &scope, key(Protocol::Tcp, first.port, 12));
    assert_ne!(old, new);
    assert!(within(live.changed()).await.is_err());
    let mut other_parent = scope.clone();
    other_parent.run.session = CHILD.into();
    let mut stale = scope.clone();
    stale.run.generation = 2;
    let mut other_host = scope.clone();
    other_host.host = "other".into();
    for (scope, id) in [
        (&scope, &old), (&other_parent, &new), (&stale, &new), (&other_host, &new),
    ] {
        assert_eq!(registry.open_tcp(scope, id).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
    let udp = add(&registry, &scope, key(Protocol::Udp, first.port, 3));
    assert_eq!(registry.open_tcp(&scope, &udp).unwrap_err().kind(), io::ErrorKind::Unsupported);
}

#[tokio::test]
async fn idle_fenced_work_wakes_on_approval_revocation() {
    let registry = Registry::default();
    let (_service, live) = watch::channel(());
    let (approval, consent) = watch::channel(());
    let work = registry.fenced(live, Some(&consent), pending::<io::Result<()>>());
    tokio::pin!(work);
    assert!(timeout(Duration::from_millis(10), &mut work).await.is_err());
    drop(approval);
    assert_eq!(within(work).await.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
}

#[tokio::test]
async fn periodic_scans_coalesce_but_explicit_scans_and_root_changes_do_not() {
    use std::sync::atomic::AtomicUsize;
    let f = running_fixture(fixture_catalog()).await;
    let scope = ParentScope { host: f.host.lock().catalog.host_id.clone(), ..scope() };
    let calls = Arc::new(AtomicUsize::new(0));
    let inspect = Arc::new(FakeInspector {
        listeners: {
            let calls = calls.clone();
            move |_| { calls.fetch_add(1, Relaxed); Ok(vec![]) }
        },
        verify: |_, _, _| unreachable!(),
    });
    let scan = |force| f.host.refresh_services(&scope, inspect.clone(), force);
    let (a, b, c) = tokio::join!(scan(false), scan(false), scan(false));
    a.unwrap(); b.unwrap(); c.unwrap();
    assert_eq!(calls.load(Relaxed), 1);
    scan(true).await.unwrap();
    assert_eq!(calls.load(Relaxed), 2);
    f.host.lock().ops.services.roots.get_mut(&scope.run).unwrap().process.start += 1;
    scan(false).await.unwrap();
    assert_eq!(calls.load(Relaxed), 3);
}

struct FakeInspector<L, V> {
    listeners: L,
    verify: V,
}

impl<L, V> ProcessTreeInspector for FakeInspector<L, V>
where
    L: Fn(Process) -> io::Result<Vec<ListenerKey>> + Send + Sync,
    V: Fn(Process, ListenerKey, TcpPeerProof) -> io::Result<bool> + Send + Sync,
{
    fn listeners(&self, root: Process) -> io::Result<Vec<ListenerKey>> {
        (self.listeners)(root)
    }

    fn verify_tcp_connection(&self, root: Process, expected: ListenerKey, proof: TcpPeerProof) -> io::Result<bool> {
        (self.verify)(root, expected, proof)
    }
}

fn live_pty() -> PtyInfo {
    PtyInfo {
        pty_id: 11, session_id: CHILD.into(), run_generation: 1, pid: 111,
        cols: 80, rows: 24, awaiting_initial_fit: false, cwd: None,
        title: String::new(), controller: None, agent_status: None, foreground: None,
    }
}

#[test]
fn root_snapshots_reject_ambiguous_session_pty_or_pid() {
    let live = live_pty();
    for duplicate in [
        live.clone(),
        PtyInfo { pty_id: 12, pid: 112, run_generation: 2, ..live.clone() },
        PtyInfo { session_id: PARENT.into(), pid: 112, ..live.clone() },
        PtyInfo { session_id: String::new(), pty_id: 12, ..live.clone() },
    ] {
        assert_eq!(unique_live_ptys(&[live.clone(), duplicate]).count(), 0);
    }
    assert_eq!(unique_live_ptys(&[live]).count(), 1);
}

#[test]
fn startup_roots_check_both_catalogs() {
    use ddg_agents_proto::plugin::{PluginTabOrigin, PluginTuiMode};

    let catalog = fixture_catalog();
    let run = Run::from(&catalog.rooms[1].tabs[0]);
    let root = PtyRoot { pty: 11, process: Process { pid: 111, start: 42 } };
    let verified = || RestorableRoots(HashMap::from([(run.clone(), root)]));
    let mut invalid = vec![];
    let mut candidate = catalog.clone();
    candidate.rooms[1].tabs[0].run_generation += 1;
    invalid.push(candidate);
    let mut candidate = catalog.clone();
    candidate.rooms[1].tabs[0].runtime = TabRuntimeState::Running { pty_id: 11, pid: 112 };
    invalid.push(candidate);
    let mut candidate = catalog.clone();
    candidate.rooms[0].tabs[0].pty_id = Some(11);
    invalid.push(candidate);
    let mut candidate = catalog.clone();
    candidate.rooms[0].tabs[0].id = CHILD.into();
    invalid.push(candidate);
    let mut candidate = catalog.clone();
    candidate.rooms[1].tabs[0].plugin_origin = Some(PluginTabOrigin::ReverseRpc {
        plugin_name: "test".into(), source_digest: "a".repeat(64),
    });
    invalid.push(candidate);
    let mut candidate = catalog.clone();
    candidate.rooms[1].tabs[0].plugin_origin = Some(PluginTabOrigin::ActionTui {
        plugin_name: "test".into(), source_digest: "a".repeat(64), action_id: "test".into(),
        mode: PluginTuiMode::Overlay, scope_room_id: None, scope_tab_id: None,
    });
    invalid.push(candidate);

    for bad in invalid {
        assert!(SessionServices::from_startup_roots(&bad, &catalog, verified()).roots.is_empty());
        assert!(SessionServices::from_startup_roots(&catalog, &bad, verified()).roots.is_empty());
    }
}

#[test]
fn reconnect_never_relearns_a_dropped_pin() {
    let catalog = fixture_catalog();
    let run = Run::from(&catalog.rooms[1].tabs[0]);
    let root = PtyRoot { pty: 11, process: Process { pid: 111, start: 42 } };
    let birth = PtyRoot { process: Process { start: 43, ..root.process }, ..root };
    let tuple = PtyRoot { pty: 12, process: Process { pid: 112, start: 43 } };
    let mut changed = catalog.clone();
    changed.rooms[1].tabs[0].pty_id = Some(12);
    changed.rooms[1].tabs[0].runtime = TabRuntimeState::Running { pty_id: 12, pid: 112 };
    for core_changed in [false, true] {
        for (replacement, after) in [(birth, &catalog), (tuple, &changed)] {
            let verified = || RestorableRoots(HashMap::from([(run.clone(), replacement)]));
            let mut services = SessionServices::default();
            services.roots.insert(run.clone(), root);
            services.revalidate_roots(&catalog, after, verified(), core_changed);
            assert!(services.roots.is_empty());
            services.revalidate_roots(after, after, verified(), false);
            assert!(services.roots.is_empty());
        }
    }
}

#[test]
fn reconnect_keeps_edges_only_for_confirmed_roots_on_the_same_boot() {
    let catalog = fixture_catalog();
    let parent = scope().run;
    let child = Run::from(&catalog.rooms[1].tabs[0]);
    let parent_root = PtyRoot { pty: 10, process: Process { pid: 110, start: 41 } };
    let child_root = PtyRoot { pty: 11, process: Process { pid: 111, start: 42 } };
    let pins = HashMap::from([(parent.clone(), parent_root), (child.clone(), child_root)]);
    let mut services = SessionServices::default();
    services.roots = pins.clone();
    services.parents.insert(child.clone(), parent.clone());

    services.revalidate_roots(&catalog, &catalog, RestorableRoots(pins.clone()), false);
    assert!(services.parents.contains_key(&child));
    // The ambiguous child is absent from the verified snapshot even though its catalog tuple agrees.
    let verified = RestorableRoots(HashMap::from([(parent.clone(), parent_root)]));
    services.revalidate_roots(&catalog, &catalog, verified, false);
    assert!(services.parents.is_empty());
    services.revalidate_roots(&catalog, &catalog, RestorableRoots(pins.clone()), false);
    assert_eq!(services.roots.len(), 1);
    assert!(services.roots.contains_key(&parent));

    services.roots = pins.clone();
    services.parents.insert(child, parent);
    services.revalidate_roots(&catalog, &catalog, RestorableRoots(pins), true);
    assert_eq!(services.roots.len(), 2);
    assert!(services.parents.is_empty());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn restores_a_real_holder_pty_root_only_after_matching_live_confirmation() {
    use std::os::fd::{AsRawFd, FromRawFd};

    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let listener_fd = listener.as_raw_fd();
    let mut master = -1;
    let mut slave = -1;
    let opened = unsafe {
        libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    assert_eq!(opened, 0, "{}", io::Error::last_os_error());
    let (_master, slave) = unsafe { (std::fs::File::from_raw_fd(master), std::fs::File::from_raw_fd(slave)) };
    let mut command = tokio::process::Command::new("/bin/sleep");
    command.arg("30").kill_on_drop(true).stdin(std::process::Stdio::from(slave));
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1
                || libc::fcntl(listener_fd, libc::F_SETFD, 0) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(listener);
    let mut plain = tokio::process::Command::new("/bin/sleep").arg("30").kill_on_drop(true).spawn().unwrap();
    let pid = child.id().unwrap();
    let holder = std::process::id();
    let live = [PtyInfo { pid, ..live_pty() }];
    let mut catalog = fixture_catalog();
    catalog.rooms[1].tabs[0].runtime = TabRuntimeState::Running { pty_id: 11, pid };
    let run = Run::from(&catalog.rooms[1].tabs[0]);

    assert!(RootCandidates::sample(&live, pid).is_none()); // Not the verified Holder's child.
    let plain_pty = [PtyInfo { pid: plain.id().unwrap(), ..live_pty() }];
    assert!(RootCandidates::sample(&plain_pty, holder).is_none()); // No controlling terminal.
    for after in [vec![], vec![live[0].clone(); 2],
        vec![PtyInfo { run_generation: 2, ..live[0].clone() }]]
    {
        let verified = RootCandidates::sample(&live, holder).unwrap().confirm(&after);
        assert!(SessionServices::from_startup_roots(&catalog, &catalog, verified).roots.is_empty());
    }

    let mut replaced = RootCandidates::sample(&live, holder).unwrap();
    replaced.roots.get_mut(&run).unwrap().process.start += 1;
    assert!(replaced.confirm(&live).0.is_empty()); // PID unchanged, birth identity differs.
    let mut replaced = RootCandidates::sample(&live, holder).unwrap();
    replaced.holder.start += 1;
    assert!(replaced.confirm(&live).0.is_empty());

    let mut f = Fixture::new(catalog.clone()).await;
    let dir = f.host.paths.run_dir.clone();
    let term = f.host.lock().term.clone();
    let holder_socket = tokio::net::UnixListener::bind(dir.join("holder.sock")).unwrap();
    assert!(verified_pty_roots(&term, &dir, &plain_pty).await.0.is_empty());
    let mock = async {
        let req = f.expect("pty.list").await;
        f.reply(req, serde_json::json!(PtyListResult { ptys: live.to_vec() })).await;
    };
    let (verified, ()) = tokio::join!(verified_pty_roots(&term, &dir, &live), mock);
    let (scope, registry) = {
        let mut st = f.host.lock();
        st.ops.services = SessionServices::from_startup_roots(&catalog, &catalog, verified);
        let services = &st.ops.services;
        assert_eq!(services.roots[&run].process, inspect::identity(pid).unwrap());
        assert!(services.parents.is_empty());
        assert!(services.registry.entries.lock().unwrap().is_empty());
        let registry = services.registry.clone();
        (ParentScope { host: st.catalog.host_id.clone(), run }, registry)
    };
    f.host.refresh_services(&scope, Arc::new(inspect::OsInspector), true).await.unwrap();
    assert!(registry.snapshot(&scope).iter().any(|service| service.protocol == Protocol::Tcp && service.port == port));
    for _ in 0..3 {
        let (mut probe, _) = within(holder_socket.accept()).await.unwrap();
        assert_eq!(within(probe.read(&mut [0; 1])).await.unwrap(), 0); // No Holder HELLO.
    }
    let candidate = RootCandidates::sample(&live, holder).unwrap();
    let ambiguous = RootCandidates::sample(&live, holder).unwrap().confirm(&[live[0].clone(), live[0].clone()]);
    let fresh = RootCandidates::sample(&live, holder).unwrap().confirm(&live);
    {
        let mut st = f.host.lock();
        st.ops.services.revalidate_roots(&catalog, &catalog, ambiguous, false);
        assert!(st.service_root(&scope.run).is_none());
        st.ops.services.revalidate_roots(&catalog, &catalog, fresh, false);
        assert!(st.service_root(&scope.run).is_none());
    }
    child.kill().await.unwrap();
    plain.kill().await.unwrap();
    assert!(candidate.confirm(&live).0.is_empty()); // Exit between snapshots.
}

async fn running_fixture(mut catalog: Catalog) -> Fixture {
    for (i, tab) in catalog.rooms.iter_mut().flat_map(|r| &mut r.tabs).enumerate() {
        let pty_id = 100 + i as u32;
        tab.pty_id = Some(pty_id);
        tab.runtime = TabRuntimeState::Running { pty_id, pid: pty_id };
    }
    let f = Fixture::new(catalog).await;
    {
        let mut st = f.host.lock();
        let roots = st.catalog.rooms.iter().flat_map(|r| &r.tabs).map(|tab| {
            let (pty, pid) = pty_identity(tab).unwrap();
            (Run::from(tab), PtyRoot { pty, process: Process { pid, start: ROOT.start } })
        }).collect();
        st.ops.services.roots = roots;
    }
    f
}

async fn tcp_fixture() -> (Fixture, ParentScope, TcpListener, ListenerKey, ServiceId) {
    let f = running_fixture(fixture_catalog()).await;
    let scope = ParentScope { host: f.host.lock().catalog.host_id.clone(), ..scope() };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let key = key(Protocol::Tcp, listener.local_addr().unwrap().port(), 1);
    let id = add(&f.host.lock().ops.services.registry, &scope, key);
    (f, scope, listener, key, id)
}

fn relay(
    f: &Fixture,
    scope: &ParentScope,
    id: &ServiceId,
    inspector: Arc<dyn ProcessTreeInspector>,
) -> (DuplexStream, JoinHandle<io::Result<()>>) {
    let (client, pipe) = tokio::io::duplex(64);
    let (host, scope, id) = (f.host.clone(), scope.clone(), id.clone());
    let task = tokio::spawn(async move { host.relay_tcp(&scope, &id, inspector, pipe, None).await });
    (client, task)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn os_discovered_tcp_id_relays_until_listener_is_removed() {
    within(async {
        let mut catalog = fixture_catalog();
        let pid = std::process::id();
        let parent = &mut catalog.rooms[0].tabs[0];
        parent.runtime = TabRuntimeState::Running { pty_id: parent.pty_id.unwrap(), pid };
        let parent = parent.clone();
        let f = Fixture::new(catalog).await;
        let (scope, registry) = {
            let mut st = f.host.lock();
            st.ops.services.capture_root(&parent);
            let run = Run::from(&parent);
            assert_eq!(st.service_root(&run).unwrap().pid, pid);
            (ParentScope { host: st.catalog.host_id.clone(), run }, st.ops.services.registry.clone())
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let inspector = Arc::new(inspect::OsInspector);
        f.host.refresh_services(&scope, inspector.clone(), true).await.unwrap();
        let id = registry.snapshot(&scope).into_iter()
            .find(|service| service.protocol == Protocol::Tcp && service.port == port)
            .expect("loopback listener discovered by the OS inspector").id;

        let (mut client, task) = relay(&f, &scope, &id, inspector);
        let (mut accepted, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4];
        client.write_all(b"ping").await.unwrap();
        accepted.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        accepted.write_all(b"pong").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");

        drop(listener);
        assert_eq!(task.await.unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(accepted.read(&mut buf).await.unwrap(), 0);
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
        assert!(registry.open_tcp(&scope, &id).is_err());
    }).await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn service_wire_consent_and_revocation_on_real_loopback() {
    use crate::quic_service;
    use serde_json::{Value, json};

    fn grant(session: &str) -> (OperatorGrant, watch::Sender<()>, watch::Sender<bool>) {
        let (renew, renewal) = watch::channel(());
        let (stop, stopped) = watch::channel(false);
        (OperatorGrant {
            lease: ddg_agents_mesh::Lease { operator_session_id: session.into(), machine_id: "machine".into(), organization_id: "org".into() },
            renewal,
            stop: stopped,
        }, renew, stop)
    }

    async fn send(f: &Fixture, grant: &OperatorGrant, consumer: Uuid, op: &str, id: Option<&str>) -> DuplexStream {
        let (mut client, mut server) = tokio::io::duplex(65_540);
        let host = f.host.clone();
        let grant = grant.clone();
        tokio::spawn(async move {
            let _ = quic_service::authorized(&grant, quic_service::request(&host, &mut server, &grant, Instant::now() + Duration::from_secs(5))).await;
        });
        let mut request = json!({"op":op,"parentSessionId":PARENT,"runGeneration":1,"consumerId":consumer});
        if let Some(id) = id { request["serviceId"] = json!(id); }
        let bytes = serde_json::to_vec(&request).unwrap();
        client.write_u32(bytes.len() as u32).await.unwrap();
        client.write_all(&bytes).await.unwrap();
        client
    }

    async fn response(client: &mut DuplexStream) -> Value {
        let mut bytes = vec![0; client.read_u32().await.unwrap() as usize];
        client.read_exact(&mut bytes).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn open(f: &Fixture, grant: &OperatorGrant, consumer: Uuid, id: &str, listener: &TcpListener) -> (DuplexStream, TcpStream) {
        let mut client = send(f, grant, consumer, "open", Some(id)).await;
        client.write_u8(b'a').await.unwrap();
        // Do not accept yet: the original listener alone does not prove the connected peer.
        assert!(timeout(Duration::from_millis(35), client.read_u8()).await.is_err());
        let (mut peer, _) = listener.accept().await.unwrap();
        assert_eq!(response(&mut client).await, json!({"ok":true}));
        assert_eq!(peer.read_u8().await.unwrap(), b'a');
        peer.write_u8(b'b').await.unwrap();
        assert_eq!(client.read_u8().await.unwrap(), b'b');
        (client, peer)
    }

    timeout(Duration::from_secs(12), async {
        let mut catalog = fixture_catalog();
        let parent = &mut catalog.rooms[0].tabs[0];
        parent.runtime = TabRuntimeState::Running { pty_id: parent.pty_id.unwrap(), pid: std::process::id() };
        let parent = parent.clone();
        let f = Fixture::new(catalog).await;
        f.host.lock().ops.services.capture_root(&parent);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let (op, _renew, stop) = grant("operator");
        let (other, _other_renew, _other_stop) = grant("other-operator");
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let services = response(&mut send(&f, &op, a, "list", None).await).await;
        let services = services["services"].as_array().unwrap();
        let id_for = |protocol: &str, port: u16| services.iter().find(|s| s["protocol"] == protocol && s["port"] == port).unwrap()["serviceId"].as_str().unwrap();
        let id = id_for("tcp", addr.port());
        let udp_id = id_for("udp", udp.local_addr().unwrap().port());
        for action in ["approve", "open"] {
            let result = response(&mut send(&f, &op, a, action, Some(udp_id)).await).await;
            assert_eq!(result, json!({"ok":false,"error":"unsupported"}));
        }
        let preview_id = Uuid::new_v4().to_string();
        for (action, id) in [("open", id), ("approve", preview_id.as_str()), ("open", preview_id.as_str())] {
            assert_eq!(response(&mut send(&f, &op, a, action, Some(id)).await).await["error"], "denied");
        }
        let mut consent_a = send(&f, &op, a, "approve", Some(id)).await;
        assert_eq!(response(&mut consent_a).await["ok"], true);
        assert_eq!(response(&mut send(&f, &other, a, "open", Some(id)).await).await["error"], "denied");
        assert_eq!(response(&mut send(&f, &op, b, "open", Some(id)).await).await["error"], "denied");
        let mut consent_b = send(&f, &op, b, "approve", Some(id)).await;
        assert_eq!(response(&mut consent_b).await["ok"], true);
        let (mut client_a, mut peer_a) = open(&f, &op, a, id, &listener).await;
        let (mut client_b, mut peer_b) = open(&f, &op, b, id, &listener).await;

        assert_eq!(response(&mut send(&f, &op, a, "revoke", Some(id)).await).await["ok"], true);
        assert_eq!(client_a.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(peer_a.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(consent_a.read(&mut [0]).await.unwrap(), 0);
        client_b.write_u8(b'c').await.unwrap();
        assert_eq!(peer_b.read_u8().await.unwrap(), b'c');
        drop(consent_b);
        assert_eq!(client_b.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(peer_b.read(&mut [0]).await.unwrap(), 0);

        let mut consent_a = send(&f, &op, a, "approve", Some(id)).await;
        assert_eq!(response(&mut consent_a).await["ok"], true);
        let (mut client_a, mut peer_a) = open(&f, &op, a, id, &listener).await;
        drop(listener);
        let rebound = TcpListener::bind(addr).await.unwrap();
        assert_eq!(client_a.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(peer_a.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(consent_a.read(&mut [0]).await.unwrap(), 0);
        let services = response(&mut send(&f, &op, a, "list", None).await).await;
        let new_id = services["services"].as_array().unwrap().iter().find(|s| s["protocol"] == "tcp" && s["port"] == addr.port()).unwrap()["serviceId"].as_str().unwrap();
        assert_ne!(new_id, id);
        assert_eq!(response(&mut send(&f, &op, a, "open", Some(new_id)).await).await["error"], "denied");
        let mut consent_a = send(&f, &op, a, "approve", Some(new_id)).await;
        assert_eq!(response(&mut consent_a).await["ok"], true);
        let (mut client, mut peer) = open(&f, &op, a, new_id, &rebound).await;
        stop.send_replace(true);
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(consent_a.read(&mut [0]).await.unwrap(), 0);
    }).await.expect("service wire test deadline");
}

#[tokio::test]
async fn relay_waits_for_exact_peer_proof_without_sending_payload() {
    within(async {
        let (f, scope, listener, key, id) = tcp_fixture().await;
        let accepted = Arc::new(Mutex::new(None));
        let (notify, waiting) = oneshot::channel();
        let notify = Mutex::new(Some(notify));
        let inspector = Arc::new(FakeInspector {
            listeners: move |_| Ok(vec![key]),
            verify: {
                let accepted = accepted.clone();
                move |root, expected, proof: TcpPeerProof| {
                    assert_eq!(root, ROOT);
                    assert_eq!(expected, key);
                    if let Some(notify) = notify.lock().unwrap().take() { notify.send(proof).unwrap(); }
                    Ok(*accepted.lock().unwrap() == Some(proof))
                }
            },
        });
        let (mut client, task) = relay(&f, &scope, &id, inspector);
        client.write_all(b"ping").await.unwrap();
        let (mut service, peer) = listener.accept().await.unwrap();
        let (SocketAddr::V4(client_addr), SocketAddr::V4(server_addr)) = (peer, service.local_addr().unwrap()) else {
            panic!("expected IPv4 loopback");
        };
        let proof = TcpPeerProof { client_addr, server_addr };
        assert_eq!(waiting.await.unwrap(), proof);
        let mut buf = [0; 4];
        assert!(timeout(Duration::from_millis(30), service.read(&mut buf)).await.is_err());
        *accepted.lock().unwrap() = Some(proof);
        service.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        service.write_all(b"pong").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        f.host.lock().ops.services.revoke_run(&scope.run.session, scope.run.generation);
        assert_eq!(task.await.unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(service.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }).await;
}

#[tokio::test]
async fn unaccepted_connection_times_out_without_revoking_listener() {
    within(async {
        let (f, scope, listener, key, id) = tcp_fixture().await;
        let inspector = Arc::new(FakeInspector {
            listeners: move |_| Ok(vec![key]),
            verify: |_, _, _| Ok(false),
        });
        let (mut client, task) = relay(&f, &scope, &id, inspector);
        client.write_all(b"queued").await.unwrap();
        assert_eq!(task.await.unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let (mut service, _) = listener.accept().await.unwrap();
        assert_eq!(service.read(&mut [0]).await.unwrap(), 0);
        assert!(f.host.lock().ops.services.registry.open_tcp(&scope, &id).is_ok());
    }).await;
}

#[tokio::test]
async fn listener_rebind_during_proof_revokes_id() {
    within(async {
        let (f, scope, listener, key, id) = tcp_fixture().await;
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let replacement = TcpListener::bind(addr).await.unwrap();
        let new_key = ListenerKey { socket_token: 2, ..key };
        let inspector = Arc::new(FakeInspector {
            listeners: move |_| Ok(vec![new_key]),
            verify: move |_, expected, _| if expected == new_key { Ok(true) } else { Err(denied()) },
        });
        let (_client, task) = relay(&f, &scope, &id, inspector.clone());
        assert_eq!(task.await.unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let (mut service, _) = replacement.accept().await.unwrap();
        assert_eq!(service.read(&mut [0]).await.unwrap(), 0);
        assert!(f.host.lock().ops.services.registry.open_tcp(&scope, &id).is_err());
        f.host.refresh_services(&scope, inspector, true).await.unwrap();
        assert_ne!(f.host.lock().ops.services.registry.snapshot(&scope)[0].id, id);
    }).await;
}

#[tokio::test]
async fn revocation_cancels_inflight_accept_proof() {
    within(async {
        let (f, scope, listener, key, id) = tcp_fixture().await;
        let (entered, waiting) = oneshot::channel();
        let entered = Mutex::new(Some(entered));
        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(blocked);
        let inspector = Arc::new(FakeInspector {
            listeners: move |_| Ok(vec![key]),
            verify: move |_, _, _| {
                entered.lock().unwrap().take().unwrap().send(()).unwrap();
                let _ = blocked.lock().unwrap().recv();
                Ok(true)
            },
        });
        let (_client, task) = relay(&f, &scope, &id, inspector);
        let (mut service, _) = listener.accept().await.unwrap();
        waiting.await.unwrap();
        let registry = f.host.state.try_lock().expect("Host lock held during proof").ops.services.registry.clone();
        assert!(registry.entries.try_lock().is_ok(), "registry entries lock held during proof");
        registry.revoke_service(&id);
        assert_eq!(timeout(Duration::from_millis(200), task).await.unwrap().unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(service.read(&mut [0]).await.unwrap(), 0);
        release.send(()).unwrap();
    }).await;
}

#[tokio::test]
async fn active_relay_requires_listener_and_continued_peer_proof() {
    for listener_removed in [false, true] {
        within(async {
            let (f, scope, listener, key, id) = tcp_fixture().await;
            let listener_present = Arc::new(AtomicBool::new(true));
            let proof_present = Arc::new(AtomicBool::new(true));
            let (mut client, task) = relay(&f, &scope, &id, Arc::new(FakeInspector {
                listeners: {
                    let listener_present = listener_present.clone();
                    move |_| Ok(listener_present.load(Relaxed).then_some(key).into_iter().collect())
                },
                verify: {
                    let proof_present = proof_present.clone();
                    move |_, _, _| Ok(proof_present.load(Relaxed))
                },
            }));
            let (mut service, _) = listener.accept().await.unwrap();
            client.write_all(b"ping").await.unwrap();
            service.read_exact(&mut [0; 4]).await.unwrap();
            if listener_removed {
                drop(listener);
                listener_present.store(false, Relaxed);
            } else {
                proof_present.store(false, Relaxed);
            }
            assert_eq!(task.await.unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(service.read(&mut [0]).await.unwrap(), 0);
            if listener_removed {
                assert!(f.host.lock().ops.services.registry.open_tcp(&scope, &id).is_err());
            }
        }).await;
    }
}

#[tokio::test]
async fn recursive_catalog_ownership_ignores_unrelated_and_prunes_on_sync() {
    const GRAND: &str = "ses_00000000000000000000000003";
    const OTHER: &str = "ses_00000000000000000000000004";
    let mut catalog = fixture_catalog();
    let mut grand = find_tab(&catalog, CHILD).unwrap().1.clone();
    grand.id = GRAND.into();
    grand.parent_session_id = Some(CHILD.into());
    let mut other = grand.clone();
    other.id = OTHER.into();
    other.parent_host_id = Some("different-host".into());
    let (r, _) = super::super::tab_position(&catalog, CHILD).unwrap();
    catalog.rooms[r].tabs.extend([grand, other]);
    let f = running_fixture(catalog).await;
    let (scope, registry, tabs, inspector) = {
        let mut st = f.host.lock();
        let scope = ParentScope { host: st.catalog.host_id.clone(), ..scope() };
        let mut listeners = HashMap::new();
        let mut tabs = Vec::new();
        for (i, session) in [PARENT, CHILD, GRAND, OTHER].into_iter().enumerate() {
            let tab = find_tab(&st.catalog, session).unwrap().1.clone();
            let owner = st.service_root(&Run::from(&tab)).unwrap();
            let excluded = ListenerKey { owner, bind_addr: Ipv4Addr::new(127, 0, 0, 2), ..key(Protocol::Tcp, 7000, 20) };
            let exposed = ListenerKey { owner, ..key(Protocol::Tcp, 8000 + i as u16, i as u64) };
            let conflict = ListenerKey { owner, ..key(Protocol::Tcp, 9000, i as u64) };
            listeners.insert(owner, vec![exposed, exposed, excluded, conflict]);
            tabs.push(tab);
        }
        st.record_service_child(&tabs[1], &tabs[0]);
        st.record_service_child(&tabs[2], &tabs[1]);
        st.record_service_child(&tabs[3], &tabs[1]);
        let inspector = Arc::new(FakeInspector {
            listeners: move |root| listeners.get(&root).cloned().ok_or_else(denied),
            verify: |_, _, _| Err(denied()),
        });
        (scope, st.ops.services.registry.clone(), tabs, inspector)
    };
    f.host.refresh_services(&scope, inspector.clone(), true).await.unwrap();
    let mut offered = registry.snapshot(&scope);
    offered.sort_by_key(|s| s.port);
    assert_eq!(offered.iter().map(|s| s.port).collect::<Vec<_>>(), [8000, 8001, 8002]);
    let (_, _, grand_live) = registry.open_tcp(&scope, &offered[2].id).unwrap();
    let live_ptys: Vec<super::super::PtyInfo> = tabs.iter().filter(|tab| tab.id != CHILD).map(|tab| {
        let (pty_id, pid) = pty_identity(tab).unwrap();
        serde_json::from_value(serde_json::json!({
            "pty_id": pty_id, "session_id": tab.id, "run_generation": tab.run_generation,
            "pid": pid, "cols": 80, "rows": 24,
        })).unwrap()
    }).collect();
    f.host.reconcile(&mut f.host.lock(), &live_ptys);
    assert_eq!(registry.snapshot(&scope)[0].id, offered[0].id);
    assert!(grand_live.has_changed().is_err());
    f.host.refresh_services(&scope, inspector, true).await.unwrap();
    assert_eq!(registry.snapshot(&scope).len(), 2);
}

#[tokio::test]
async fn refresh_drops_observations_for_runs_exited_mid_scan() {
    within(async {
        let f = running_fixture(fixture_catalog()).await;
        let (scope, child, registry) = {
            let mut st = f.host.lock();
            let parent = find_tab(&st.catalog, PARENT).unwrap().1.clone();
            let child = find_tab(&st.catalog, CHILD).unwrap().1.clone();
            st.record_service_child(&child, &parent);
            let scope = ParentScope { host: st.catalog.host_id.clone(), run: Run::from(&parent) };
            (scope, Run::from(&child), st.ops.services.registry.clone())
        };
        let child_root = f.host.lock().service_root(&child).unwrap();
        let child_key = ListenerKey { owner: child_root, ..key(Protocol::Tcp, 9100, 1) };
        let parent_key = key(Protocol::Tcp, 9200, 2);
        let (entered, waiting) = oneshot::channel();
        let entered = Mutex::new(Some(entered));
        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(blocked);
        let host = f.host.clone();
        let inspector = Arc::new(FakeInspector {
            listeners: move |root| {
                assert!(host.state.try_lock().is_ok(), "Host lock held during OS scan");
                if root == child_root {
                    entered.lock().unwrap().take().unwrap().send(()).unwrap();
                    blocked.lock().unwrap().recv().map_err(io::Error::other)?;
                    Ok(vec![child_key])
                } else {
                    Ok(vec![parent_key])
                }
            },
            verify: |_, _, _| Err(denied()),
        });
        let (host, scan_scope) = (f.host.clone(), scope.clone());
        let scan = tokio::spawn(async move { host.refresh_services(&scan_scope, inspector, true).await });
        waiting.await.unwrap();
        f.host.lock().ops.services.revoke_run(&child.session, child.generation);
        release.send(()).unwrap();
        scan.await.unwrap().unwrap();
        let offered = registry.snapshot(&scope);
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].port, parent_key.port);
    }).await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn os_inspector_checks_process_identity_and_socket_lifetime() {
    let root = inspect::identity(std::process::id()).unwrap();
    let inspector = inspect::OsInspector;
    let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind(addr).await.unwrap();
    let excluded = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 2), 0)).await;
    let wildcard_tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
    let wildcard_udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
    let found = inspector.listeners(root).unwrap();
    for (proto, port) in [
        (Protocol::Tcp, wildcard_tcp.local_addr().unwrap().port()),
        (Protocol::Udp, wildcard_udp.local_addr().unwrap().port()),
    ] {
        assert!(!found.iter().any(|k| k.proto == proto && k.port == port));
        let wildcard = ListenerKey { bind_addr: Ipv4Addr::UNSPECIFIED, ..key(proto, port, 1) };
        let registry = Registry::default();
        let scope = scope();
        registry.reconcile(&scope, HashMap::from([(wildcard, (scope.run.clone(), root))]));
        assert!(registry.snapshot(&scope).is_empty());
    }
    let find = |protocol| inspector.listeners(root).unwrap().into_iter()
        .find(|k| k.proto == protocol && k.port == addr.port()).unwrap();
    let previous = find(Protocol::Tcp);
    let registry = Registry::default();
    let scope = scope();
    let old = add(&registry, &scope, previous);
    let (_, _, live) = registry.open_tcp(&scope, &old).unwrap();
    assert_eq!(find(Protocol::Udp).bind_addr, Ipv4Addr::LOCALHOST);
    if let Ok(excluded) = excluded {
        assert!(!inspector.listeners(root).unwrap().iter().any(|k| k.port == excluded.local_addr().unwrap().port()));
    }
    drop(tcp);
    let _replacement = TcpListener::bind(addr).await.unwrap();
    let replacement = find(Protocol::Tcp);
    assert_ne!(previous.socket_token, replacement.socket_token);
    assert_ne!(old, add(&registry, &scope, replacement));
    assert!(live.has_changed().is_err());
    assert!(inspector.listeners(Process { start: root.start + 1, ..root }).is_err());
    drop(udp);
}

#[test]
fn service_pools_leave_quic_control_headroom_and_release_slots_after_drop() {
    let registry = Registry::default();
    let cases = [(&registry.approvals, 16), (&registry.opens, 32), (&registry.adapters, 16)];
    let [mut approvals, mut opens, mut adapters] = cases.map(|(slots, cap)| {
        let held = (0..cap).map(|_| slots.take().unwrap()).collect::<Vec<_>>();
        assert_eq!(slots.take().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        held
    });
    assert_eq!(64 - approvals.len() - opens.len(), 16);
    for ((slots, _), held) in cases.into_iter().zip([&mut approvals, &mut opens, &mut adapters]) {
        drop(held.pop().unwrap());
        held.push(slots.take().unwrap());
        assert_eq!(slots.take().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn adapter_peer_observer_revokes_on_exit_even_with_socket_still_open() {
    within(async {
        let mut catalog = fixture_catalog();
        let parent = &mut catalog.rooms[0].tabs[0];
        parent.runtime = TabRuntimeState::Running { pty_id: parent.pty_id.unwrap(), pid: std::process::id() };
        let parent = parent.clone();
        let f = Fixture::new(catalog).await;
        let token = {
            let mut st = f.host.lock();
            st.ops.services.capture_root(&parent);
            st.tokens.issue(PARENT, 1).unwrap()
        };
        let (mut holder, inherited) = std::os::unix::net::UnixStream::pair().unwrap();
        let duplicate: std::os::fd::OwnedFd = inherited.try_clone().unwrap().into();
        let mut child = tokio::process::Command::new("/bin/sleep").arg("10")
            .stdin(std::process::Stdio::from(duplicate)).kill_on_drop(true).spawn().unwrap();
        let peer = AdapterPeer::from_pid(child.id().unwrap()).unwrap();
        let registration = f.host.register_service_adapter(&token, peer).await.unwrap();
        let mut live = registration.live.clone();
        let registered = async move {
            let result = registration.observe_peer().await;
            drop(registration);
            result
        };
        let exit = async { child.kill().await.unwrap(); };
        let (result, ()) = tokio::join!(registered, exit);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(live.changed().await.is_err());
        // The retained socket endpoint could still exchange data despite peer exit.
        use std::io::{Read, Write};
        (&inherited).write_all(b"x").unwrap();
        let mut byte = [0];
        holder.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'x']);
    }).await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn adapter_peer_proof_fails_after_reparent() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    within(async {
        // The shell is the session root. Its child remains alive after the
        // shell exits, but no longer belongs to that root's process tree.
        let mut root = tokio::process::Command::new("/bin/sh")
            .args(["-c", "sleep 10 & echo $!; read line"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let root_id = inspect::identity(root.id().unwrap()).unwrap();
        let mut output = BufReader::new(root.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).await.unwrap();
        let peer = inspect::identity(line.trim().parse().unwrap()).unwrap();
        verify_adapter_peer(root_id, peer).unwrap();
        drop(root.stdin.take());
        root.wait().await.unwrap();
        assert_eq!(inspect::identity(peer.pid), Some(peer));
        let result = verify_adapter_peer(root_id, peer);
        // SAFETY: the identity was just rechecked, and the peer was created by this test.
        unsafe { libc::kill(peer.pid as i32, libc::SIGTERM); }
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }).await;
}


