use crate::{
    ApiCode, Error, Result, Secret, auth::Operator, client::Client, digest, origin::Audience,
    store::Store,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone)]
pub struct Host {
    client: Client,
    store: Store,
    audience: Audience,
    operation: Option<crate::control::Operation>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentProof {
    pub host_id: String,
    pub exchange_challenge: String,
    pub enrollment_nonce: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostMetadata {
    pub os: Option<String>,
    pub arch: Option<String>,
    pub host_version: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EnrollmentRequest<'a> {
    host_id: &'a str,
    exchange_challenge: &'a str,
    display_name: &'a str,
    preferred_org_id: Option<Uuid>,
    #[serde(flatten)]
    metadata: &'a HostMetadata,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentStart {
    pub enrollment_id: Uuid,
    pub approve_url: String,
    pub user_code: String,
    pub expires_in: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    Pending,
    Approved,
    Denied,
    Expired,
    Consumed,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentApproval {
    pub enrollment_id: Uuid,
    pub status: ApprovalState,
    pub organization_id: Option<Uuid>,
    pub display_name: Option<String>,
    pub machine_id: Option<Uuid>,
    pub expires_at: String,
}

impl Operator {
    pub async fn start_enrollment(
        &self,
        proof: &EnrollmentProof,
        display_name: &str,
        metadata: &HostMetadata,
        preferred_org_id: Option<Uuid>,
    ) -> Result<EnrollmentStart> {
        let mut grant: EnrollmentStart = self
            .request(
                Method::POST,
                "/v1/machines/enrollments",
                Some(&EnrollmentRequest {
                    host_id: &proof.host_id,
                    exchange_challenge: &proof.exchange_challenge,
                    display_name,
                    preferred_org_id,
                    metadata,
                }),
                201,
            )
            .await?;
        grant.approve_url = self
            .client()
            .browser_url(&grant.approve_url, "/machines/enroll")?
            .into();
        Ok(grant)
    }

    pub async fn enrollment_approval(&self, id: Uuid) -> Result<EnrollmentApproval> {
        self.request::<_, ()>(
            Method::GET,
            &format!("/v1/machines/enrollments/{id}"),
            None,
            200,
        )
        .await
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub machine_id: Uuid,
    pub organization_id: Uuid,
    pub display_name: String,
    pub generation: u64,
    pub heartbeat_interval_seconds: u64,
    #[serde(default)]
    pub already_enrolled: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum LocalEnrollment {
    PendingEnrollment { enrollment_id: Option<Uuid> },
    Enrolled(Registration),
}

#[derive(Debug)]
pub enum ExchangeOutcome {
    Enrolled(Registration),
    Terminal {
        status: u16,
        code: ApiCode,
    },
    /// The durable candidate survives; call `reconcile` with the same ID/proof.
    Uncertain(Error),
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum HostRecord {
    PendingEnrollment {
        enrollment_nonce: String,
        enrollment_id: Option<Uuid>,
        candidate_credential: Secret,
    },
    Enrolled {
        registration: Registration,
        credential: Secret,
        pending: Option<PendingCredential>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingCredential {
    credential: Secret,
    generation: u64,
    confirm_within_seconds: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Exchange<'a> {
    host_id: &'a str,
    candidate_credential: &'a Secret,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HeartbeatRequest<'a> {
    host_id: &'a str,
    #[serde(flatten)]
    metadata: &'a HostMetadata,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Heartbeat {
    pub server_time: String,
    pub next_heartbeat_seconds: u64,
    pub rotate_credential: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactStatus {
    NeverContacted,
    Recent,
    Unresponsive,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Machine {
    pub machine_id: Uuid,
    pub organization_id: Uuid,
    pub host_id: String,
    pub display_name: String,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub host_version: Option<String>,
    pub created_at: String,
    pub last_seen_at: Option<String>,
    pub contact_status: ContactStatus,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    pub machine_id: Uuid,
    pub organization_id: Uuid,
    pub display_name: String,
    pub last_seen_at: Option<String>,
    pub contact_status: ContactStatus,
}

/// Binds API calls to the generation of the exact bearer used on the wire.
pub struct MeshCredential {
    host: Host,
    #[cfg(test)]
    generation: u64,
    credential: Secret,
}

impl MeshCredential {
    async fn send<B: Serialize + ?Sized>(&self, method: Method, path: &str, body: Option<&B>) -> Result<crate::client::Wire> {
        self.host.client.send(method, path, body, Some((&self.host.audience, &self.credential))).await
    }

    pub async fn publish_endpoint(&self, endpoint_id: &str, relay_url: &str) -> Result<crate::quic::PublishedEndpoint> {
        self.send(Method::POST, "/v1/host/endpoint", Some(&serde_json::json!({
            "endpointId": endpoint_id, "relayUrl": relay_url,
        }))).await?.json(200).await
    }

    pub async fn quic_lease(&self, grant_id: Uuid, operator_endpoint_id: &str, host_endpoint_id: &str) -> Result<crate::quic::Lease> {
        self.send_quic_lease("/v1/host/lease", grant_id, operator_endpoint_id, host_endpoint_id)
            .await?.json(200).await
    }

    pub async fn release_quic_lease(
        &self,
        grant_id: Uuid,
        operator_endpoint_id: &str,
        host_endpoint_id: &str,
    ) -> Result<()> {
        let reply: crate::quic::ReleasedLease = self
            .send_quic_lease("/v1/host/lease/release", grant_id, operator_endpoint_id, host_endpoint_id)
            .await?
            .json(200)
            .await?;
        if !reply.released {
            return Err(Error::Protocol);
        }
        Ok(())
    }

    async fn send_quic_lease(
        &self,
        path: &str,
        grant_id: Uuid,
        operator_endpoint_id: &str,
        host_endpoint_id: &str,
    ) -> Result<crate::client::Wire> {
        let body = crate::quic::LeaseBody { grant_id, operator_endpoint_id, host_endpoint_id };
        self.send(Method::POST, path, Some(&body)).await
    }

}

impl Host {
    pub fn new(client: Client, store: Store, host_id: &str) -> Result<Self> {
        let audience = Audience::host(client.origin().clone(), host_id)?;
        Ok(Self {
            client,
            store,
            audience,
            operation: None,
        })
    }

    pub fn controlled(mut self, operation: crate::control::Operation) -> Self {
        self.operation = Some(operation);
        self
    }

    async fn lock(&self) -> Result<crate::store::Locked> {
        let mut lock = self.network(self.store.lock(&self.audience)).await?;
        lock.control(self.operation.clone());
        Ok(lock)
    }

    async fn network<T>(&self, future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        match &self.operation {
            Some(op) => op.cancellable(future).await,
            None => future.await,
        }
    }

    fn host_id(&self) -> &str {
        self.audience.host_id().expect("host audience")
    }

    /// Only return the challenge after the candidate has been durably recorded.
    pub async fn prepare_enrollment(&self) -> Result<EnrollmentProof> {
        let lock = self.lock().await?;
        let (nonce, candidate) = match lock.read().await? {
            Some(HostRecord::PendingEnrollment {
                enrollment_nonce,
                enrollment_id: None,
                candidate_credential,
            }) => (enrollment_nonce, candidate_credential),
            Some(_) => return Err(Error::EnrollmentExists),
            None => {
                let nonce = Secret::random("")?.raw().to_owned();
                let candidate = Secret::random("ddg_hs_")?;
                lock.write(HostRecord::PendingEnrollment {
                    enrollment_nonce: nonce.clone(),
                    enrollment_id: None,
                    candidate_credential: candidate.clone(),
                })
                .await?;
                (nonce, candidate)
            }
        };
        Ok(EnrollmentProof {
            enrollment_nonce: nonce,
            host_id: self.host_id().into(),
            exchange_challenge: digest(candidate.raw()),
        })
    }

    pub async fn local_enrollment(&self) -> Result<Option<LocalEnrollment>> {
        Ok(self.lock().await?.read().await?.map(|r| match r {
            HostRecord::PendingEnrollment { enrollment_id, .. } => {
                LocalEnrollment::PendingEnrollment { enrollment_id }
            }
            HostRecord::Enrolled { registration, .. } => LocalEnrollment::Enrolled(registration),
        }))
    }

    pub async fn finish_enrollment(&self, id: Uuid, nonce: &str) -> Result<ExchangeOutcome> {
        self.exchange(Some((id, nonce))).await
    }

    /// Restart recovery. Only the serialized exchange can resolve an ambiguous
    /// commit; a status response or local timeout never authorizes deletion.
    pub async fn reconcile(&self) -> Result<ExchangeOutcome> {
        self.exchange(None).await
    }

    async fn exchange(&self, requested: Option<(Uuid, &str)>) -> Result<ExchangeOutcome> {
        let lock = self.lock().await?;
        let Some(HostRecord::PendingEnrollment {
            enrollment_nonce,
            enrollment_id,
            candidate_credential,
        }) = lock.read().await?
        else {
            return Err(Error::EnrollmentMismatch);
        };
        let id = match (requested, enrollment_id) {
            (Some((id, nonce)), existing)
                if nonce == enrollment_nonce && existing.is_none_or(|current| current == id) =>
            {
                id
            }
            (None, Some(id)) => id,
            _ => return Err(Error::EnrollmentMismatch),
        };
        if enrollment_id.is_none() {
            lock.write(HostRecord::PendingEnrollment {
                enrollment_nonce,
                enrollment_id: Some(id),
                candidate_credential: candidate_credential.clone(),
            })
            .await?;
        }
        candidate_credential.check("ddg_hs_")?;
        let wire = match self
            .network(self.client.send(
                Method::POST,
                &format!("/v1/host/enrollments/{id}/exchange"),
                Some(&Exchange {
                    host_id: self.host_id(),
                    candidate_credential: &candidate_credential,
                }),
                None,
            ))
            .await
        {
            Ok(wire) => wire,
            Err(error) => return Ok(ExchangeOutcome::Uncertain(error)),
        };
        match wire.status() {
            status @ (200 | 201) => {
                let registration: Registration = match self.network(wire.json(status)).await {
                    Ok(registration) => registration,
                    Err(error) => return Ok(ExchangeOutcome::Uncertain(error)),
                };
                if registration.already_enrolled != (status == 200) || registration.generation != 1
                {
                    return Ok(ExchangeOutcome::Uncertain(Error::Protocol));
                }
                lock.write(HostRecord::Enrolled {
                    registration: registration.clone(),
                    credential: candidate_credential,
                    pending: None,
                })
                .await?;
                Ok(ExchangeOutcome::Enrolled(registration))
            }
            _ => match self
                .network(async { Err::<(), _>(wire.error().await) })
                .await
                .unwrap_err()
            {
                Error::Api { status, code } if terminal(status, code) => {
                    lock.clear().await?;
                    Ok(ExchangeOutcome::Terminal { status, code })
                }
                error => Ok(ExchangeOutcome::Uncertain(error)),
            },
        }
    }

    /// Snapshot only the active bearer; mesh never promotes, retires, or clears it.
    pub async fn mesh_credential(&self, machine_id: Uuid) -> Result<MeshCredential> {
        let lock = self.lock().await?;
        match lock.read().await? {
            Some(HostRecord::Enrolled { registration, credential, .. })
                if registration.machine_id == machine_id => Ok(MeshCredential {
                    host: self.clone(),
                    #[cfg(test)]
                    generation: registration.generation,
                    credential,
                }),
            _ => Err(Error::EnrollmentMismatch),
        }
    }

    pub async fn status(&self) -> Result<HostStatus> {
        let lock = self.lock().await?;
        let credential = match lock.read().await? {
            Some(HostRecord::Enrolled { credential, .. }) => credential,
            Some(HostRecord::PendingEnrollment {
                candidate_credential,
                enrollment_id: Some(_),
                ..
            }) => candidate_credential,
            _ => return Err(Error::EnrollmentMismatch),
        };
        self.network(async {
            self.client
                .send::<()>(
                    Method::GET,
                    "/v1/host/status",
                    None,
                    Some((&self.audience, &credential)),
                )
                .await?
                .json(200)
                .await
        })
        .await
    }

    pub async fn heartbeat(&self, machine_id: Uuid, metadata: &HostMetadata) -> Result<Heartbeat> {
        let lock = self.lock().await?;
        let Some(HostRecord::Enrolled {
            mut registration,
            credential,
            pending,
        }) = lock.read().await?
        else {
            return Err(Error::EnrollmentMismatch);
        };
        if registration.machine_id != machine_id {
            return Err(Error::EnrollmentMismatch);
        }
        let body = HeartbeatRequest {
            host_id: self.host_id(),
            metadata,
        };
        if let Some(next) = pending {
            match self.send_heartbeat(&body, &next.credential).await {
                Ok(result) => {
                    registration.generation = next.generation;
                    lock.write(HostRecord::Enrolled {
                        registration,
                        credential: next.credential,
                        pending: None,
                    })
                    .await?;
                    return Ok(result);
                }
                Err(Error::Api {
                    status: 401,
                    code: ApiCode::CredentialPendingExpired,
                }) => {
                    lock.write(HostRecord::Enrolled {
                        registration,
                        credential: credential.clone(),
                        pending: None,
                    })
                    .await?;
                }
                Err(error) => return Err(error),
            }
        }
        self.send_heartbeat(&body, &credential).await
    }

    async fn send_heartbeat(
        &self,
        body: &HeartbeatRequest<'_>,
        credential: &Secret,
    ) -> Result<Heartbeat> {
        self.network(async {
            self.client
                .send(
                    Method::POST,
                    "/v1/host/heartbeat",
                    Some(body),
                    Some((&self.audience, credential)),
                )
                .await?
                .json(200)
                .await
        })
        .await
    }

    /// Persists the pending credential without replacing the active one. The
    /// next heartbeat confirms it; a lost response leaves the active usable.
    pub async fn request_rotation(&self, machine_id: Uuid) -> Result<u64> {
        let lock = self.lock().await?;
        let Some(HostRecord::Enrolled {
            registration,
            credential,
            pending,
        }) = lock.read().await?
        else {
            return Err(Error::EnrollmentMismatch);
        };
        if registration.machine_id != machine_id {
            return Err(Error::EnrollmentMismatch);
        }
        if let Some(pending) = pending {
            return Ok(pending.generation);
        }
        let next: PendingCredential = self
            .network(async {
                self.client
                    .send::<()>(
                        Method::POST,
                        "/v1/host/credential/rotate",
                        None,
                        Some((&self.audience, &credential)),
                    )
                    .await?
                    .json(200)
                    .await
            })
            .await?;
        next.credential.check("ddg_hs_")?;
        if next.generation <= registration.generation {
            return Err(Error::Protocol);
        }
        let generation = next.generation;
        lock.write(HostRecord::Enrolled {
            registration,
            credential,
            pending: Some(next),
        })
        .await?;
        Ok(generation)
    }

    /// Local-only removal; never emits a Cloud revoke. A pending enrollment is
    /// not a registration and cannot be removed through this path.
    pub async fn clear_registration(&self, machine_id: Uuid) -> Result<()> {
        let lock = self.lock().await?;
        if !matches!(lock.read().await?, Some(HostRecord::Enrolled { registration, .. }) if registration.machine_id == machine_id)
        {
            return Err(Error::EnrollmentMismatch);
        }
        // Erase first so a failed KEK deletion leaves a retryable registration.
        lock.clear().await
    }
}

fn terminal(status: u16, code: ApiCode) -> bool {
    matches!(
        (status, code),
        (400, ApiCode::EnrollmentDenied | ApiCode::EnrollmentExpired)
            | (401, ApiCode::MachineRevoked)
            | (409, ApiCode::HostAlreadyEnrolled)
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tests::{ID, ORG, Server, fixture_store, redacted};
    use serde_json::json;

    const HOST: &str = "host-one";

    #[test]
    fn machine_rows_omit_legacy_projection_and_ignore_server_extras() {
        let row = json!({
            "machineId": ID, "organizationId": ORG, "hostId": HOST,
            "displayName": "fixture", "createdAt": "2026-01-01T00:00:00Z",
            "os": null, "arch": null, "hostVersion": null, "lastSeenAt": null,
            "contactStatus": "never_contacted",
        });
        let mut old_server = row.clone();
        old_server["mesh"] = json!({"state": "active"});
        old_server["futureField"] = json!(true);
        for input in [row.clone(), old_server] {
            let machine: Machine = serde_json::from_value(input).unwrap();
            assert_eq!(serde_json::to_value(machine).unwrap(), row);
        }
    }

    fn registration(already: bool) -> serde_json::Value {
        let mut result = json!({"machineId":ID,"organizationId":ORG,"displayName":"fixture", "generation":1,"heartbeatIntervalSeconds":60});
        if already {
            result["alreadyEnrolled"] = true.into();
        }
        result
    }

    #[tokio::test]
    async fn enrollment_is_persisted_before_network_and_recovers_exact_proof_after_loss() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let host = Host::new(server.client(), store.clone(), HOST).unwrap();
        let proof = host.prepare_enrollment().await.unwrap();
        redacted(&format!("{proof:?}"));
        redacted(&serde_json::to_string(&proof).unwrap());
        assert!(matches!(
            host.local_enrollment().await.unwrap(),
            Some(LocalEnrollment::PendingEnrollment {
                enrollment_id: None
            })
        ));
        assert_eq!(
            host.finish_enrollment(ID, "wrong").await.unwrap_err(),
            Error::EnrollmentMismatch
        );
        server.assert_quiet();
        let (lost, candidate) =
            tokio::join!(host.finish_enrollment(ID, &proof.enrollment_nonce), async {
                let req = server.next().await;
                assert_eq!(req.path, format!("/v1/host/enrollments/{ID}/exchange"));
                assert!(req.auth.is_none() && req.body["hostId"] == HOST);
                let candidate = req.body["candidateCredential"].as_str().unwrap().to_owned();
                assert!(
                    candidate.starts_with("ddg_hs_")
                        && candidate.len() == 50
                        && digest(&candidate) == proof.exchange_challenge
                );
                candidate
            });
        assert!(matches!(
            lost.unwrap(),
            ExchangeOutcome::Uncertain(Error::Transport)
        ));
        let host = Host::new(server.client(), store.clone(), HOST).unwrap();
        let (status, ()) = tokio::join!(host.status(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/host/status");
            req.bearer(&candidate);
            req.reply(401, json!({"code":"credential_unknown"})).await;
        });
        assert_eq!(
            status.unwrap_err(),
            Error::Api {
                status: 401,
                code: ApiCode::CredentialUnknown
            }
        );
        assert!(matches!(
            host.local_enrollment().await.unwrap(),
            Some(LocalEnrollment::PendingEnrollment {
                enrollment_id: Some(ID)
            })
        ));
        let (recovered, ()) = tokio::join!(host.reconcile(), async {
            let req = server.next().await;
            assert_eq!(req.path, format!("/v1/host/enrollments/{ID}/exchange"));
            assert!(req.body["candidateCredential"] == candidate);
            req.reply(200, registration(true)).await;
        });
        assert!(
            matches!(recovered.unwrap(), ExchangeOutcome::Enrolled(r) if r.already_enrolled && r.machine_id == ID)
        );
        redacted(&serde_json::to_string(&host.local_enrollment().await.unwrap()).unwrap());
        assert_eq!(
            host.clear_registration(ORG).await.unwrap_err(),
            Error::EnrollmentMismatch
        );
        assert_eq!(
            host.prepare_enrollment().await.unwrap_err(),
            Error::EnrollmentExists
        );
        host.clear_registration(ID).await.unwrap();
        assert!(host.local_enrollment().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn host_scope_storage_failure_and_authoritative_terminal() {
        use std::os::unix::fs::PermissionsExt;
        let a = Server::new().await;
        let b = Server::new().await;
        let (dir, store) = fixture_store();
        let h1 = Host::new(a.client(), store.clone(), HOST).unwrap();
        let h2 = Host::new(a.client(), store.clone(), "host-two").unwrap();
        let other_origin = Host::new(b.client(), store, HOST).unwrap();
        let first = h1.prepare_enrollment().await.unwrap();
        assert!(h2.local_enrollment().await.unwrap().is_none());
        assert_eq!(h2.status().await.unwrap_err(), Error::EnrollmentMismatch);
        assert_eq!(
            other_origin.status().await.unwrap_err(),
            Error::EnrollmentMismatch
        );
        assert_eq!(
            other_origin.clear_registration(ID).await.unwrap_err(),
            Error::EnrollmentMismatch
        );
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            h2.prepare_enrollment().await,
            Err(Error::Store(_))
        ));
        a.assert_quiet();
        b.assert_quiet();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let second = h2.prepare_enrollment().await.unwrap();
        assert!(second.exchange_challenge != first.exchange_challenge);
        let (result, ()) = tokio::join!(h1.finish_enrollment(ID, &first.enrollment_nonce), async {
            a.next()
                .await
                .reply(503, json!({"code":"enrollment_expired"}))
                .await;
        });
        assert!(matches!(result.unwrap(), ExchangeOutcome::Uncertain(_)));
        let (result, ()) = tokio::join!(h1.reconcile(), async {
            a.next()
                .await
                .reply(409, json!({"code":"host_already_enrolled"}))
                .await;
        });
        assert!(matches!(
            result.unwrap(),
            ExchangeOutcome::Terminal {
                status: 409,
                code: ApiCode::HostAlreadyEnrolled
            }
        ));
        assert!(h1.local_enrollment().await.unwrap().is_none());
        assert!(
            h2.prepare_enrollment().await.unwrap().exchange_challenge == second.exchange_challenge
        );
    }

    #[tokio::test]
    async fn quic_lease_release_uses_host_bearer_and_lease_body() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let host = Host::new(server.client(), store, HOST).unwrap();
        let credential = Secret::random("ddg_hs_").unwrap();
        let bearer = MeshCredential { host, generation: 1, credential: credential.clone() };
        let body = json!({"grantId": ID, "operatorEndpointId": "operator", "hostEndpointId": "host"});
        let (lease, ()) = tokio::join!(bearer.quic_lease(ID, "operator", "host"), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/host/lease");
            req.bearer(credential.raw());
            assert_eq!(req.body, body);
            req.reply(200, json!({"operatorSessionId": ID, "organizationId": ORG, "machineId": ID})).await;
        });
        assert!(lease.is_ok());
        for released in [true, false] {
            let (result, ()) = tokio::join!(bearer.release_quic_lease(ID, "operator", "host"), async {
                let req = server.next().await;
                assert_eq!(req.path, "/v1/host/lease/release");
                req.bearer(credential.raw());
                assert_eq!(req.body, body);
                req.reply(200, json!({"released": released})).await;
            });
            assert_eq!(result, if released { Ok(()) } else { Err(Error::Protocol) });
        }
    }

    #[tokio::test]
    async fn host_rotation_is_confirmed_by_heartbeat_not_status() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let h = Host::new(server.client(), store, HOST).unwrap();
        let proof = h.prepare_enrollment().await.unwrap();
        let (result, initial) =
            tokio::join!(h.finish_enrollment(ID, &proof.enrollment_nonce), async {
                let req = server.next().await;
                let candidate = req.body["candidateCredential"].as_str().unwrap().to_owned();
                req.reply(201, registration(false)).await;
                candidate
            });
        assert!(matches!(result.unwrap(), ExchangeOutcome::Enrolled(_)));
        let next = "ddg_hs_fixture_next";
        let (result, ()) = tokio::join!(h.request_rotation(ID), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/host/credential/rotate");
            req.bearer(&initial);
            req.reply(
                200,
                json!({"credential":next,"generation":3,"confirmWithinSeconds":600}),
            )
            .await;
        });
        assert_eq!(result.unwrap(), 3);
        let prior = h.mesh_credential(ID).await.unwrap();
        assert_eq!(prior.generation, 1);
        let (lease, ()) = tokio::join!(prior.quic_lease(ID, "operator", "host"), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/host/lease");
            req.bearer(&initial);
            req.reply(200, json!({"machineId":ID,"organizationId":ORG,"operatorSessionId":ID})).await;
        });
        assert_eq!(lease.unwrap().machine_id, ID);
        let (result, ()) = tokio::join!(h.status(), async {
            let req = server.next().await;
            req.bearer(&initial);
            req.reply(200, json!({"machineId":ID,"organizationId":ORG,"displayName":"test","lastSeenAt":null,"contactStatus":"never_contacted"})).await;
        });
        result.unwrap();
        assert!(
            matches!(h.local_enrollment().await.unwrap(), Some(LocalEnrollment::Enrolled(r)) if r.generation == 1)
        );
        let metadata = HostMetadata::default();
        let (result, ()) = tokio::join!(h.heartbeat(ID, &metadata), async {
            let req = server.next().await;
            req.bearer(next);
            assert_eq!(req.path, "/v1/host/heartbeat");
            req.reply(200, json!({"serverTime":"2026-01-01T00:00:00Z","nextHeartbeatSeconds":60,"rotateCredential":false})).await;
        });
        result.unwrap();
        assert!(
            matches!(h.local_enrollment().await.unwrap(), Some(LocalEnrollment::Enrolled(r)) if r.generation == 3)
        );
        let current = h.mesh_credential(ID).await.unwrap();
        assert_eq!(current.generation, 3);
        let (late, ()) = tokio::join!(async { tokio::join!(prior.quic_lease(ID, "operator", "host"), current.quic_lease(ID, "operator", "host")) }, async {
            let a = server.next().await;
            let b = server.next().await;
            let (old, new) = if a.auth.as_deref() == Some(b"Bearer ddg_hs_fixture_next") { (b, a) } else { (a, b) };
            old.bearer(&initial);
            new.bearer(next);
            new.reply(401, json!({"code":"machine_revoked"})).await;
            old.reply(401, json!({"code":"credential_superseded"})).await;
        });
        assert!(matches!(late.0, Err(Error::Api {code: ApiCode::CredentialSuperseded,..})));
        assert!(matches!(late.1, Err(Error::Api {code: ApiCode::MachineRevoked,..})));
        assert_eq!(h.mesh_credential(ID).await.unwrap().generation, 3);
    }
}
