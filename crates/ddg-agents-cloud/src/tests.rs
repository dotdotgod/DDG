use crate::{client::Client, origin::Origin, store::Store};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time,
};
use uuid::Uuid;

pub(crate) const ID: Uuid = Uuid::from_u128(1);
pub(crate) const ORG: Uuid = Uuid::from_u128(2);

pub(crate) fn fixture_store() -> (tempfile::TempDir, Store) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let store = Store::fixture(dir.path().canonicalize().unwrap());
    (dir, store)
}

pub(crate) struct Server(TcpListener);
impl Server {
    pub(crate) async fn new() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }
    pub(crate) fn client(&self) -> Client {
        Client::new(Origin::parse(&format!("http://{}", self.0.local_addr().unwrap())).unwrap())
            .unwrap()
    }
    pub(crate) async fn next(&self) -> Request {
        let (mut stream, _) = time::timeout(Duration::from_secs(2), self.0.accept())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = vec![];
        let (head, path, auth, size) = loop {
            assert!(stream.read_buf(&mut bytes).await.unwrap() > 0);
            let mut headers = [httparse::EMPTY_HEADER; 32];
            let mut req = httparse::Request::new(&mut headers);
            if let httparse::Status::Complete(head) = req.parse(&bytes).unwrap() {
                let h = |key: &str| {
                    req.headers
                        .iter()
                        .find(|h| h.name.eq_ignore_ascii_case(key))
                        .map(|h| h.value)
                };
                let auth = h("authorization").map(|v| v.to_vec());
                let content_length = h("content-length");
                if req.method == Some("POST") {
                    assert!(
                        content_length.is_some(),
                        "POST {} is missing Content-Length",
                        req.path.unwrap()
                    );
                }
                let size = content_length
                    .map(|v| std::str::from_utf8(v).unwrap().parse::<usize>().unwrap())
                    .unwrap_or(0);
                break (head, req.path.unwrap().to_owned(), auth, size);
            }
        };
        while bytes.len() < head + size {
            assert!(stream.read_buf(&mut bytes).await.unwrap() > 0);
        }
        let body = if size == 0 {
            Value::Null
        } else {
            serde_json::from_slice(&bytes[head..head + size])
                .unwrap_or_else(|_| panic!("invalid fixture body"))
        };
        Request {
            stream,
            path,
            auth,
            body,
        }
    }
    pub(crate) fn assert_quiet(&self) {
        let mut accept = std::pin::pin!(self.0.accept());
        assert!(
            std::future::Future::poll(
                accept.as_mut(),
                &mut std::task::Context::from_waker(std::task::Waker::noop())
            )
            .is_pending()
        );
    }
}

pub(crate) struct Request {
    stream: TcpStream,
    pub(crate) path: String,
    pub(crate) auth: Option<Vec<u8>>,
    pub(crate) body: Value,
}
impl Request {
    pub(crate) fn bearer(&self, token: &str) {
        assert!(
            self.auth.as_deref() == Some(format!("Bearer {token}").as_bytes()),
            "wrong bearer"
        );
    }
    pub(crate) async fn reply(self, status: u16, value: Value) {
        self.reply_with(status, value, "").await;
    }
    pub(crate) async fn reply_with(mut self, status: u16, value: Value, headers: &str) {
        let body = value.to_string();
        let response = format!(
            "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        );
        self.stream.write_all(response.as_bytes()).await.unwrap();
    }
}

pub(crate) fn token(generation: u64) -> String {
    format!("ddg_op_fixture_{generation}")
}
pub(crate) fn grant() -> Value {
    json!({"token": token(1), "sessionId": ID, "generation": 1, "clientType":"cli", "idleExpiresAt":null,
        "account":{"userId":ID,"name":"test","email":null}})
}

pub(crate) async fn callback_request(addr: SocketAddr, target: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    reply
}

pub(crate) fn redacted(text: &str) {
    for secret in [
        "ddg_op_",
        "ddg_hs_",
        "candidateCredential",
        "codeVerifier",
        "deviceCode",
        "opaque-fixture",
    ] {
        assert!(
            !text.contains(secret),
            "public output contained secret material"
        );
    }
}
