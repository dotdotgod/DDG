use crate::{
    ApiCode, Error, Result, Secret,
    client::{Client, Wire},
    digest,
    enrollment::Machine,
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

mod events;

#[derive(Clone)]
pub struct Operator {
    client: Client,
    store: Store,
    audience: Audience,
    kind: OperatorKind,
}

/// Credential identity from a failed remote logout. Contains no bearer token.
pub struct LocalLogout {
    audience: Audience,
    session_id: Uuid,
    generation: u64,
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

impl Session {
    fn identity(&self) -> (Uuid, Uuid) {
        (self.session_id, self.account.user_id)
    }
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

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    token: Secret,
    session: Session,
    #[serde(default, rename = "state", serialize_with = "serialize_active")]
    legacy_state: Option<String>,
}

// Older readers require this field; it never represents an in-progress rotation.
fn serialize_active<S: serde::Serializer>(
    _: &Option<String>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str("active")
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

    pub async fn session(&self) -> Result<Session> {
        Ok(self
            .load_record(&self.store.lock(&self.audience).await?, None)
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
                legacy_state: None,
            })
            .await?;
        Ok(summary)
    }

    async fn read_record(&self, lock: &Locked, session: Option<Uuid>) -> Result<Record> {
        let record: Record = lock.read().await?.ok_or(Error::SignedOut)?;
        if record.session.client_type != self.kind {
            return Err(Error::Audience);
        }
        if session.is_some_and(|id| id != record.session.session_id) {
            return Err(Error::ReauthRequired);
        }
        Ok(record)
    }

    async fn load_record(&self, lock: &Locked, session: Option<Uuid>) -> Result<Record> {
        let record = self.read_record(lock, session).await?;
        if record.legacy_state.as_deref() != Some("active") {
            lock.write(record.clone()).await?;
        }
        Ok(record)
    }

    async fn rotate_if_current(&self, snapshot: &Session) -> Result<Record> {
        let lock = self.store.lock(&self.audience).await?;
        let record = self.load_record(&lock, Some(snapshot.session_id)).await?;
        if record.session.identity() != snapshot.identity() {
            return Err(Error::ReauthRequired);
        }
        if record.session.generation > snapshot.generation {
            return Ok(record);
        }
        // Finish the credential update even if background relay work is canceled.
        tokio::spawn(Self::finish_rotation(self.clone(), lock, record))
            .await
            .map_err(|_| Error::RetryLater)?
    }

    async fn finish_rotation(self, lock: Locked, record: Record) -> Result<Record> {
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
                let record = Record {
                    token: next.token,
                    session: Session {
                        generation: next.generation,
                        idle_expires_at: next.idle_expires_at,
                        ..record.session
                    },
                    legacy_state: None,
                };
                lock.write(record.clone()).await?;
                Ok(record)
            }
            Err(error) if error.invalidates_operator_session() => {
                lock.clear().await?;
                Err(Error::SignedOut)
            }
            _ => Err(Error::RetryLater),
        }
    }

    pub async fn rotate(&self) -> Result<Session> {
        let snapshot = self.session().await?;
        Ok(self.rotate_if_current(&snapshot).await?.session)
    }

    pub async fn logout(&self) -> Result<()> {
        match self.try_logout(None).await? {
            None => Ok(()),
            Some((error, _)) => Err(error),
        }
    }

    /// On remote failure, return the error and the exact credential that can
    /// be removed separately if the user explicitly chooses local sign-out.
    /// `wait` bounds only credential lookup, not revocation or removal.
    pub async fn logout_with_recovery(&self, wait: Duration) -> Result<Option<(Error, LocalLogout)>> {
        self.try_logout(Some(wait)).await
    }

    async fn logout_record(&self, session: Option<Uuid>) -> Result<(Locked, Record)> {
        let lock = self.store.lock(&self.audience).await?;
        let record = self.read_record(&lock, session).await?;
        Ok((lock, record))
    }

    async fn try_logout(&self, wait: Option<Duration>) -> Result<Option<(Error, LocalLogout)>> {
        let lookup = self.logout_record(None);
        let (lock, record) = match wait {
            Some(wait) => time::timeout(wait, lookup)
                .await
                .map_err(|_| Error::RetryLater)?,
            None => lookup.await,
        }?;
        let result = match self
            .client
            .send::<()>(
                Method::POST,
                "/v1/auth/operator/logout",
                None,
                Some((&self.audience, &record.token)),
            )
            .await
        {
            Ok(wire) => wire.no_content().await,
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => lock.clear().await?,
            Err(error) if error.invalidates_operator_session() => lock.clear().await?,
            Err(error) => {
                return Ok(Some((
                    error,
                    LocalLogout {
                        audience: self.audience.clone(),
                        session_id: record.session.session_id,
                        generation: record.session.generation,
                    },
                )));
            }
        }
        Ok(None)
    }

    /// Local-only sign-out never contacts Cloud or clears a changed credential.
    /// `wait` bounds only lookup; a clear that starts must finish.
    pub async fn logout_local(&self, target: LocalLogout, wait: Duration) -> Result<()> {
        if self.audience != target.audience {
            return Err(Error::Audience);
        }
        let (lock, record) = match time::timeout(wait, self.logout_record(Some(target.session_id)))
            .await
            .map_err(|_| Error::RetryLater)?
        {
            Ok(found) => found,
            Err(Error::SignedOut) => return Ok(()),
            Err(error) => return Err(error),
        };
        if record.session.generation != target.generation {
            return Err(Error::ReauthRequired);
        }
        lock.clear().await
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
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        expected: u16,
        session: Option<Uuid>,
    ) -> Result<T> {
        let record = self
            .load_record(&self.store.lock(&self.audience).await?, session)
            .await?;
        self.request_with_record(method, path, body, expected, session.is_some(), record)
            .await
    }

    async fn request_with_record<T: serde::de::DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        expected: u16,
        session_scoped: bool,
        mut record: Record,
    ) -> Result<T> {
        let read_only = matches!(method, Method::GET | Method::HEAD);
        let unscoped_read = read_only && !session_scoped;
        let replacement = || {
            if unscoped_read {
                Error::RetryLater
            } else {
                Error::ReauthRequired
            }
        };
        let recheck = |error| {
            if error == Error::ReauthRequired {
                replacement()
            } else {
                error
            }
        };
        let mut retried = false;
        loop {
            let response = self
                .client
                .send(
                    method.clone(),
                    path,
                    body,
                    Some((&self.audience, &record.token)),
                )
                .await;
            let error = match response {
                Ok(wire) => {
                    let rotate = wire.status() == expected && wire.rotation_required();
                    match decode_operator_response(wire, expected).await {
                        Ok(value) => {
                            if rotate {
                                // Maintenance failure must not turn a committed write into a failure.
                                let rotated = self.rotate_if_current(&record.session).await;
                                if unscoped_read
                                    && let Err(error @ (Error::SignedOut | Error::ReauthRequired)) =
                                        rotated
                                {
                                    return Err(recheck(error));
                                }
                            }
                            return Ok(value);
                        }
                        Err(error) => error,
                    }
                }
                Err(error) => error,
            };
            let next = match &error {
                _ if error.invalidates_operator_session() => {
                    let lock = self.store.lock(&self.audience).await?;
                    if let Some(current) = lock.read::<Record>().await? {
                        if current.session.identity() != record.session.identity() {
                            return Err(replacement());
                        }
                        if current.session.generation != record.session.generation {
                            return Err(if unscoped_read {
                                Error::RetryLater
                            } else {
                                error
                            });
                        }
                        lock.clear().await?;
                    }
                    return Err(if unscoped_read {
                        Error::SignedOut
                    } else {
                        error
                    });
                }
                Error::Api {
                    status: 409,
                    code: ApiCode::SessionRotationRequired,
                } if !retried => {
                    // This gate rejects the request before execution, including writes.
                    self.rotate_if_current(&record.session)
                        .await
                        .map_err(recheck)?
                }
                Error::Api {
                    status: 409,
                    code: ApiCode::SessionRotatedRetry,
                } => {
                    let lock = self.store.lock(&self.audience).await?;
                    let current = self
                        .load_record(&lock, Some(record.session.session_id))
                        .await
                        .map_err(recheck)?;
                    if current.session.generation <= record.session.generation {
                        return Err(Error::RetryLater);
                    }
                    if !read_only || retried {
                        return Err(error);
                    }
                    current
                }
                // Leave rate-limit timing to the caller's backoff.
                Error::Transport
                | Error::Api {
                    status: 408 | 500..=599,
                    ..
                } if read_only && !retried => self
                    .load_record(
                        &self.store.lock(&self.audience).await?,
                        Some(record.session.session_id),
                    )
                    .await
                    .map_err(recheck)?,
                _ => return Err(error),
            };
            if record.session.identity() != next.session.identity() {
                return Err(replacement());
            }
            retried = true;
            record = next;
        }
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

    /// Fetch the personal owner's mesh inventory. `previous` pins the (session, account).
    /// Credentials are read fresh before each request and the identity is rechecked before publishing.
    pub async fn personal_mesh_inventory(
        &self,
        previous: Option<(Uuid, Uuid)>,
    ) -> Result<Option<(Session, Organization, Vec<Machine>)>> {
        let record = match self
            .load_record(&self.store.lock(&self.audience).await?, None)
            .await
        {
            Ok(record) => record,
            Err(Error::SignedOut) => return Ok(None),
            Err(error) => return Err(error),
        };
        let identity = record.session.identity();
        if previous.is_some_and(|previous| previous != identity) {
            return Err(Error::ReauthRequired);
        }
        let orgs: Vec<Organization> = self
            .request_with_record::<_, ()>(Method::GET, "/v1/organizations", None, 200, false, record)
            .await?;
        let Some(org) = orgs
            .into_iter()
            .find(|org| org.kind == "personal" && org.role == "owner")
        else {
            return Ok(None);
        };
        let record = self
            .load_record(&self.store.lock(&self.audience).await?, Some(identity.0))
            .await?;
        if record.session.identity() != identity {
            return Err(Error::ReauthRequired);
        }
        let rows = self
            .request_with_record::<_, ()>(
                Method::GET,
                &format!("/v1/organizations/{}/machines", org.id),
                None,
                200,
                false,
                record,
            )
            .await?;
        let session = self.session().await?;
        if session.identity() != identity {
            return Err(Error::ReauthRequired);
        }
        Ok(Some((session, org, rows)))
    }

    /// Register (or renew) a Native endpoint for relay admission only.
    pub async fn quic_register_relay(
        &self, session: Uuid, endpoint_id: &str,
    ) -> Result<crate::quic::OperatorRelay> {
        if self.kind != OperatorKind::Native
            || endpoint_id.len() != 64
            || !endpoint_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Input);
        }
        self.request_scoped(Method::POST, "/v1/operator/relay",
            Some(&serde_json::json!({"operatorEndpointId": endpoint_id})), 200, Some(session)).await
    }

    pub async fn quic_connect(&self, machine: Uuid, session: Uuid, endpoint_id: &str) -> Result<crate::quic::Grant> {
        self.request_scoped(Method::POST, &format!("/v1/operator/machines/{machine}/connect"),
            Some(&serde_json::json!({"operatorEndpointId": endpoint_id})), 200, Some(session)).await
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
    use crate::tests::{ID, Server, callback_request, fixture_store, grant, redacted, token};
    use serde_json::json;

    fn operator(server: &Server, store: &Store) -> Operator {
        Operator::new(server.client(), store.clone(), OperatorKind::Cli)
    }

    async fn seed(op: &Operator) {
        op.save_grant(serde_json::from_value(grant()).unwrap())
            .await
            .unwrap();
    }

    fn personal_orgs() -> serde_json::Value {
        json!([{
            "id": crate::tests::ORG, "kind": "personal", "displayName": "Personal",
            "slug": "personal", "role": "owner", "createdAt": "fixture"
        }])
    }

    #[tokio::test]
    async fn mesh_inventory_reads_credentials_three_times_per_successful_poll() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = Operator::new(server.client(), store.clone(), OperatorKind::Native);
        let mut native = grant();
        native["clientType"] = json!("native");
        op.save_grant(serde_json::from_value(native).unwrap()).await.unwrap();
        for previous in [None, Some((ID, ID)), Some((ID, ID))] {
            let before = store.read_count();
            let (result, ()) = tokio::join!(op.personal_mesh_inventory(previous), async {
                let orgs = server.next().await;
                assert_eq!(orgs.path, "/v1/organizations");
                orgs.bearer(&token(1));
                orgs.reply(200, personal_orgs()).await;
                let machines = server.next().await;
                assert_eq!(machines.path, format!("/v1/organizations/{}/machines", crate::tests::ORG));
                machines.bearer(&token(1));
                machines.reply(200, json!([])).await;
            });
            let (session, org, rows) = result.unwrap().unwrap();
            assert_eq!(session.identity(), (ID, ID));
            assert_eq!(org.id, crate::tests::ORG);
            assert!(rows.is_empty());
            assert_eq!(store.read_count() - before, 3);
        }
        for wrong in [(crate::tests::ORG, ID), (ID, crate::tests::ORG)] {
            assert!(matches!(op.personal_mesh_inventory(Some(wrong)).await, Err(Error::ReauthRequired)));
        }
        server.assert_quiet();
    }

    #[tokio::test]
    async fn mesh_inventory_stops_before_using_a_replacement_account() {
        let server = Server::new().await;
        let (directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let other = operator(&server, &Store::fixture(directory.path().canonicalize().unwrap()));
        let (result, ()) = tokio::join!(op.personal_mesh_inventory(Some((ID, ID))), async {
            let orgs = server.next().await;
            orgs.bearer(&token(1));
            let mut replacement = grant();
            replacement["account"]["userId"] = json!(crate::tests::ORG);
            other.save_grant(serde_json::from_value(replacement).unwrap()).await.unwrap();
            orgs.reply(200, personal_orgs()).await;
        });
        assert!(matches!(result, Err(Error::ReauthRequired)));
        server.assert_quiet();
    }

    #[tokio::test]
    async fn mesh_inventory_uses_rotated_token_and_rechecks_after_last_response() {
        let server = Server::new().await;
        let (directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let other = operator(&server, &Store::fixture(directory.path().canonicalize().unwrap()));
        let (result, ()) = tokio::join!(op.personal_mesh_inventory(Some((ID, ID))), async {
            let orgs = server.next().await;
            orgs.bearer(&token(1));
            let (rotated, ()) = tokio::join!(other.rotate(), async {
                let rotate = server.next().await;
                assert_eq!(rotate.path, "/v1/auth/operator/rotate");
                rotate.bearer(&token(1));
                rotate.reply(200, json!({"token": token(2), "generation": 2})).await;
            });
            assert_eq!(rotated.unwrap().generation, 2);
            orgs.reply(200, personal_orgs()).await;
            let machines = server.next().await;
            assert_eq!(machines.path, format!("/v1/organizations/{}/machines", crate::tests::ORG));
            machines.bearer(&token(2));
            let (lock, _) = other.logout_record(Some(ID)).await.unwrap();
            lock.clear().await.unwrap();
            drop(lock);
            machines.reply(200, json!([])).await;
        });
        assert!(matches!(result, Err(Error::SignedOut)));
        assert!(op.personal_mesh_inventory(Some((ID, ID))).await.unwrap().is_none());
        server.assert_quiet();
    }

    #[tokio::test]
    async fn quic_grant_rejects_stale_session_before_sending() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        assert!(matches!(
            op.quic_connect(ID, crate::tests::ORG, "fixture-endpoint").await,
            Err(Error::ReauthRequired)
        ));
        server.assert_quiet();
    }

    #[tokio::test]
    async fn relay_registration_is_native_scoped_and_relay_only() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = Operator::new(server.client(), store.clone(), OperatorKind::Native);
        let mut native = grant();
        native["clientType"] = json!("native");
        op.save_grant(serde_json::from_value(native).unwrap()).await.unwrap();
        let key = "ab".repeat(32);
        assert!(matches!(op.quic_register_relay(ID, &key.to_uppercase()).await, Err(Error::Input)));
        assert!(matches!(operator(&server, &store).quic_register_relay(ID, &key).await, Err(Error::Input)));
        assert!(matches!(op.quic_register_relay(crate::tests::ORG, &key).await, Err(Error::ReauthRequired)));
        server.assert_quiet();

        for _ in 0..2 {
            let (registration, ()) = tokio::join!(op.quic_register_relay(ID, &key), async {
                let req = server.next().await;
                assert_eq!(req.path, "/v1/operator/relay");
                req.bearer(&token(1));
                assert_eq!(req.body, json!({"operatorEndpointId": key}));
                req.reply(200, json!({"relayUrl": "https://relay.fixture.invalid/"})).await;
            });
            assert_eq!(registration.unwrap().relay_url, "https://relay.fixture.invalid/");
        }
        server.assert_quiet();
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
            .load_record(&store.lock(&op_a.audience).await.unwrap(), None)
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
    async fn legacy_records_migrate_offline_and_use_normal_requests() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;

        for state in ["active", "rotation_in_flight", "rotation_uncertain"] {
            let lock = store.lock(&op.audience).await.unwrap();
            let mut legacy: serde_json::Value = lock.read().await.unwrap().unwrap();
            legacy["state"] = json!(state);
            lock.write(legacy).await.unwrap();
            drop(lock);

            assert_eq!(op.session().await.unwrap().generation, 1);
            server.assert_quiet();
            let lock = store.lock(&op.audience).await.unwrap();
            let migrated: serde_json::Value = lock.read().await.unwrap().unwrap();
            assert_eq!(migrated["state"], "active");
            drop(lock);

            let (result, ()) = tokio::join!(op.me(), async {
                let req = server.next().await;
                assert_eq!(req.path, "/v1/auth/me");
                req.bearer(&token(1));
                req.reply(200, json!({"roles":[],"stepUpProviders":[]})).await;
            });
            result.unwrap();
            server.assert_quiet();
        }
    }

    #[tokio::test]
    async fn inconclusive_rotation_keeps_token_until_success_or_explicit_rejection() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        seed(&operator(&server, &store)).await;
        let writes = Arc::new(AtomicUsize::new(0));
        let store = store.with_write_hook({
            let writes = writes.clone();
            move || {
                writes.fetch_add(1, Ordering::Relaxed);
            }
        });
        let op = operator(&server, &store);

        for response in [
            None,
            Some((503, json!({"code":"session_revoked"}))),
            Some((200, json!({"token":token(2),"generation":3}))),
        ] {
            let (result, ()) = tokio::join!(op.rotate(), async {
                let req = server.next().await;
                assert_eq!(req.path, "/v1/auth/operator/rotate");
                req.bearer(&token(1));
                assert_eq!(writes.load(Ordering::Relaxed), 0);
                if let Some((status, body)) = response {
                    req.reply(status, body).await;
                }
            });
            assert_eq!(result.unwrap_err(), Error::RetryLater);
            assert_eq!(op.session().await.unwrap().generation, 1);
            assert_eq!(writes.load(Ordering::Relaxed), 0);
            server.assert_quiet();
        }

        let (result, ()) = tokio::join!(op.me(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/me");
            req.bearer(&token(1));
            req.reply(409, json!({"code":"session_rotated_retry"})).await;
        });
        assert_eq!(result.unwrap_err(), Error::RetryLater);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
        server.assert_quiet();

        let (result, ()) = tokio::join!(op.me(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/me");
            req.bearer(&token(1));
            req.reply(200, json!({"roles":[],"stepUpProviders":[]})).await;
        });
        result.unwrap();
        assert_eq!(op.session().await.unwrap().generation, 1);
        assert_eq!(writes.load(Ordering::Relaxed), 0);

        let (result, ()) = tokio::join!(op.rotate(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/operator/rotate");
            req.bearer(&token(1));
            req.reply(200, json!({"token":token(2),"generation":2})).await;
        });
        assert_eq!(result.unwrap().generation, 2);
        assert_eq!(writes.load(Ordering::Relaxed), 1);

        let (result, ()) = tokio::join!(op.me(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/me");
            req.bearer(&token(2));
            req.reply(401, json!({"code":"token_reuse"})).await;
        });
        assert_eq!(result.unwrap_err(), Error::SignedOut);
        assert_eq!(op.session().await.unwrap_err(), Error::SignedOut);
        server.assert_quiet();
    }

    #[tokio::test]
    async fn logout_clears_only_on_success_or_definitive_rejection() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        for (status, expected) in [
            (
                503,
                Err(Error::Api {
                    status: 503,
                    code: ApiCode::SessionRevoked,
                }),
            ),
            (401, Ok(())),
            (204, Ok(())),
        ] {
            seed(&op).await;
            let (result, ()) = tokio::join!(op.logout(), async {
                let req = server.next().await;
                assert_eq!(req.path, "/v1/auth/operator/logout");
                req.bearer(&token(1));
                req.reply(status, json!({"code":"session_revoked"})).await;
            });
            assert_eq!(result, expected);
            assert_eq!(op.session().await.is_ok(), status == 503);
            server.assert_quiet();
        }
    }

    const LOGOUT_TEST_WAIT: Duration = Duration::from_secs(2);

    async fn failed_logout(op: &Operator, server: &Server) -> LocalLogout {
        let (result, ()) = tokio::join!(op.logout_with_recovery(LOGOUT_TEST_WAIT), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/operator/logout");
            req.bearer(&token(1));
            drop(req); // Simulate losing the connection without a response.
        });
        let (error, target) = result.unwrap().unwrap();
        assert!(error.is_retryable());
        assert_eq!(op.session().await.unwrap().session_id, ID);
        target
    }

    #[tokio::test]
    async fn failed_logout_leaves_an_explicit_local_only_option_for_that_audience() {
        let a = Server::new().await;
        let b = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&a, &store);
        let other = operator(&b, &store);
        seed(&op).await;
        seed(&other).await;
        let native = Operator::new(a.client(), store, OperatorKind::Native);
        let mut grant = grant();
        grant["clientType"] = json!("native");
        native
            .save_grant(serde_json::from_value(grant).unwrap())
            .await
            .unwrap();

        for wrong in [&other, &native] {
            assert_eq!(
                wrong
                    .logout_local(failed_logout(&op, &a).await, LOGOUT_TEST_WAIT)
                    .await,
                Err(Error::Audience)
            );
            assert_eq!(wrong.session().await.unwrap().session_id, ID);
        }
        op.logout_local(failed_logout(&op, &a).await, LOGOUT_TEST_WAIT)
            .await
            .unwrap();
        assert_eq!(op.session().await.unwrap_err(), Error::SignedOut);
        assert_eq!(other.session().await.unwrap().session_id, ID);
        assert_eq!(native.session().await.unwrap().session_id, ID);
        a.assert_quiet();
        b.assert_quiet();
    }

    #[tokio::test]
    async fn logout_does_not_mutate_when_credential_store_is_busy() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let target = failed_logout(&op, &server).await;
        let held = store.lock(&op.audience).await.unwrap();
        let wait = Duration::from_millis(30);

        assert!(matches!(
            op.logout_with_recovery(wait).await,
            Err(Error::RetryLater)
        ));
        assert_eq!(op.logout_local(target, wait).await, Err(Error::RetryLater));
        assert_eq!(
            op.read_record(&held, None).await.unwrap().session.session_id,
            ID
        );
        drop(held);
        assert_eq!(op.session().await.unwrap().session_id, ID);
        server.assert_quiet();
    }

    #[tokio::test]
    async fn local_logout_accepts_already_expired_credential() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let target = failed_logout(&op, &server).await;
        let (expired, ()) = tokio::join!(op.me(), async {
            server
                .next()
                .await
                .reply(401, json!({"code":"session_expired"}))
                .await;
        });
        assert_eq!(expired.unwrap_err(), Error::SignedOut);
        assert_eq!(op.logout_local(target, LOGOUT_TEST_WAIT).await, Ok(()));
        server.assert_quiet();
    }

    #[tokio::test]
    async fn remote_logout_failure_does_not_rewrite_legacy_records() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let lock = store.lock(&op.audience).await.unwrap();
        let mut legacy: serde_json::Value = lock.read().await.unwrap().unwrap();
        legacy["state"] = json!("rotation_uncertain");
        lock.write(legacy).await.unwrap();
        drop(lock);
        let (result, ()) = tokio::join!(op.logout_with_recovery(LOGOUT_TEST_WAIT), async {
            let req = server.next().await;
            req.bearer(&token(1));
            req.reply(503, json!(null)).await;
        });
        assert!(result.unwrap().is_some());
        let lock = store.lock(&op.audience).await.unwrap();
        let saved: serde_json::Value = lock.read().await.unwrap().unwrap();
        assert_eq!(saved["state"], "rotation_uncertain");
        server.assert_quiet();
    }

    #[tokio::test]
    async fn local_logout_rejects_replacement_and_rotated_credentials() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let before_rotation = failed_logout(&op, &server).await;
        let before_replacement = failed_logout(&op, &server).await;

        let (rotated, ()) = tokio::join!(op.rotate(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/operator/rotate");
            req.bearer(&token(1));
            req.reply(200, json!({"token":token(2),"generation":2})).await;
        });
        assert_eq!(rotated.unwrap().generation, 2);
        assert_eq!(
            op.logout_local(before_rotation, LOGOUT_TEST_WAIT).await,
            Err(Error::ReauthRequired)
        );
        assert_eq!(op.session().await.unwrap().generation, 2);

        let replacement_id = crate::tests::ORG;
        let mut replacement = grant();
        replacement["sessionId"] = json!(replacement_id);
        op.save_grant(serde_json::from_value(replacement).unwrap())
            .await
            .unwrap();
        assert_eq!(
            op.logout_local(before_replacement, LOGOUT_TEST_WAIT).await,
            Err(Error::ReauthRequired)
        );
        assert_eq!(op.session().await.unwrap().session_id, replacement_id);
        server.assert_quiet();
    }

    #[tokio::test]
    async fn retries_once_for_safe_reads_or_explicit_rotation_gate_only() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;
        let (result, ()) = tokio::join!(op.me(), async {
            let req = server.next().await;
            assert_eq!(req.path, "/v1/auth/me");
            drop(req);
            let req = server.next().await;
            req.bearer(&token(1));
            req.reply(503, json!(null)).await;
        });
        assert!(result.unwrap_err().is_retryable());

        for (status, code) in [
            (408, ""),
            (429, ""),
            (503, ""),
            (409, "session_rotated_retry"),
            (409, "session_rotation_required"),
        ] {
            let (result, ()) = tokio::join!(op.quic_connect(ID, ID, "fixture-endpoint"), async {
                let req = server.next().await;
                assert_eq!(req.path, format!("/v1/operator/machines/{ID}/connect"));
                req.bearer(&token(1));
                req.reply(status, json!({"code":code})).await;
                if code == "session_rotation_required" {
                    let req = server.next().await;
                    assert_eq!(req.path, "/v1/auth/operator/rotate");
                    req.bearer(&token(1));
                    req.reply(200, json!({"token":token(2),"generation":2}))
                        .await;
                    let retry = server.next().await;
                    assert_eq!(retry.path, format!("/v1/operator/machines/{ID}/connect"));
                    retry.bearer(&token(2));
                    retry.reply(409, json!({"code":code})).await;
                }
            });
            assert!(result.err().unwrap().is_retryable());
            assert_eq!(
                op.session().await.unwrap().generation,
                if code == "session_rotation_required" { 2 } else { 1 }
            );
            server.assert_quiet();
        }
    }

    #[tokio::test]
    async fn ordinary_invalidation_clears_only_the_requested_session_and_generation() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        seed(&op).await;

        for (session, generation) in [(ID, 2), (crate::tests::ORG, 2)] {
            let (result, ()) = tokio::join!(op.me(), async {
                let req = server.next().await;
                let lock = store.lock(&op.audience).await.unwrap();
                let mut current: Record = lock.read().await.unwrap().unwrap();
                current.session.session_id = session;
                current.session.generation = generation;
                lock.write(current).await.unwrap();
                req.reply(401, json!({"code":"session_expired"})).await;
            });
            assert_eq!(result.unwrap_err(), Error::RetryLater);
            let current = op.session().await.unwrap();
            assert_eq!(
                (current.session_id, current.generation),
                (session, generation)
            );
        }

        for (code, expected) in [
            (
                "unknown",
                Error::Api {
                    status: 401,
                    code: ApiCode::Unknown,
                },
            ),
            ("session_revoked", Error::SignedOut),
        ] {
            let (result, ()) = tokio::join!(op.me(), async {
                server.next().await.reply(401, json!({"code":code})).await;
            });
            assert_eq!(result.unwrap_err(), expected);
            assert_eq!(op.session().await.is_ok(), code == "unknown");
        }
        assert_eq!(op.session().await.unwrap_err(), Error::SignedOut);
        server.assert_quiet();
    }

    #[tokio::test]
    async fn rotation_revocation_reports_signed_out_but_keeps_committed_write_success() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        for (method, gated) in [
            (Method::GET, true),
            (Method::GET, false),
            (Method::POST, false),
        ] {
            seed(&op).await;
            let (result, ()) = tokio::join!(
                op.request::<CurrentUser, ()>(method.clone(), "/fixture", None, 200),
                async {
                    let req = server.next().await;
                    req.bearer(&token(1));
                    if gated {
                        req.reply(409, json!({"code":"session_rotation_required"}))
                            .await;
                    } else {
                        req.reply_with(
                            200,
                            json!({"userId":ID,"sessionId":ID,"roles":[],"stepUpProviders":[]}),
                            "X-DDG-Session-Rotate: required\r\n",
                        )
                        .await;
                    }
                    let req = server.next().await;
                    assert_eq!(req.path, "/v1/auth/operator/rotate");
                    req.bearer(&token(1));
                    req.reply(401, json!({"code":"session_revoked"})).await;
                }
            );
            if method == Method::GET {
                assert_eq!(result.unwrap_err(), Error::SignedOut);
            } else {
                assert_eq!(result.unwrap().session_id, Some(ID));
            }
            assert_eq!(op.session().await.unwrap_err(), Error::SignedOut);
            server.assert_quiet();
        }
    }

    #[tokio::test]
    async fn rotation_gate_never_retries_with_a_replacement_session() {
        let server = Server::new().await;
        let (_directory, store) = fixture_store();
        let op = operator(&server, &store);
        for (method, scope, expected) in [
            (Method::GET, None, Error::RetryLater),
            (Method::POST, Some(ID), Error::ReauthRequired),
        ] {
            seed(&op).await;
            let (result, ()) = tokio::join!(
                op.request_scoped::<CurrentUser, ()>(method, "/fixture", None, 200, scope),
                async {
                    let req = server.next().await;
                    let mut new_grant = grant();
                    new_grant["sessionId"] = json!(crate::tests::ORG);
                    op.save_grant(serde_json::from_value(new_grant).unwrap())
                        .await
                        .unwrap();
                    req.reply(409, json!({"code":"session_rotation_required"}))
                        .await;
                }
            );
            assert_eq!(result.unwrap_err(), expected);
            assert_eq!(op.session().await.unwrap().session_id, crate::tests::ORG);
            server.assert_quiet();
        }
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
