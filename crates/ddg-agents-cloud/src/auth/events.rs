use super::{Duration, Error, Instant, Method, Operator, Result, Uuid, time};
use reqwest::header::{ACCEPT, CONTENT_TYPE};

// Allow two missed 20s heartbeats plus scheduling slack.
const IDLE: Duration = Duration::from_secs(45);
const MAX_FRAME: usize = 4096;

impl Operator {
    /// One subscription. Only REST reads inventory or performs token maintenance.
    pub async fn machine_events(
        &self,
        org: Uuid,
        session: Uuid,
        account: Uuid,
        mut invalidate: impl FnMut(),
    ) -> Result<()> {
        let record = self
            .read_record(&self.store.lock(&self.audience).await?, Some(session))
            .await?;
        if record.session.identity() != (session, account) {
            return Err(Error::ReauthRequired);
        }
        let request = self.client.request(
            Method::GET,
            &format!("/v1/organizations/{org}/machines/events"),
            Some((&self.audience, &record.token)),
        )?;
        let mut response = time::timeout(
            Duration::from_secs(10),
            request.header(ACCEPT, "text/event-stream").send(),
        )
        .await
        .map_err(|_| Error::Transport)?
        .map_err(|_| Error::Transport)?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err(Error::ReauthRequired),
            404 => return Err(Error::Api { status: 404, code: crate::ApiCode::Unknown }),
            _ => return Err(Error::Transport),
        }
        if !response.headers().get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(';').next().unwrap().trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return Err(Error::Protocol);
        }
        let mut parser = Frames::default();
        let mut deadline = Instant::now() + IDLE;
        loop {
            let chunk = time::timeout_at(deadline, response.chunk())
                .await
                .map_err(|_| Error::Transport)?
                .map_err(|_| Error::Transport)?
                .ok_or(Error::Transport)?;
            for byte in chunk {
                if parser.push(byte)? {
                    invalidate();
                }
                if parser.ready && byte == b'\n' {
                    deadline = Instant::now() + IDLE;
                }
            }
        }
    }
}

#[derive(Default)]
struct Frames {
    line: Vec<u8>,
    size: usize,
    event: bool,
    data: bool,
    ready: bool,
}

impl Frames {
    fn push(&mut self, byte: u8) -> Result<bool> {
        self.size += 1;
        if self.size > MAX_FRAME {
            return Err(Error::Protocol);
        }
        if byte != b'\n' {
            self.line.push(byte);
            return Ok(false);
        }
        let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
        let mut dispatch = false;
        if line.is_empty() {
            dispatch = self.event && self.data;
            self.ready |= dispatch;
            self.event = false;
            self.data = false;
            self.size = 0;
        } else if let Some(name) = line.strip_prefix(b"event:") {
            self.event = match name.trim_ascii() {
                b"ready" => !self.ready,
                b"changed" => self.ready,
                _ => false,
            };
        } else if let Some(data) = line.strip_prefix(b"data:") {
            self.data = data.trim_ascii() == b"{}";
        }
        self.line.clear();
        Ok(dispatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{ID, ORG, Server, fixture_store, grant, token};
    use crate::origin::OperatorKind;

    #[test]
    fn mesh_frames_require_ready_and_complete_bounded_events() {
        let mut frames = Frames::default();
        let mut feed = |bytes: &[u8]| bytes.iter().filter(|&&b| frames.push(b).unwrap()).count();
        assert_eq!(feed(b"event: changed\ndata: {}\n\nevent: rea"), 0);
        assert_eq!(feed(b"dy\r\ndata: {}\r\n"), 0);
        assert_eq!(feed(b"\r\n: ping\n\nevent: other\ndata: {}\n\n"), 1);
        assert_eq!(feed(b"event: changed\ndata: {}\n\nevent: changed\ndata: {}\n\n"), 2);
        assert_eq!(feed(&[b'x'; MAX_FRAME]), 0);
        assert_eq!(frames.push(b'x'), Err(Error::Protocol));
    }

    #[tokio::test]
    async fn mesh_events_check_identity_and_use_operator_bearer() {
        let server = Server::new().await;
        let (_dir, store) = fixture_store();
        let op = Operator::new(server.client(), store, OperatorKind::Cli);
        op.save_grant(serde_json::from_value(grant()).unwrap()).await.unwrap();
        for (session, account) in [(ORG, ID), (ID, ORG)] {
            assert_eq!(op.machine_events(ORG, session, account, || panic!()).await, Err(Error::ReauthRequired));
        }
        server.assert_quiet();
        let (result, ()) = tokio::join!(op.machine_events(ORG, ID, ID, || panic!()), async {
            let req = server.next().await;
            assert_eq!(req.path, format!("/v1/organizations/{ORG}/machines/events"));
            req.bearer(&token(1));
            req.reply(404, serde_json::Value::Null).await;
        });
        assert!(matches!(result, Err(Error::Api { status: 404, .. })));
    }
}
