//! Loopback-only endpoints for integration tests. Accept through `Host::accept`
//! and pass a local lease callback to `Pending::authorize`.

use std::net::{Ipv4Addr, Ipv6Addr};

use iroh::{
    dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData},
    endpoint::{NetReportConfig, PortmapperConfig},
};

use super::*;

#[derive(Debug)]
struct NoDns;

type Lookup<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send>>;

impl Resolver for NoDns {
    fn lookup_ipv4(&self, _: String) -> Lookup<Ipv4Addr> {
        Box::pin(async { panic!("unexpected IPv4 DNS lookup in loopback fixture") })
    }

    fn lookup_ipv6(&self, _: String) -> Lookup<Ipv6Addr> {
        Box::pin(async { panic!("unexpected IPv6 DNS lookup in loopback fixture") })
    }

    fn lookup_txt(&self, _: String) -> Lookup<TxtRecordData> {
        Box::pin(async { panic!("unexpected TXT DNS lookup in loopback fixture") })
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(Self)
    }
}

async fn bind(host: bool) -> Endpoint {
    endpoint(SecretKey::generate(), host, RelayMode::Disabled)
        .clear_ip_transports()
        .portmapper_config(PortmapperConfig::Disabled)
        .net_report_config(NetReportConfig::minimal())
        .dns_resolver(DnsResolver::custom(NoDns))
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap()
}

pub struct LoopbackOperator {
    endpoint: Endpoint,
    target: EndpointAddr,
}

pub async fn loopback_pair() -> (Host, LoopbackOperator) {
    let host = bind(true).await;
    let target = EndpointAddr::new(host.id()).with_ip_addr(host.bound_sockets()[0]);
    let operator = LoopbackOperator {
        endpoint: bind(false).await,
        target,
    };
    (Host(host, None), operator)
}

impl LoopbackOperator {
    pub async fn connect(&self, grant: Uuid) -> Result<Stream, Error> {
        dial(
            self.endpoint.clone(),
            self.target.clone(),
            grant,
            None,
            None,
            &[],
        )
        .await
    }
}
