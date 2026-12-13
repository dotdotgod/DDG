use crate::{
    ApiCode, Error, Result, Secret,
    client::{Client, Wire},
    digest,
    origin::{Audience, OperatorKind},
    store::{Locked, Store},
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::{self, Instant},
};
use url::Url;
use uuid::Uuid;

#[derive(Clone)]
pub struct Operator {
    client: Client,
    store: Store,
    audience: Audience,
    kind: OperatorKind,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub user_id: Uuid,
    pub name: Option<String>,
    pub email: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub session_id: Uuid,
    pub generation: u64,
    pub client_type: OperatorKind,
    pub idle_expires_at: Option<String>,
    pub account: Account,
}

async fn decode_operator_response<T: serde::de::DeserializeOwned>(wire: Wire, expected: u16) -> Result<T> {
    if expected == 204 {
        wire.no_content().await?;
        serde_json::from_value(serde_json::Value::Null).map_err(|_| Error::Protocol)
    } else {
        wire.json(expected).await
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentUser {
    pub user_id: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub roles: Vec<String>,
    pub session_id: Option<Uuid>,
    pub authenticated_at: Option<String>,
    pub step_up_providers: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Organization {
    pub id: Uuid,
    pub kind: String,
    pub display_name: String,
    pub slug: String,
    pub role: String,
    pub created_at: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RotationState {
    Active,
    RotationInFlight,
    RotationUncertain,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    token: Secret,
    session: Session,
    state: RotationState,
}

#[derive(Deserialize)]
struct GrantToken {
    token: Secret,
    #[serde(flatten)]
    session: Session,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rotated {
    token: Secret,
    generation: u64,
    idle_expires_at: Option<String>,
}

impl Operator {
    pub fn new(client: Client, store: Store, kind: OperatorKind) -> Self {
        let audience = Audience::operator(client.origin().clone(), kind);
        Self {
            client,
            store,
            audience,
            kind,
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    async fn mesh_state_lock(&self) -> Result<Locked> {
        let audience = Audience::mesh_state_operator(self.client.origin().clone(), self.kind);
        self.store.lock(&audience).await
    }

    pub async fn mesh_state_key(
        &self,
        account_id: Uuid,
        organization_id: Uuid,
        operator_session_id: Uuid,
        mesh_node_id: Uuid,
    ) -> Result<crate::MeshStateKey> {
        let origin = self.client.origin().as_str();
        let info = format!("ddg-mesh-state-v1|op|{origin}|{account_id}|{organization_id}|{operator_session_id}|{mesh_node_id}");
        crate::mesh_key::derive(&self.mesh_state_lock().await?, &info).await
    }

    async fn clear_session(&self, lock: &Locked) -> Result<()> {
        // Erase first so a failed KEK deletion leaves a retryable credential.
        self.mesh_state_lock().await?.clear().await?;
        lock.clear().await
    }

    pub async fn session(&self) -> Result<Session> {
        Ok(self
            .active(&self.store.lock(&self.audience).await?)
            .await?
            .session)
    }

    async fn save_grant(&self, token: GrantToken) -> Result<Session> {
        token.token.check("ddg_op_")?;
        if token.session.client_type != self.kind || token.session.generation != 1 {
            return Err(Error::Protocol);
        }
        let summary = token.session.clone();
        self.store
            .lock(&self.audience)
            .await?
            .write(Record {
                token: token.token,
                session: token.session,
                state: RotationState::Active,
            })
            .await?;
        Ok(summary)
    }

    async fn active(&self, lock: &Locked) -> Result<Record> {
        let mut record: Record = lock.read().await?.ok_or(Error::SignedOut)?;
        if record.session.client_type != self.kind {
            return Err(Error::Audience);
        }
        match record.state {
            RotationState::Active => Ok(record),
            RotationState::RotationInFlight => {
                record.state = RotationState::RotationUncertain;
                lock.write(record).await?;
                Err(Error::ReauthRequired)
            }
            RotationState::RotationUncertain => Err(Error::ReauthRequired),
        }
    }

    async fn rotate_if_current(&self, snapshot: &Session) -> Result<Record> {
        let lock = self.store.lock(&self.audience).await?;
        let mut record = self.active(&lock).await?;
        if record.session.session_id != snapshot.session_id {
            return Err(Error::ReauthRequired);
        }
        if record.session.generation > snapshot.generation {
            return Ok(record);
        }
        record.state = RotationState::RotationInFlight;
        lock.write(record.clone()).await?;
        let response = self
            .client
            .send::<()>(
                Method::POST,
                "/v1/auth/operator/rotate",
                None,
                Some((&self.audience, &record.token)),
            )
            .await;
        let result = match response {
            Ok(wire) => wire.json::<Rotated>(200).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(next)
                if record.session.generation.checked_add(1) == Some(next.generation)
                    && next.token.check("ddg_op_").is_ok() =>
            {
                record = Record {
                    token: next.token,
                    session: Session {
                        generation: next.generation,
                        idle_expires_at: next.idle_expires_at,
                        ..record.session
                    },
                    state: RotationState::Active,
                };
                lock.write(record.clone()).await?;
                Ok(record)
            }
            Err(Error::Api {
                status: 401,
                code: ApiCode::SessionRevoked | ApiCode::TokenReuse | ApiCode::SessionExpired,
            }) => {
                self.clear_session(&lock).await?;
                Err(Error::ReauthRequired)
            }
            _ => {
                record.state = RotationState::RotationUncertain;
                lock.write(record).await?;
                Err(Error::ReauthRequired)
            }
        }
    }

    pub async fn rotate(&self) -> Result<Session> {
        let snapshot = self.session().await?;
        Ok(self.rotate_if_current(&snapshot).await?.session)
    }

    pub async fn logout(&self) -> Result<()> {
        let lock = self.store.lock(&self.audience).await?;
        let record = self.active(&lock).await?;
        match self
            .client
            .send::<()>(
                Method::POST,
                "/v1/auth/operator/logout",
                None,
                Some((&self.audience, &record.token)),
            )
            .await?
            .no_content()
            .await
        {
            Ok(())
            | Err(Error::Api {
                status: 401,
                code: ApiCode::SessionRevoked | ApiCode::TokenReuse | ApiCode::SessionExpired,
            }) => self.clear_session(&lock).await,
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn request<T: serde::de::DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        expected: u16,
    ) -> Result<T> {
        self.request_scoped(method, path, body, expected, None).await
    }

    async fn request_scoped<T: serde::de::DeserializeOwned, B: Serialize + ?Sized>(
        &self, method: Method, path: &str, body: Option<&B>, expected: u16, session: Option<Uuid>,
    ) -> Result<T> {
        let lock = self.store.lock(&self.audience).await?;
        let record = self.active(&lock).await?;
        drop(lock);
        if session.is_some_and(|id| id != record.session.session_id) {
            return Err(Error::ReauthRequired);
        }
        let wire = self.ordinary(&record, method.clone(), path, body).await?;
        let next = if wire.status() == 409 {
            match wire.error().await {
                Error::Api {
                    code: ApiCode::SessionRotationRequired,
                    ..
                } => self.rotate_if_current(&record.session).await?,
                Error::Api {
                    code: ApiCode::SessionRotatedRetry,
                    ..
                } => {
                    let lock = self.store.lock(&self.audience).await?;
                    let next = self.active(&lock).await?;
                    if next.session.session_id != record.session.session_id
                        || next.session.generation <= record.session.generation
                    {
                        return Err(Error::ReauthRequired);
                    }
                    next
                }
                error => return Err(error),
            }
        } else {
            let rotate = wire.status() == expected && wire.rotation_required();
            let value = decode_operator_response(wire, expected).await?;
            if rotate {
                // An ordinary write may already have committed. Do not make it
                // look failed or repeat it because maintenance rotation failed.
                let _ = self.rotate_if_current(&record.session).await;
            }
            return Ok(value);
        };
        if session.is_some_and(|id| id != next.session.session_id) {
            return Err(Error::ReauthRequired);
        }
        decode_operator_response(self.ordinary(&next, method, path, body).await?, expected).await
    }

    async fn ordinary<B: Serialize + ?Sized>(
        &self,
        record: &Record,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<Wire> {
        self.client
            .send(method, path, body, Some((&self.audience, &record.token)))
            .await
    }

    pub async fn me(&self) -> Result<CurrentUser> {
        self.request::<_, ()>(Method::GET, "/v1/auth/me", None, 200)
            .await
    }

    pub async fn organizations(&self) -> Result<Vec<Organization>> {
        self.request::<_, ()>(Method::GET, "/v1/organizations", None, 200)
            .await
    }

    pub async fn organization(&self, id: Uuid) -> Result<Organization> {
        self.request::<_, ()>(Method::GET, &format!("/v1/organizations/{id}"), None, 200)
            .await
    }

    pub async fn machines(&self, organization_id: Uuid) -> Result<Vec<crate::enrollment::Machine>> {
        self.request::<_, ()>(
            Method::GET,
            &format!("/v1/organizations/{organization_id}/machines"),
            None,
            200,
        )
        .await
    }

    pub async fn mesh_join(&self, org: Uuid, session: Uuid, label: &str) -> Result<crate::mesh::Join> {
        self.mesh_request(org, session, "operator-join", &serde_json::json!({"clientKind": self.kind, "clientLabel": label}), 200).await
    }

    pub async fn mesh_confirm(&self, org: Uuid, session: Uuid, mesh_node_id: Uuid, node_public_key: &str) -> Result<crate::mesh::ConfirmedNode> {
        self.mesh_request(org, session, "operator-confirm", &crate::mesh::Confirm { mesh_node_id, node_public_key }, 200).await
    }

    pub async fn mesh_leave(&self, org: Uuid, session: Uuid, mesh_node_id: Uuid) -> Result<()> {
        self.mesh_request(org, session, "operator-leave", &crate::mesh::Leave { mesh_node_id }, 204).await
    }

    pub async fn mesh_observe(&self, org: Uuid, session: Uuid, observation: &crate::mesh::Observation) -> Result<crate::mesh::ObservationReceipt> {
        self.mesh_request(org, session, "observations", observation, 200).await
    }

    async fn mesh_request<T: serde::de::DeserializeOwned, B: Serialize + ?Sized>(&self, org: Uuid, session: Uuid, operation: &str, body: &B, status: u16) -> Result<T> {
        self.request_scoped(Method::POST, &format!("/v1/organizations/{org}/mesh/{operation}"), Some(body), status, Some(session)).await
    }

    pub async fn start_device(&self, label: &str) -> Result<DeviceLogin> {
        let client = LoginRequest::new(self.kind, label)?;
        let start = Instant::now();
        let res: DeviceStart = self
            .client
            .send(Method::POST, "/v1/auth/device/start", Some(&client), None)
            .await?
            .json(201)
            .await?;
        let instructions = DeviceInstructions {
            user_code: res.user_code,
            verification_uri: self
                .client
                .browser_url(&res.verification_uri, "/auth/device")?
                .into(),
            verification_uri_complete: self
                .client
                .browser_url(&res.verification_uri_complete, "/auth/device")?
                .into(),
            expires_in: res.expires_in,
        };
        Ok(DeviceLogin {
            operator: self.clone(),
            secret: res.device_code,
            instructions,
            deadline: deadline(start, res.expires_in)?,
            interval: seconds(res.interval)?,
        })
    }

    pub async fn start_pkce(&self, label: &str) -> Result<PkceLogin> {
        let client = LoginRequest::new(self.kind, label)?;
        let callback = Callback::bind().await?;
        let start = Instant::now();
        let res: PkceStart = self
            .client
            .send(
                Method::POST,
                "/v1/auth/pkce/start",
                Some(&PkceRequest {
                    client,
                    redirect_uri: &callback.redirect_uri,
                    code_challenge: digest(callback.verifier.raw()),
                    code_challenge_method: "S256",
                    state: &callback.state,
                }),
                None,
            )
            .await?
            .json(201)
            .await?;
        Ok(PkceLogin {
            operator: self.clone(),
            callback,
            request_id: res.request_id,
            authorize_url: self
                .client
                .browser_url(&res.authorize_url, "/auth/authorize")?,
            deadline: deadline(start, res.expires_in)?,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoginRequest<'a> {
    client_type: OperatorKind,
    client_label: &'a str,
}
impl<'a> LoginRequest<'a> {
    fn new(client_type: OperatorKind, label: &'a str) -> Result<Self> {
        let client_label = label.trim();
        if !(1..=64).contains(&client_label.encode_utf16().count())
            || client_label.chars().any(char::is_control)
        {
            return Err(Error::Input);
        }
        Ok(Self {
            client_type,
            client_label,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceStart {
    device_code: Secret,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInstructions {
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
}

pub struct DeviceLogin {
    operator: Operator,
    secret: Secret,
    instructions: DeviceInstructions,
    deadline: Instant,
    interval: Duration,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DevicePoll<'a> {
    device_code: &'a Secret,
}

fn seconds(secs: u64) -> Result<Duration> {
    if secs == 0 {
        return Err(Error::Protocol);
    }
    Ok(Duration::from_secs(secs))
}
fn deadline(now: Instant, secs: u64) -> Result<Instant> {
    now.checked_add(seconds(secs)?).ok_or(Error::Protocol)
}

impl DeviceLogin {
    pub fn instructions(&self) -> &DeviceInstructions {
        &self.instructions
    }

    /// Drop the future to cancel polling. Once a durable store write starts,
    /// it holds the account lock until complete even if the future is dropped.
    pub async fn finish(self) -> Result<Session> {
        let mut interval = self.interval;
        let body = DevicePoll {
            device_code: &self.secret,
        };
        let token = time::timeout_at(self.deadline, async {
            loop {
                let now = Instant::now();
                time::sleep_until(now.checked_add(interval).ok_or(Error::Protocol)?).await;
                if Instant::now() >= self.deadline {
                    return Err(Error::Expired);
                }
                let wire = self
                    .operator
                    .client
                    .send(Method::POST, "/v1/auth/device/token", Some(&body), None)
                    .await?;
                if wire.status() == 200 {
                    return wire.json(200).await;
                }
                let (status, problem) = wire.problem().await;
                match (status, problem.code) {
                    (400, ApiCode::AuthorizationPending) => (),
                    (429, ApiCode::SlowDown) => {
                        let next = problem
                            .interval
                            .map(seconds)
                            .transpose()?
                            .unwrap_or_else(|| interval.saturating_add(Duration::from_secs(5)));
                        interval = interval.max(next);
                    }
                    (400, ApiCode::AccessDenied) => return Err(Error::Denied),
                    (400, ApiCode::ExpiredToken) => return Err(Error::Expired),
                    (400, ApiCode::AlreadyConsumed) => return Err(Error::Consumed),
                    (status, code) => return Err(Error::Api { status, code }),
                }
            }
        })
        .await
        .map_err(|_| Error::Expired)??;
        self.operator.save_grant(token).await
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PkceRequest<'a> {
    #[serde(flatten)]
    client: LoginRequest<'a>,
    redirect_uri: &'a str,
    code_challenge: String,
    code_challenge_method: &'static str,
    state: &'a Secret,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PkceStart {
    request_id: Uuid,
    authorize_url: String,
    expires_in: u64,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PkceToken<'a> {
    code: Secret,
    code_verifier: &'a Secret,
    redirect_uri: &'a str,
}

pub struct PkceLogin {
    operator: Operator,
    callback: Callback,
    request_id: Uuid,
    authorize_url: Url,
    deadline: Instant,
}

impl PkceLogin {
    pub fn request_id(&self) -> Uuid {
        self.request_id
    }
    pub fn authorize_url(&self) -> &Url {
        &self.authorize_url
    }

    /// Drop the pending login or its future to close the listener.
    pub async fn finish(self) -> Result<Session> {
        let callback = self.callback;
        let code = time::timeout_at(
            self.deadline,
            Callback::receive(callback.listener, &callback.state, callback.addr),
        )
        .await
        .map_err(|_| Error::Expired)??;
        let token = self
            .operator
            .client
            .send(
                Method::POST,
                "/v1/auth/pkce/token",
                Some(&PkceToken {
                    code,
                    code_verifier: &callback.verifier,
                    redirect_uri: &callback.redirect_uri,
                }),
                None,
            )
            .await?
            .json(200)
            .await?;
        self.operator.save_grant(token).await
    }
}

struct Callback {
    listener: TcpListener,
    addr: SocketAddr,
    redirect_uri: String,
    verifier: Secret,
    state: Secret,
}

impl Callback {
    async fn bind() -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| Error::Listener)?;
        let addr = listener.local_addr().map_err(|_| Error::Listener)?;
        Ok(Self {
            listener,
            addr,
            redirect_uri: format!("http://{addr}/callback"),
            verifier: Secret::random("")?,
            state: Secret::random("")?,
        })
    }

    async fn receive(listener: TcpListener, state: &Secret, addr: SocketAddr) -> Result<Secret> {
        loop {
            let (mut stream, _) = listener.accept().await.map_err(|_| Error::Listener)?;
            let request = time::timeout(Duration::from_secs(2), async {
                let mut bytes = Zeroizing::new([0; 8192]);
                let mut used = 0;
                loop {
                    let n = stream
                        .read(&mut bytes[used..])
                        .await
                        .map_err(|_| Error::Callback)?;
                    if n == 0 {
                        return Err(Error::Callback);
                    }
                    used += n;
                    let mut headers = [httparse::EMPTY_HEADER; 32];
                    let mut request = httparse::Request::new(&mut headers);
                    if request
                        .parse(&bytes[..used])
                        .map_err(|_| Error::Callback)?
                        .is_complete()
                    {
                        let host = addr.to_string();
                        let mut hosts = request
                            .headers
                            .iter()
                            .filter(|h| h.name.eq_ignore_ascii_case("host"));
                        if request.method != Some("GET")
                            || hosts.next().map(|h| h.value) != Some(host.as_bytes())
                            || hosts.next().is_some()
                        {
                            return Err(Error::Callback);
                        }
                        return Self::parse_target(request.path.ok_or(Error::Callback)?, state);
                    }
                }
            })
            .await
            .unwrap_or(Err(Error::Callback));
            let (status, message) = match &request {
                Ok(_) => (
                    "200 OK",
                    "Callback received. You can close this browser tab.",
                ),
                Err(Error::Denied) => ("200 OK", "Sign-in denied. You can close this browser tab."),
                _ => ("400 Bad Request", "Invalid sign-in callback."),
            };
            let valid = !matches!(request, Err(Error::Callback));
            let response = format!(
                "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
                message.len()
            );
            // Close the listening socket before exchanging the code.
            if valid {
                drop(listener);
                let _ = time::timeout(
                    Duration::from_secs(2),
                    stream.write_all(response.as_bytes()),
                )
                .await;
                return request;
            }
            let _ = time::timeout(
                Duration::from_secs(2),
                stream.write_all(response.as_bytes()),
            )
            .await;
        }
    }

    fn parse_target(target: &str, expected: &Secret) -> Result<Secret> {
        let (path, query) = target.split_once('?').ok_or(Error::Callback)?;
        if path != "/callback" || query.contains('#') {
            return Err(Error::Callback);
        }
        let mut state = None;
        let mut code = None;
        let mut denied = false;
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "state" if state.is_none() => state = Some(value),
                "code" if code.is_none() && !value.is_empty() => {
                    code = Some(Secret(Zeroizing::new(value.into_owned())))
                }
                "error" if !denied && value == "access_denied" => denied = true,
                _ => return Err(Error::Callback),
            }
        }
        let state = state.ok_or(Error::Callback)?;
        if !bool::from(state.as_bytes().ct_eq(expected.raw().as_bytes())) {
            return Err(Error::Callback);
        }
        match (code, denied) {
            (Some(code), false) => Ok(code),
            (None, true) => Err(Error::Denied),
            _ => Err(Error::Callback),
        }
    }
}

use zeroize::Zeroizing;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tests::{ID, ORG, Server, callback_request, fixture_store, grant, redacted, token};
    use serde_json::json;

    fn operator(server: &Server, store: &Store) -> Operator {
        Operator::new(server.client(), store.clone(), OperatorKind::Cli)
    }

    async fn seed(op: &Operator) {
        op.save_grant(serde_json::from_value(grant()).unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn mesh_wire_is_session_scoped_and_redacts_pre_auth_key() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let org = crate::tests::ORG;
        assert_eq!(op.mesh_join(org, org, "CLI").await.unwrap_err(), Error::ReauthRequired);
        server.assert_quiet();
        let (joined, ()) = tokio::join!(op.mesh_join(org, ID, "CLI"), async {
            let call = server.next().await;
            assert_eq!(call.path, format!("/v1/organizations/{org}/mesh/operator-join"));
            call.bearer(&token(1));
            assert_eq!(call.body, json!({"clientKind":"cli","clientLabel":"CLI"}));
            call.reply(200, json!({"meshNodeId":ID,"controlUrl":"https://fixture.invalid","meshGeneration":1,"preAuthKey":"opaque-fixture","expiresAt":"2026-01-01T00:00:00Z"})).await;
        });
        redacted(&format!("{:?}", joined.unwrap()));
        let (left, ()) = tokio::join!(op.mesh_leave(org, ID, ID), async {
            let call = server.next().await;
            assert_eq!(call.path, format!("/v1/organizations/{org}/mesh/operator-leave"));
            assert_eq!(call.body, json!({"meshNodeId": ID}));
            call.reply(204, serde_json::Value::Null).await;
        });
        left.unwrap();
    }

    #[tokio::test]
    async fn pkce_s256_state_and_one_shot_callback() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        let label = "a".repeat(64);
        let (login, (addr, redirect, state, challenge)) = tokio::join!(
            op.start_pkce(&label),
            async {
                let req = server.next().await;
                assert_eq!(req.path, "/v1/auth/pkce/start");
                assert!(req.auth.is_none());
                assert_eq!(req.body["codeChallengeMethod"], "S256");
                let state = req.body["state"].as_str().unwrap().to_owned();
                let challenge = req.body["codeChallenge"].as_str().unwrap().to_owned();
                assert_eq!(state.len(), 43);
                assert_eq!(challenge.len(), 43);
                assert!(req.body.get("codeVerifier").is_none());
                let redirect = req.body["redirectUri"].as_str().unwrap().to_owned();
                let addr: SocketAddr = redirect
                    .strip_prefix("http://")
                    .unwrap()
                    .strip_suffix("/callback")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(addr.ip() == Ipv4Addr::LOCALHOST && addr.port() >= 1024);
                req.reply(201, json!({"requestId":ID,"authorizeUrl":format!("/auth/authorize?request={ID}"),"expiresIn":300})).await;
                (addr, redirect, state, challenge)
            }
        );
        let (result, ()) = tokio::join!(login.unwrap().finish(), async {
            let rejected =
                callback_request(addr, "/callback?state=wrong&code=opaque-fixture").await;
            assert!(rejected.starts_with("HTTP/1.1 400"));
            server.assert_quiet();
            let response = callback_request(
                addr,
                &format!("/callback?state={state}&code=opaque-fixture"),
            )
            .await;
            assert!(response.starts_with("HTTP/1.1 200"));
            assert!(
                response.contains("Cache-Control: no-store")
                    && response.contains("Referrer-Policy: no-referrer")
            );
            redacted(&response);
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/pkce/token");
            assert!(req.auth.is_none());
            assert!(req.body["code"] == "opaque-fixture");
            assert!(req.body["redirectUri"] == redirect);
            let verifier = req.body["codeVerifier"].as_str().unwrap();
            assert!(verifier.len() == 43 && state != verifier && digest(verifier) == challenge);
            assert!(tokio::net::TcpStream::connect(addr).await.is_err());
            req.reply(200, grant()).await;
        });
        let summary = result.unwrap();
        assert!(summary.idle_expires_at.is_none());
        redacted(&serde_json::to_string(&summary).unwrap());
        redacted(&format!("{summary:?}"));
        assert_eq!(op.session().await.unwrap().generation, 1);
        assert_eq!(
            op.start_pkce(&"a".repeat(65)).await.err(),
            Some(Error::Input)
        );
        server.assert_quiet();
    }

    async fn device_start(op: &Operator, server: &Server, expires: u64) -> DeviceLogin {
        let (login, ()) = tokio::join!(op.start_device("test"), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/device/start");
            assert!(req.auth.is_none());
            req.reply(201, json!({"deviceCode":"opaque-fixture","userCode":"ABCD-EFGH","expiresIn":expires,"interval":5,
                "verificationUri":"/auth/device", "verificationUriComplete":"/auth/device?code=ABCD-EFGH"})).await;
        });
        login.unwrap()
    }

    #[tokio::test]
    async fn device_pending_slowdown_and_nullable_session() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        let login = device_start(&op, &server, 600).await;
        redacted(&format!("{:?}", login.instructions()));
        redacted(&serde_json::to_string(login.instructions()).unwrap());
        let started = Instant::now();
        let (result, ()) = tokio::join!(login.finish(), async {
            // Polling and server accepts overlap; do not let the fixture's
            // normal two-second timeout advance ahead of the poll timer.
            for (wait, status, body) in [
                (5, 400, json!({"code":"authorization_pending"})),
                (5, 429, json!({"code":"slow_down","interval":10})),
                (10, 200, grant()),
            ] {
                let before = Instant::now();
                time::sleep(Duration::from_secs(wait - 1)).await;
                server.assert_quiet();
                time::sleep(Duration::from_secs(1)).await;
                let req = server.next().await;
                assert!(Instant::now() - before >= Duration::from_secs(wait));
                assert_eq!(req.path, "/v1/auth/device/token");
                assert!(req.auth.is_none() && req.body["deviceCode"] == "opaque-fixture");
                req.reply(status, body).await;
            }
        });
        assert!(Instant::now() - started >= Duration::from_secs(20));
        assert!(result.unwrap().idle_expires_at.is_none());
    }

    #[tokio::test]
    async fn device_terminal_codes_and_local_deadline() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        for (code, expected) in [
            ("access_denied", Error::Denied),
            ("expired_token", Error::Expired),
            ("already_consumed", Error::Consumed),
        ] {
            let login = device_start(&op, &server, 600).await;
            let (result, ()) = tokio::join!(login.finish(), async {
                time::sleep(Duration::from_secs(5)).await;
                server.next().await.reply(400, json!({"code":code})).await;
            });
            assert_eq!(result.unwrap_err(), expected);
        }
        assert_eq!(
            device_start(&op, &server, 2)
                .await
                .finish()
                .await
                .unwrap_err(),
            Error::Expired
        );
        server.assert_quiet();
        assert_eq!(op.session().await.unwrap_err(), Error::SignedOut);
    }

    #[tokio::test]
    async fn first_request_at_other_origin_or_purpose_cannot_use_a_token() {
        let a = Server::new().await;
        let b = Server::new().await;
        let (_directory, store) = fixture_store();
        let op_a = operator(&a, &store);
        seed(&op_a).await;
        let op_b = operator(&b, &store);
        assert_eq!(op_b.me().await.unwrap_err(), Error::SignedOut);
        assert_eq!(op_b.logout().await.unwrap_err(), Error::SignedOut);
        let native = Operator::new(a.client(), store.clone(), OperatorKind::Native);
        assert_eq!(native.me().await.unwrap_err(), Error::SignedOut);
        let record = op_a
            .active(&store.lock(&op_a.audience).await.unwrap())
            .await
            .unwrap();
        let rejected = b
            .client()
            .send::<()>(
                Method::GET,
                "/v1/auth/me",
                None,
                Some((&op_a.audience, &record.token)),
            )
            .await;
        assert_eq!(rejected.err(), Some(Error::Audience));
        a.assert_quiet();
        b.assert_quiet();
        assert_eq!(op_a.session().await.unwrap().session_id, ID);
    }

    #[tokio::test]
    async fn no_redirect_and_unknown_errors_are_redacted() {
        let a = Server::new().await;
        let b = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&a, &store);
        seed(&op).await;
        let (result, ()) = tokio::join!(op.me(), async {
            let req = a.next().await;
            req.bearer(&token(1));
            req.reply_with(307, json!({"code":token(1),"detail":"deviceCode candidateCredential codeVerifier ddg_hs_fixture"}),
                &format!("Location: {}/v1/auth/me\r\n", b.client().origin())).await;
        });
        let error = result.unwrap_err();
        assert_eq!(
            error,
            Error::Api {
                status: 307,
                code: ApiCode::Unknown
            }
        );
        redacted(&format!("{error:?} {error}"));
        b.assert_quiet();
    }

    #[tokio::test]
    async fn dropped_rotate_response_and_crash_never_replay_old_generation() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let (result, ()) = tokio::join!(op.rotate(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/operator/rotate");
            req.bearer(&token(1));
            drop(req);
        });
        assert_eq!(result.unwrap_err(), Error::ReauthRequired);
        let lock = store.lock(&op.audience).await.unwrap();
        let mut record: Record = lock.read().await.unwrap().unwrap();
        assert!(record.state == RotationState::RotationUncertain);
        record.state = RotationState::RotationInFlight;
        lock.write(record).await.unwrap();
        drop(lock);
        let restarted = operator(&server, &store);
        assert_eq!(restarted.me().await.unwrap_err(), Error::ReauthRequired);
        let record: Record = store
            .lock(&op.audience)
            .await
            .unwrap()
            .read()
            .await
            .unwrap()
            .unwrap();
        assert!(record.state == RotationState::RotationUncertain);
        server.assert_quiet();
    }

    #[tokio::test]
    async fn logout_erases_only_the_matching_mesh_kek() {
        let server = Server::new().await;
        let other_origin = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        let sibling = operator(&server, &store);
        let other = operator(&other_origin, &store);
        let native = Operator::new(server.client(), store, OperatorKind::Native);
        seed(&op).await;
        let (a, b) = tokio::join!(op.mesh_state_key(ID, ORG, ID, ID), sibling.mesh_state_key(ID, ORG, ID, ID));
        let old = a.unwrap().to_hex();
        assert!(*old == *b.unwrap().to_hex());
        for (account, org, session, node) in [(ORG, ORG, ID, ID), (ID, ID, ID, ID), (ID, ORG, ORG, ID), (ID, ORG, ID, ORG)] {
            assert!(*old != *op.mesh_state_key(account, org, session, node).await.unwrap().to_hex());
        }
        let native_key = native.mesh_state_key(ID, ORG, ID, ID).await.unwrap().to_hex();
        assert!(*old != *native_key);
        assert!(*old != *other.mesh_state_key(ID, ORG, ID, ID).await.unwrap().to_hex());
        let (result, ()) = tokio::join!(op.logout(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/operator/logout");
            req.bearer(&token(1));
            req.reply(204, json!(null)).await;
        });
        result.unwrap();
        assert_eq!(op.session().await.unwrap_err(), Error::SignedOut);
        assert!(op.mesh_state_lock().await.unwrap().read::<serde_json::Value>().await.unwrap().is_none());
        assert!(*old != *op.mesh_state_key(ID, ORG, ID, ID).await.unwrap().to_hex());
        assert!(*native_key == *native.mesh_state_key(ID, ORG, ID, ID).await.unwrap().to_hex());
    }

    #[tokio::test]
    async fn rotate_header_keeps_success_and_revocation_clears_matching_session() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let (result, ()) = tokio::join!(op.me(), async {
            let req = server.next().await;
            req.bearer(&token(1));
            req.reply_with(
                200,
                json!({"userId":ID,"sessionId":ID,"roles":[],"stepUpProviders":[]}),
                "X-DDG-Session-Rotate: required\r\n",
            )
            .await;
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/operator/rotate");
            req.bearer(&token(1));
            req.reply(401, json!({"code":"session_revoked"})).await;
        });
        assert_eq!(result.unwrap().session_id, Some(ID));
        assert_eq!(op.session().await.unwrap_err(), Error::SignedOut);
        server.assert_quiet();
    }

    #[tokio::test]
    async fn rotation_gate_and_concurrent_sibling_retry_once_with_new_generation() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        let sibling = operator(&server, &store);
        seed(&op).await;
        let (a, b, ()) = tokio::join!(op.me(), sibling.me(), async {
            let first = server.next().await;
            let second = server.next().await;
            first.bearer(&token(1));
            second.bearer(&token(1));
            first
                .reply_with(
                    409,
                    json!({"code":"session_rotation_required"}),
                    "X-DDG-Session-Rotate: required\r\n",
                )
                .await;
            let rotate = server.next().await;
            assert_eq!(rotate.path, "/v1/auth/operator/rotate");
            rotate.bearer(&token(1));
            second
                .reply(409, json!({"code":"session_rotated_retry"}))
                .await;
            rotate
                .reply(
                    200,
                    json!({"token":token(2),"generation":2,"idleExpiresAt":null}),
                )
                .await;
            for _ in 0..2 {
                let retry = server.next().await;
                assert_eq!(retry.path, "/v1/auth/me");
                retry.bearer(&token(2));
                retry
                    .reply(
                        200,
                        json!({"userId":ID,"sessionId":ID,"roles":[],"stepUpProviders":[]}),
                    )
                    .await;
            }
        });
        a.unwrap();
        b.unwrap();
        assert_eq!(op.session().await.unwrap().generation, 2);
        server.assert_quiet();
    }
}
