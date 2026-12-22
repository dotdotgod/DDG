use std::{env, net::SocketAddr, process::Stdio, sync::Arc, time::Duration};

mod wan;

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey,
    endpoint::{Connection, ConnectionError, QuicTransportConfig, presets},
};
use iroh_relay::server::{Access, AccessControl, ClientRequest, RelayConfig, Server, ServerConfig};
use reqwest::{Client, Method, StatusCode};
use tokio::{process::Command, sync::Mutex, time};

const ALPN: &[u8] = b"ddg-mesh-poc/1";
const CONTROL: &str = "http://127.0.0.1:48761";
const LEASE_PERIOD: Duration = Duration::from_millis(300);
const REVOKED: u32 = 2;
const LABEL_MAX: usize = 64;
const USAGE: &str = "mesh-poc id\n\
    mesh-poc host <LAN-IP:port> <relay-url> <existing-ddg-test-session-id>\n\
    mesh-poc client <host-id> <LAN-IP:port> <relay-url> direct|relay <probe-label> [--wait]\n\
    mesh-poc relay <LAN-IP:port> <host-id> <operator-id>\n\
    mesh-poc revoke\n\
    mesh-poc wan-host <local-ip:port> <session>\n\
    mesh-poc wan-client <host-id> <local-ip:port> <label> <host-relay-url>";

fn hex32(value: &str) -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).context("expected 64 hex digits")?;
    Ok(bytes)
}

fn secret() -> Result<SecretKey> {
    let key = env::var("POC_KEY").context("missing POC_KEY")?;
    Ok(SecretKey::from_bytes(
        &hex32(&key).context("invalid POC_KEY")?,
    ))
}

fn endpoint_id(value: &str) -> Result<EndpointId> {
    let bytes = hex32(value)?;
    ensure!(value == hex::encode(bytes), "ID must use lowercase hex");
    Ok(EndpointId::from_bytes(&bytes)?)
}

fn lan_addr(value: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = value.parse()?;
    ensure!(
        !addr.ip().is_unspecified() && addr.port() != 0,
        "specify the interface IP and port"
    );
    Ok(addr)
}

fn relay_mode(url: RelayUrl) -> RelayMode {
    RelayMode::Custom(iroh::RelayConfig::new(url, None).into())
}

fn endpoint(key: SecretKey) -> iroh::endpoint::Builder {
    Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .clear_address_lookup()
        .transport_config(
            QuicTransportConfig::builder()
                .keep_alive_interval(Duration::from_secs(2))
                .build(),
        )
}

struct Control {
    http: Client,
    token: String,
}

impl Control {
    fn new() -> Result<Self> {
        let token = env::var("POC_TOKEN").context("missing POC_TOKEN")?;
        hex32(&token).context("invalid POC_TOKEN")?;
        Ok(Self {
            http: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(LEASE_PERIOD)
                .build()?,
            token,
        })
    }

    async fn request(&self, method: Method, path: &str) -> reqwest::Result<StatusCode> {
        Ok(self
            .http
            .request(method, format!("{CONTROL}{path}"))
            .bearer_auth(&self.token)
            .send()
            .await?
            .status())
    }

    async fn allows(&self, path: &str) -> bool {
        matches!(
            self.request(Method::GET, path).await,
            Ok(StatusCode::NO_CONTENT)
        )
    }
}

#[derive(Debug)]
struct Allowlist([EndpointId; 2]);

impl AccessControl for Allowlist {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        if self.0.contains(&request.endpoint_id()) {
            Access::Allow
        } else {
            Access::Deny { reason: None }
        }
    }
}

async fn relay(bind: SocketAddr, ids: [EndpointId; 2]) -> Result<()> {
    let mut config = RelayConfig::new(bind);
    config.access = Arc::new(Allowlist(ids));
    let mut server_config = ServerConfig::default();
    server_config.relay = Some(config);
    let mut server = Server::spawn(server_config).await?;
    println!(
        "relay ready http://{}",
        server.http_addr().context("no HTTP listener")?
    );
    tokio::select! {
        result = server.join() => result??,
        result = tokio::signal::ctrl_c() => { result?; server.shutdown().await?; },
    }
    Ok(())
}

fn valid_label(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= LABEL_MAX && bytes.iter().all(u8::is_ascii_alphanumeric)
}

async fn ddg(args: &[&str]) -> Result<serde_json::Value> {
    let output = Command::new("ddg")
        .args(["--json", "-H", "local", "session"])
        .args(args)
        .env_remove("POC_KEY")
        .env_remove("POC_TOKEN")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("starting local ddg")?;
    ensure!(
        output.status.success(),
        "local ddg session {} failed: {}",
        args[0],
        output.status
    );
    Ok(serde_json::from_slice(&output.stdout).context("invalid local ddg JSON")?)
}

async fn screen(session: &str) -> Result<serde_json::Value> {
    ddg(&["read", session, "--lines", "24", "--max-bytes", "8192"]).await
}

