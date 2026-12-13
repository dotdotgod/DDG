//! The native/CLI Cloud protocol. Public views never carry bearer credentials.
pub mod auth;
pub mod client;
pub mod control;
pub mod enrollment;
pub mod mesh;
mod mesh_key;
pub use mesh_key::MeshStateKey;
pub mod origin;
pub mod store;

#[cfg(all(test, unix))]
mod tests;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid Cloud origin")]
    Origin,
    #[error("Cloud credentials do not match this audience")]
    Audience,
    #[error("invalid Cloud request input")]
    Input,
    #[error("OS randomness unavailable")]
    Random,
    #[error("Cloud transport failed")]
    Transport,
    #[error("unexpected Cloud protocol response")]
    Protocol,
    #[error("Cloud returned HTTP {status}: {code}")]
    Api { status: u16, code: ApiCode },
    #[error("not signed into this Cloud origin")]
    SignedOut,
    #[error("Cloud session cannot be recovered; run ddg cloud login")]
    ReauthRequired,
    #[error("authorization denied")]
    Denied,
    #[error("authorization expired")]
    Expired,
    #[error("authorization already consumed")]
    Consumed,
    #[error("invalid loopback callback or state")]
    Callback,
    #[error("could not listen for the loopback callback")]
    Listener,
    #[error("another enrollment or registration exists locally")]
    EnrollmentExists,
    #[error("no matching local enrollment or registration")]
    EnrollmentMismatch,
    #[error(transparent)]
    Store(#[from] store::StoreError),
}

// Only known codes may reach Display/Debug; unknown servers can echo secrets.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum ApiCode {
    #[error("authorization_pending")]
    AuthorizationPending,
    #[error("slow_down")]
    SlowDown,
    #[error("access_denied")]
    AccessDenied,
    #[error("expired_token")]
    ExpiredToken,
    #[error("already_consumed")]
    AlreadyConsumed,
    #[error("invalid_request")]
    InvalidRequest,
    #[error("invalid_grant")]
    InvalidGrant,
    #[error("session_rotation_required")]
    SessionRotationRequired,
    #[error("session_rotated_retry")]
    SessionRotatedRetry,
    #[error("session_expired")]
    SessionExpired,
    #[error("session_revoked")]
    SessionRevoked,
    #[error("token_reuse")]
    TokenReuse,
    #[error("enrollment_not_found")]
    EnrollmentNotFound,
    #[error("enrollment_expired")]
    EnrollmentExpired,
    #[error("enrollment_not_approved")]
    EnrollmentNotApproved,
    #[error("enrollment_denied")]
    EnrollmentDenied,
    #[error("invalid_exchange_proof")]
    InvalidExchangeProof,
    #[error("host_already_enrolled")]
    HostAlreadyEnrolled,
    #[error("machine_revoked")]
    MachineRevoked,
    #[error("credential_unknown")]
    CredentialUnknown,
    #[error("credential_superseded")]
    CredentialSuperseded,
    #[error("credential_pending_expired")]
    CredentialPendingExpired,
    #[error("host_id_mismatch")]
    HostIdMismatch,
    #[error("mesh_personal_org_only")]
    MeshPersonalOrgOnly,
    #[error("mesh_control_not_ready")]
    MeshControlNotReady,
    #[error("mesh_node_exists")]
    MeshNodeExists,
    #[error("mesh_node_not_found")]
    MeshNodeNotFound,
    #[error("mesh_node_not_joining")]
    MeshNodeNotJoining,
    #[error("mesh_promotion_revoked")]
    MeshPromotionRevoked,
    #[error("mesh_node_not_active")]
    MeshNodeNotActive,
    #[error("mesh_route_revision_conflict")]
    MeshRouteRevisionConflict,
    #[error("mesh_exposure_conflict")]
    MeshExposureConflict,
    #[error("mesh_observation_sequence_conflict")]
    MeshObservationSequenceConflict,
    #[error("mesh_observation_rate_limited")]
    MeshObservationRateLimited,
    #[error("unrecognized error")]
    #[serde(other)]
    Unknown,
}

#[derive(Clone)]
pub(crate) struct Secret(Zeroizing<String>);

impl Secret {
    fn random(prefix: &str) -> Result<Self> {
        let mut bytes = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *bytes).map_err(|_| Error::Random)?;
        let mut secret = Zeroizing::new(prefix.to_owned());
        URL_SAFE_NO_PAD.encode_string(bytes.as_slice(), &mut secret);
        Ok(Self(secret))
    }

    fn raw(&self) -> &str {
        &self.0
    }

    fn check(&self, prefix: &str) -> Result<()> {
        if self.raw().strip_prefix(prefix).is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        }) {
            Ok(())
        } else {
            Err(Error::Protocol)
        }
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

// Secret is crate-private; its only serialized copies are wire requests and
// secure storage. Public summaries are separate types, not envelope views.
impl Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(self.raw())
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(d).map(|s| Self(Zeroizing::new(s)))
    }
}

fn digest(input: &str) -> String {
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(input.as_bytes()))
}
