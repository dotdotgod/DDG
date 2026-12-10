use crate::{Error, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use url::Url;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Origin(String);

impl Origin {
    pub fn parse(input: &str) -> Result<Self> {
        let url = Url::parse(input).map_err(|_| Error::Origin)?;
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err(Error::Origin);
        }
        let origin = Self::from_url(&url)?;
        if url.scheme() == "http" {
            // Do not accept legacy numeric spellings of loopback addresses.
            let authority = input
                .split_once("://")
                .ok_or(Error::Origin)?
                .1
                .trim_end_matches('/');
            let host = url.host_str().ok_or(Error::Origin)?;
            if !authority
                .get(..host.len())
                .is_some_and(|h| h.eq_ignore_ascii_case(host))
                || !authority
                    .get(host.len()..)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
            {
                return Err(Error::Origin);
            }
        }
        Ok(origin)
    }

    pub(crate) fn from_url(url: &Url) -> Result<Self> {
        let host = url.host_str().ok_or(Error::Origin)?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Origin);
        }
        match url.scheme() {
            "https" => (),
            "http" if matches!(host, "127.0.0.1" | "[::1]" | "localhost") => (),
            _ => return Err(Error::Origin),
        }
        let port = url
            .port_or_known_default()
            .filter(|p| *p != 0)
            .ok_or(Error::Origin)?;
        Ok(Self(format!("{}://{host}:{port}", url.scheme())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn key(&self) -> String {
        format!("{:x}", Sha256::digest(self.0.as_bytes()))[..16].to_owned()
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorKind {
    Cli,
    Native,
}

use serde::Deserialize;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Audience {
    origin: Origin,
    purpose: Purpose,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Purpose {
    Operator(OperatorKind),
    Host(String),
}

impl Audience {
    pub fn operator(origin: Origin, kind: OperatorKind) -> Self {
        Self {
            origin,
            purpose: Purpose::Operator(kind),
        }
    }

    pub fn host(origin: Origin, host_id: &str) -> Result<Self> {
        if !(8..=128).contains(&host_id.encode_utf16().count())
            || host_id.chars().any(char::is_control)
        {
            return Err(Error::Input);
        }
        Ok(Self {
            origin,
            purpose: Purpose::Host(host_id.to_owned()),
        })
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    pub fn service(&self) -> &'static str {
        match self.purpose {
            Purpose::Operator(OperatorKind::Cli) => "ddg-cloud-cli",
            Purpose::Operator(OperatorKind::Native) => "ddg-cloud-native",
            Purpose::Host(_) => "ddg-cloud-host",
        }
    }

    pub fn account(&self) -> String {
        match &self.purpose {
            Purpose::Operator(_) => format!("op:{}", self.origin.key()),
            Purpose::Host(id) => format!("host:{}:{id}", self.origin.key()),
        }
    }

    pub(crate) fn purpose_name(&self) -> &'static str {
        match self.purpose {
            Purpose::Operator(OperatorKind::Cli) => "operator_cli",
            Purpose::Operator(OperatorKind::Native) => "operator_native",
            Purpose::Host(_) => "host",
        }
    }

    pub(crate) fn host_id(&self) -> Option<&str> {
        match &self.purpose {
            Purpose::Host(id) => Some(id),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_port_loopback_and_canonical_origin() {
        let a = Origin::parse("HTTPS://A.Example/").unwrap();
        assert_eq!(a.as_str(), "https://a.example:443");
        assert_eq!(a, Origin::parse("https://a.example:443").unwrap());
        assert_ne!(
            a.key(),
            Origin::parse("https://a.example:8443").unwrap().key()
        );
        assert_ne!(
            a.key(),
            Origin::parse("https://b.example:443").unwrap().key()
        );
        for url in [
            "http://127.0.0.1:8084",
            "http://[::1]:8084",
            "http://localhost:8084",
        ] {
            let local = Origin::parse(url).unwrap();
            assert_eq!(local.as_str(), url);
            assert_ne!(local.key(), a.key());
        }
        for url in [
            "http://a.example",
            "http://127.0.0.2",
            "http://127.1",
            "http://2130706433",
            "http://localhost.example",
            "http://[::ffff:127.0.0.1]",
            "https://name:pass@a.example",
            "https://a.example/path",
            "https://a.example/?q=1",
            "https://a.example/#x",
        ] {
            assert_eq!(Origin::parse(url), Err(Error::Origin));
        }
    }
}
