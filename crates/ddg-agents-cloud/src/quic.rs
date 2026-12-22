//! Cloud v1 rendezvous responses. Do not log grants or endpoint identifiers.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedEndpoint {
    pub machine_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperatorRelay {
    pub relay_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub host_endpoint_id: String,
    pub relay_url: String,
    pub grant_id: Uuid,
    pub host_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    pub operator_session_id: Uuid,
    pub organization_id: Uuid,
    pub machine_id: Uuid,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeaseBody<'a> {
    pub grant_id: Uuid,
    pub operator_endpoint_id: &'a str,
    pub host_endpoint_id: &'a str,
}

#[derive(Deserialize)]
pub(crate) struct ReleasedLease {
    pub released: bool,
}