fn proof(text: &str, marker: &str) -> Option<(u32, u64)> {
    text.lines().find_map(|line| {
        let (pid, count) = line
            .trim()
            .strip_prefix(marker)?
            .strip_prefix(' ')?
            .split_once(' ')?;
        let (pid, count) = (pid.parse().ok()?, count.parse().ok()?);
        (pid > 0 && count > 0).then_some((pid, count))
    })
}

async fn probe(session: &str, label: &str) -> Result<String> {
    let generation = screen(session).await?["run_generation"]
        .as_u64()
        .context("missing DDG run generation")?;
    let marker = format!(
        "MESH{}",
        hex::encode(&SecretKey::generate().to_bytes()[..8])
    );
    // The client label never enters the PTY; split the marker so the echoed command cannot match.
    let command = format!(
        "p=$((p+1)); printf '\\n%s%s %s %s\\n' MESH {} \"$$\" \"$p\"",
        &marker[4..]
    );
    ddg(&[
        "send",
        session,
        &command,
        "--expect-gen",
        &generation.to_string(),
        "--enter",
    ])
    .await?;
    loop {
        let result = screen(session).await?;
        ensure!(
            result["run_generation"].as_u64() == Some(generation),
            "DDG session restarted"
        );
        let text = result["text"].as_str().context("missing DDG screen text")?;
        if let Some((pid, count)) = proof(text, &marker) {
            return Ok(format!("probe={label} pty_pid={pid} counter={count}"));
        }
        time::sleep(Duration::from_millis(50)).await;
    }
}

async fn serve(
    conn: Connection,
    host: EndpointId,
    control: &Control,
    session: &str,
    lock: &Mutex<()>,
) -> Result<()> {
    let peer = conn.remote_id();
    let path = format!(
        "/lease/{}/{}",
        hex::encode(host.as_bytes()),
        hex::encode(peer.as_bytes())
    );
    let started = time::Instant::now();
    if !control.allows(&path).await {
        conn.close(1u32.into(), b"denied");
        println!("denied operator={}", hex::encode(peer.as_bytes()));
        return Ok(());
    }
    let guard = async {
        let mut ticks = time::interval_at(started + LEASE_PERIOD, LEASE_PERIOD);
        ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            if !control.allows(&path).await {
                break;
            }
        }
    };
    let stream = async {
        let (mut tx, mut rx) = conn.accept_bi().await?;
        let label = rx.read_to_end(LABEL_MAX).await?;
        ensure!(valid_label(&label), "invalid probe label");
        let response = {
            let _serial = lock.lock().await;
            time::timeout(
                Duration::from_secs(5),
                probe(session, std::str::from_utf8(&label)?),
            )
            .await??
        };
        tx.write_all(&u16::try_from(response.len())?.to_be_bytes())
            .await?;
        tx.write_all(response.as_bytes()).await?;
        conn.closed().await;
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        biased;
        _ = guard => {
            conn.close(REVOKED.into(), b"revoked");
            println!("revoked operator={}", hex::encode(peer.as_bytes()));
            Ok(())
        },
        result = stream => {
            if result.is_err() { conn.close(3u32.into(), b"probe failed"); }
            result
        },
    }
}

fn validate_session(session: &str) -> Result<()> {
    ensure!(
        session
            .strip_prefix("ses_")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())),
        "expected existing DDG ses_ ID"
    );
    Ok(())
}

async fn host(bind: SocketAddr, url: RelayUrl, session: &str) -> Result<()> {
    validate_session(session)?;
    let control = Control::new()?;
    let ep = endpoint(secret()?)
        .clear_ip_transports()
        .bind_addr(bind)?
        .relay_mode(relay_mode(url.clone()))
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
    let id = ep.id();
    println!(
        "host listening id={} direct={bind} relay={url}",
        hex::encode(id.as_bytes())
    );
    accept_probes(ep, control, session).await
}

async fn accept_probes(ep: Endpoint, control: Control, session: &str) -> Result<()> {
    let id = ep.id();
    let control = Arc::new(control);
    let lock = Arc::new(Mutex::new(()));
    while let Some(incoming) = ep.accept().await {
        let (control, session, lock) = (control.clone(), session.to_owned(), lock.clone());
        tokio::spawn(async move {
            let result = async {
                let conn = incoming.await?;
                serve(conn, id, &control, &session, &lock).await
            }
            .await;
            if let Err(err) = result {
                eprintln!("connection ended: {err:#}");
            }
        });
    }
    Ok(())
}

