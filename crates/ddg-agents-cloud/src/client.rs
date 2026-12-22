use crate::{
    ApiCode, Error, Result, Secret,
    origin::{Audience, DEFAULT_BROWSER_ORIGIN, DEFAULT_CLOUD_ORIGIN, Origin},
};
use reqwest::{Method, StatusCode, header::CONTENT_LENGTH};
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
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self { origin, http })
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    pub fn machines_url(&self) -> Result<Url> {
        self.browser_url("/machines", "/machines")
    }

    pub(crate) fn browser_url(&self, raw: &str, path: &str) -> Result<Url> {
        let default_origin = Origin::parse(DEFAULT_CLOUD_ORIGIN)?;
        let browser_origin = if self.origin == default_origin {
            Origin::parse(DEFAULT_BROWSER_ORIGIN)?
        } else {
            self.origin.clone()
        };
        let base = Url::parse(browser_origin.as_str()).map_err(|_| Error::Protocol)?;
        let url = base.join(raw).map_err(|_| Error::Protocol)?;
        if Origin::from_url(&url).as_ref() != Ok(&browser_origin)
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
        let is_post = method == Method::POST;
        let mut request = self.request(method, path, auth)?.timeout(Duration::from_secs(10));
        if let Some(body) = body {
            request = request.json(body);
        } else if is_post {
            request = request.header(CONTENT_LENGTH, "0");
        }
        let response = request.send().await.map_err(|_| Error::Transport)?;
        Ok(Wire(response))
    }

    pub(crate) fn request(
        &self,
        method: Method,
        path: &str,
        auth: Option<(&Audience, &Secret)>,
    ) -> Result<reqwest::RequestBuilder> {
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
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_browser_links_use_only_the_browser_origin() {
        let client =
            Client::new(Origin::parse("https://agent-api.dotdotgod.com:443").unwrap()).unwrap();
        for path in ["/auth/device", "/auth/authorize", "/machines/enroll"] {
            let relative = format!("{path}?code=fixture");
            let absolute = format!("https://agent.dotdotgod.com{relative}");
            for raw in [&relative, &absolute] {
                assert_eq!(client.browser_url(raw, path).unwrap().as_str(), absolute);
            }
        }
        assert_eq!(
            client.machines_url().unwrap().as_str(),
            "https://agent.dotdotgod.com/machines"
        );
        for raw in [
            "https://agent-api.dotdotgod.com/auth/device",
            "//agent.dotdotgod.com.example/auth/device",
            "https://agent.dotdotgod.com:8443/auth/device",
            "http://agent.dotdotgod.com/auth/device",
            "https://user@agent.dotdotgod.com/auth/device",
            "/auth/device#fragment",
            "/auth/authorize",
        ] {
            assert_eq!(
                client.browser_url(raw, "/auth/device"),
                Err(Error::Protocol)
            );
        }
    }

    #[test]
    fn custom_browser_links_keep_the_configured_origin() {
        for origin in [
            "http://localhost:8084",
            "https://agent-api.dotdotgod.com:8443",
            "https://agent.dotdotgod.com",
        ] {
            let client = Client::new(Origin::parse(origin).unwrap()).unwrap();
            let absolute = format!("{origin}/auth/device");
            for raw in ["/auth/device", absolute.as_str()] {
                assert_eq!(
                    client.browser_url(raw, "/auth/device").unwrap().as_str(),
                    absolute
                );
            }
            assert_eq!(
                client.machines_url().unwrap().as_str(),
                format!("{origin}/machines")
            );
            assert_eq!(
                client.browser_url("https://wrong.example/auth/device", "/auth/device"),
                Err(Error::Protocol)
            );
        }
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
        let bytes = self.0.bytes().await.map_err(|_| Error::Transport)?;
        serde_json::from_slice(&bytes).map_err(|_| Error::Protocol)
    }

    pub async fn no_content(self) -> Result<()> {
        if self.0.status() == StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(self.error().await)
        }
    }
}
