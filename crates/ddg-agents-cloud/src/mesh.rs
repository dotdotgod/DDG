//! Cloud v1 mesh wire types. Sidecar IPC deliberately uses separate projections.
use crate::Secret;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Join {
    pub mesh_node_id: Uuid,
    pub control_url: String,
    pre_auth_key: Secret,
    pub expires_at: String,
    pub mesh_generation: u64,
}

impl Join {
    /// Pass only to the local sidecar, never to output or persistent metadata.
    pub fn pre_auth_key(&self) -> &str {
        self.pre_auth_key.raw()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmedNode {
    pub mesh_node_id: Uuid,
    pub headscale_node_id: String,
    pub node_public_key: String,
    pub mesh_ip: IpAddr,
    pub mesh_generation: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Confirm<'a> {
    pub mesh_node_id: Uuid,
    pub node_public_key: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Leave {
    pub mesh_node_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    pub active: bool,
    pub lease_ttl_seconds: u64,
    pub mesh_node_id: Option<Uuid>,
    pub allowed_operator_keys: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Http,
    Tcp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Route {
    pub exposure_id: Uuid,
    pub route_slug: String,
    pub label: String,
    pub protocol: Protocol,
    pub target_port: u16,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedRoute {
    #[serde(flatten)]
    pub route: Route,
    pub preview_route_prefix: String,
    pub preview_host: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteSnapshot {
    pub snapshot_revision: u64,
    pub routes: Vec<Route>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedSnapshot {
    pub snapshot_revision: u64,
    pub routes: Vec<PublishedRoute>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
    pub state: String,
    pub mesh_node_id: Option<Uuid>,
    pub headscale_node_id: Option<String>,
    pub node_public_key: Option<String>,
    pub mesh_ip: Option<IpAddr>,
    pub routes: Vec<PublishedRoute>,
    pub observations: Vec<ObservationView>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PathKind {
    Direct,
    Derp,
    Disconnected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Freshness {
    Fresh,
    Stale,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub observer_mesh_node_id: Uuid,
    pub target_machine_id: Uuid,
    pub target_mesh_node_id: Uuid,
    pub path_kind: PathKind,
    pub derp_region_code: Option<String>,
    pub observed_at: String,
    pub sequence: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationView {
    pub observer_session_id: Uuid,
    pub observer_label: String,
    pub observer_client_kind: String,
    pub path_kind: PathKind,
    pub derp_region_code: Option<String>,
    pub observed_at: String,
    pub received_at: String,
    pub freshness: Freshness,
    pub remaining_fresh_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationReceipt {
    pub mesh_node_id: Uuid,
    pub headscale_node_id: String,
    pub freshness: Freshness,
    pub remaining_fresh_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMeta {
    pub pending_policy_decisions: Vec<String>,
    pub operator_multi_org_tsnet_mode: Option<String>,
}
