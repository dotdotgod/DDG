use crate::{
    ApiCode, Error, Result, Secret,
    origin::{Audience, Origin},
};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;
use url::Url;

#[derive(Clone)]
pub struct Client {
    origin: Origin,
    http: reqwest::Client,
}

impl Client {
    pub fn new(origin: Origin) -> Result<Self> {
        let http = reqwest::Client::builder()
            .use_rustls_tls()
            .no_proxy()
            .resolve_to_addrs(
                "localhost",
                &["127.0.0.1:0".parse().unwrap(), "[::1]:0".parse().unwrap()],
            )
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self { origin, http })
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    pub async fn system_meta(&self) -> Result<crate::mesh::SystemMeta> {
        self.send::<()>(Method::GET, "/v1/system/meta", None, None)
            .await?
            .json(200)
            .await
    }

    pub(crate) fn browser_url(&self, raw: &str, path: &str) -> Result<Url> {
        let base = Url::parse(self.origin.as_str()).map_err(|_| Error::Protocol)?;
        let url = base.join(raw).map_err(|_| Error::Protocol)?;
        if Origin::from_url(&url).ok().as_ref() != Some(&self.origin)
            || url.path() != path
            || url.fragment().is_some()
        {
            return Err(Error::Protocol);
        }
        Ok(url)
    }

    pub(crate) async fn send<B: Serialize + ?Sized>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        auth: Option<(&Audience, &Secret)>,
    ) -> Result<Wire> {
        let url = Url::parse(&format!("{}{path}", self.origin)).map_err(|_| Error::Protocol)?;
        if Origin::from_url(&url)? != self.origin {
            return Err(Error::Audience);
        }
        let mut request = self.http.request(method, url);
        if let Some((audience, token)) = auth {
            if audience.origin() != &self.origin {
                return Err(Error::Audience);
            }
            token.check(if audience.host_id().is_some() {
                "ddg_hs_"
            } else {
                "ddg_op_"
            })?;
            request = request.bearer_auth(token.raw());
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|_| Error::Transport)?;
        Ok(Wire(response))
    }
}

pub(crate) struct Wire(reqwest::Response);

#[derive(Deserialize)]
pub(crate) struct Failure {
    #[serde(default = "unknown")]
    pub code: ApiCode,
    pub interval: Option<u64>,
}
fn unknown() -> ApiCode {
    ApiCode::Unknown
}

impl Wire {
    pub fn status(&self) -> u16 {
        self.0.status().as_u16()
    }

    pub fn rotation_required(&self) -> bool {
        self.0
            .headers()
            .get("X-DDG-Session-Rotate")
            .is_some_and(|v| v == "required")
    }

    pub async fn problem(self) -> (u16, Failure) {
        let status = self.status();
        let problem = self.0.json().await.unwrap_or(Failure {
            code: ApiCode::Unknown,
            interval: None,
        });
        (status, problem)
    }

    pub async fn error(self) -> Error {
        let (status, problem) = self.problem().await;
        Error::Api {
            status,
            code: problem.code,
        }
    }

    pub async fn json<T: DeserializeOwned>(self, expected: u16) -> Result<T> {
        if self.status() != expected {
            return Err(self.error().await);
        }
        self.0.json().await.map_err(|e| {
            if e.is_timeout() {
                Error::Transport
            } else {
                Error::Protocol
            }
        })
    }

    pub async fn no_content(self) -> Result<()> {
        if self.0.status() == StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(self.error().await)
        }
    }
}
