use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
};

use iroh::{TransportAddr, Watcher, endpoint::PathId};

use super::{
    ALPN, Connection, Control, Duration, EndpointAddr, EndpointId, RelayMode, RelayUrl, Result,
    SecretKey, accept_probes, endpoint, exchange_probe, time, valid_label, validate_session,
};
use anyhow::{Context, ensure};

const PATH_WAIT: Duration = Duration::from_secs(35);

fn private_bind(bind: SocketAddr) -> bool {
    matches!(bind, SocketAddr::V4(addr) if addr.ip().is_private())
}

fn public_v4(ip: Ipv4Addr) -> bool {
    // Conservatively exclude IPv4 special-use blocks, including Tailscale's CGNAT range.
    !ip.is_private()
        && !matches!(
            ip.octets(),
            [0 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        )
}

fn builder(bind: SocketAddr, key: SecretKey) -> Result<iroh::endpoint::Builder> {
    ensure!(
        private_bind(bind),
        "specify the physical interface's private (RFC 1918) IPv4 address"
    );
    Ok(endpoint(key)
        .clear_ip_transports()
        .bind_addr(bind)?
        .relay_mode(RelayMode::Default))
}

pub(super) async fn host(bind: SocketAddr, session: &str) -> Result<()> {
    validate_session(session)?;
    let control = Control::new()?;
    let ep = builder(bind, SecretKey::generate())?
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
    time::timeout(PATH_WAIT, ep.online())
        .await
        .context("no home relay online within 35s")?;
    let status = ep.home_relay_status().get();
    let relay = status
        .iter()
        .find(|r| r.is_connected())
        .context("no connected home relay")?
        .url();
    println!(
        "wan-host ready id={} bind={bind} relay={relay}",
        hex::encode(ep.id().as_bytes())
    );
    accept_probes(ep, control, session).await
}

fn selected_public_path(conn: &Connection) -> Option<(PathId, SocketAddr, u64, u64)> {
    conn.paths().iter().find_map(|path| {
        let TransportAddr::Ip(addr @ SocketAddr::V4(v4)) = path.remote_addr() else {
            return None;
        };
        if !path.is_selected() || !public_v4(*v4.ip()) {
            return None;
        }
        let stats = path.stats();
        Some((
            path.id(),
            *addr,
            stats.frame_tx.stream,
            stats.frame_rx.stream,
        ))
    })
}

fn stream_evidence(before: (u64, u64), after: (u64, u64), total: (u64, u64)) -> Option<(u64, u64)> {
    let delta = (
        after.0.checked_sub(before.0)?,
        after.1.checked_sub(before.1)?,
    );
    (delta.0 > 0 && delta.1 > 0 && delta == total).then_some(delta)
}

pub(super) async fn client(
    id: EndpointId,
    bind: SocketAddr,
    label: &str,
    relay: RelayUrl,
) -> Result<()> {
    ensure!(
        valid_label(label.as_bytes()),
        "probe label must be 1–64 ASCII alphanumeric characters"
    );
    ensure!(
        RelayMode::Default.relay_map().contains(&relay),
        "host relay must be in the default iroh relay map"
    );
    let key = SecretKey::generate();
    let operator = hex::encode(key.public().as_bytes());
    let builder = builder(bind, key)?;
    println!("wan-client operator={operator}; register the lease pair, then press Enter");
    let mut input = String::new();
    ensure!(
        io::stdin().read_line(&mut input)? != 0,
        "expected Enter before dialing"
    );
    let ep = builder.bind().await?;
    let addr = EndpointAddr::new(id).with_relay_url(relay);
    let (conn, id, remote, tx_before, rx_before) = time::timeout(PATH_WAIT, async {
        let conn = ep.connect(addr, ALPN).await?;
        loop {
            if let Some((id, remote, tx, rx)) = selected_public_path(&conn) {
                break Ok::<_, anyhow::Error>((conn, id, remote, tx, rx));
            }
            tokio::select! {
                reason = conn.closed() => return Err(reason.into()),
                _ = time::sleep(Duration::from_millis(100)) => {},
            }
        }
    })
    .await
    .context("no selected globally routable IPv4 path within 35s; no probe sent")??;
    println!("wan path selected remote={remote} path_id={id:?}; sending probe");
    let (response, _rx) = exchange_probe(&conn, label).await?;
    let (after_id, after_remote, tx, rx) =
        selected_public_path(&conn).context("selected public path disappeared during probe")?;
    ensure!(
        after_id == id && after_remote == remote,
        "selected public path changed during probe"
    );
    // This is the connection's first stream. Its counters must all belong to this path.
    let total = conn.stats();
    let (sent, received) = stream_evidence(
        (tx_before, rx_before),
        (tx, rx),
        (total.frame_tx.stream, total.frame_rx.stream),
    )
    .context("probe lacks exclusive public-IP STREAM evidence in both directions")?;
    println!(
        "path=wan-direct selected=true remote={remote} path_id={id:?} stream_frames_tx_delta={sent} stream_frames_rx_delta={received} (all connection STREAM frames)"
    );
    println!("{}", std::str::from_utf8(&response)?);
    conn.close(0u32.into(), b"done");
    ep.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wan_address_boundaries() {
        assert!(private_bind("192.168.1.8:7000".parse().unwrap()));
        for ip in [
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "0.0.0.0",
            "192.0.2.1",
            "169.254.1.2",
            "198.18.1.2",
            "224.0.0.1",
            "10.0.0.1",
        ] {
            assert!(!public_v4(ip.parse().unwrap()), "{ip}");
        }
        assert!(!private_bind("100.64.0.1:7000".parse().unwrap()));
        assert!(!private_bind("[fd7a:115c:a1e0::1]:7000".parse().unwrap()));
        assert!(public_v4("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn requires_all_stream_frames_to_use_the_public_path() {
        assert_eq!(stream_evidence((0, 0), (1, 2), (1, 2)), Some((1, 2)));
        assert_eq!(stream_evidence((0, 0), (1, 2), (2, 2)), None);
        assert_eq!(stream_evidence((0, 0), (1, 0), (1, 0)), None);
        assert_eq!(stream_evidence((2, 0), (1, 1), (1, 1)), None);
    }
}