async fn client(
    id: EndpointId,
    bind: SocketAddr,
    url: RelayUrl,
    mode: &str,
    label: &str,
    wait: bool,
) -> Result<()> {
    ensure!(
        valid_label(label.as_bytes()),
        "probe label must be 1–64 ASCII alphanumeric characters"
    );
    let builder = endpoint(secret()?);
    let addr = EndpointAddr::new(id);
    let (builder, addr) = match mode {
        "direct" => (
            builder.relay_mode(RelayMode::Disabled),
            addr.with_ip_addr(bind),
        ),
        "relay" => (
            builder
                .clear_ip_transports()
                .relay_mode(relay_mode(url.clone())),
            addr.with_relay_url(url),
        ),
        _ => bail!("expected direct or relay"),
    };
    let ep = builder.bind().await?;
    let conn = time::timeout(Duration::from_secs(10), ep.connect(addr, ALPN)).await??;
    let (response, _rx) = exchange_probe(&conn, label).await?;
    let mut observed = false;
    for path in conn.paths().iter().filter(|p| p.is_selected()) {
        ensure!(
            (mode == "direct" && path.is_ip()) || (mode == "relay" && path.is_relay()),
            "unexpected selected path: {:?}",
            path.remote_addr()
        );
        let stats = path.stats();
        println!(
            "path={mode} selected=true remote={:?} stream_frames_tx={} stream_frames_rx={}",
            path.remote_addr(),
            stats.frame_tx.stream,
            stats.frame_rx.stream
        );
        observed = true;
    }
    ensure!(observed, "no selected QUIC path to report");
    println!("{}", std::str::from_utf8(&response)?);
    if wait {
        match conn.closed().await {
            ConnectionError::ApplicationClosed(close)
                if close.error_code == REVOKED.into() && close.reason == b"revoked"[..] =>
            {
                println!("closed code={REVOKED} reason=revoked");
            }
            err => return Err(err.into()),
        }
    } else {
        conn.close(0u32.into(), b"done");
    }
    ep.close().await;
    Ok(())
}

async fn exchange_probe(
    conn: &Connection,
    label: &str,
) -> Result<(Vec<u8>, iroh::endpoint::RecvStream)> {
    let exchange = async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        tx.write_all(label.as_bytes()).await?;
        tx.finish()?;
        let mut length = [0; 2];
        rx.read_exact(&mut length).await?;
        let length = usize::from(u16::from_be_bytes(length));
        ensure!((1..=256).contains(&length), "invalid proof length");
        let mut proof = vec![0; length];
        rx.read_exact(&mut proof).await?;
        Ok::<_, anyhow::Error>((proof, rx))
    };
    match time::timeout(Duration::from_secs(10), exchange).await? {
        Ok(response) => Ok(response),
        Err(err) => match conn.close_reason() {
            Some(reason) => Err(reason.into()),
            None => Err(err),
        },
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["id"] => println!("{}", hex::encode(secret()?.public().as_bytes())),
        ["host", bind, url, session] => host(lan_addr(bind)?, url.parse()?, session).await?,
        ["client", id, bind, url, mode, label]
        | ["client", id, bind, url, mode, label, "--wait"] => {
            client(
                endpoint_id(id)?,
                lan_addr(bind)?,
                url.parse()?,
                mode,
                label,
                args.len() == 7,
            )
            .await?
        }
        ["relay", bind, host, operator] => {
            relay(
                lan_addr(bind)?,
                [endpoint_id(host)?, endpoint_id(operator)?],
            )
            .await?
        }
        ["revoke"] => {
            let status = Control::new()?.request(Method::POST, "/revoke").await?;
            ensure!(status.is_success(), "POST /revoke: {status}");
            println!("POST /revoke: {status}");
        }
        ["wan-host", bind, session] => wan::host(lan_addr(bind)?, session).await?,
        ["wan-client", id, bind, label, url] => {
            wan::client(endpoint_id(id)?, lan_addr(bind)?, label, url.parse()?).await?
        }
        ["--help"] | ["-h"] => println!("{USAGE}"),
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_probe_label_and_key_encoding() {
        assert!(valid_label(b"Probe42"));
        for bad in [
            b"".as_slice(),
            b"a b",
            b"a;id",
            b"a\n",
            b"a_1",
            &[b'A'; LABEL_MAX + 1],
        ] {
            assert!(!valid_label(bad));
        }
        let key = SecretKey::from_bytes(&[42; 32]).public();
        let id = hex::encode(key.as_bytes());
        assert_eq!(endpoint_id(&id).unwrap(), key);
        assert!(endpoint_id(&id.to_ascii_uppercase()).is_err());
        assert!(hex32("ab").is_err());
    }

    #[test]
    fn extracts_only_current_numeric_proof() {
        let screen = "old history\nMESHold 3 5\n$ printf MESH abc\nMESHabc 123 4\nmore history";
        assert_eq!(proof(screen, "MESHabc"), Some((123, 4)));
        for bad in [
            "MESHabc 123 4 unrelated",
            "prefix MESHabc 123 4",
            "MESHabc 0 1",
            "MESHabcd 123 4",
        ] {
            assert_eq!(proof(bad, "MESHabc"), None);
        }
    }
}
