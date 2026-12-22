//! One instance per inherited stream. Frames are a 4-byte big-endian byte count
//! followed by a v1 JSON command (maximum 4096 bytes). Host sends Open first,
//! echoes successful Attach/Detach, and ends the stream on Close or revocation.
//! Invalid commands terminate the channel without a reply.

use super::{BrowserCommand, BrowserMode, BrowserParent, HostService, RpcError};
use std::{io, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::{sync::oneshot, time::timeout};

const MAX_FRAME: usize = 4096;

impl HostService {
    /// Only trusted Core code may supply the preauthorized assignment and the
    /// endpoint inherited by the verified Browser child. This is not authentication.
    #[allow(dead_code)] // Retain the general v1 channel; the launcher requires a ready handshake.
    pub(crate) async fn serve_browser_child(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        parent: BrowserParent,
        mode: BrowserMode,
    ) -> io::Result<()> {
        BrowserChannel::new(self, parent, mode)?
            .serve(stream, None)
            .await
    }
}

pub(super) struct BrowserChannel<'a> {
    host: &'a HostService,
    parent: BrowserParent,
    open: BrowserCommand,
    revoked: oneshot::Receiver<()>,
}

impl<'a> BrowserChannel<'a> {
    pub(super) fn new(
        host: &'a HostService,
        parent: BrowserParent,
        mode: BrowserMode,
    ) -> io::Result<Self> {
        let (open, revoked) = host.browser_child_open(&parent, mode).map_err(rejected)?;
        Ok(Self {
            host,
            parent,
            open,
            revoked,
        })
    }

    pub(super) async fn serve(
        mut self,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
        ready: Option<(&mut Option<oneshot::Sender<io::Result<String>>>, Duration)>,
    ) -> io::Result<()> {
        let BrowserCommand::Open { app_instance, .. } = &self.open else {
            unreachable!("host assigns Open")
        };
        let host = self.host;
        let parent = &self.parent;
        let open = &self.open;
        tokio::select! {
            biased;
            _ = &mut self.revoked => Ok(()),
            result = async {
                if let Some((report, limit)) = ready {
                    timeout(limit, async {
                        write_frame(&mut stream, open).await?;
                        let expected = BrowserCommand::Detach {
                            version: super::BrowserV1,
                            app_instance: app_instance.clone(),
                        };
                        if read_frame(&mut stream).await?.as_ref() != Some(&expected) {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "browser peer did not send its ready Detach"));
                        }
                        host.browser_child_apply(parent, &expected).map_err(rejected)?;
                        write_frame(&mut stream, &expected).await
                    }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "browser ready handshake timed out"))??;
                    if let Some(report) = report.take() {
                        let _ = report.send(Ok(app_instance.clone()));
                    }
                    // No further commands are part of the headless blank-page contract.
                    return match read_frame(&mut stream).await? {
                        None => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "browser peer closed before revocation")),
                        Some(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected command after browser ready")),
                    };
                }

                write_frame(&mut stream, open).await?;
                while let Some(command) = read_frame(&mut stream).await? {
                    match &command {
                        BrowserCommand::Attach { app_instance: id, .. }
                        | BrowserCommand::Detach { app_instance: id, .. }
                        | BrowserCommand::Close { app_instance: id, .. } if id == app_instance => {}
                        _ => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "command is not assigned to this browser channel")),
                    }
                    host.browser_child_apply(parent, &command).map_err(rejected)?;
                    if matches!(command, BrowserCommand::Close { .. }) {
                        return Ok(());
                    }
                    write_frame(&mut stream, &command).await?;
                }
                Ok(())
            } => result,
        }
    }
}

impl Drop for BrowserChannel<'_> {
    fn drop(&mut self) {
        if let BrowserCommand::Open { app_instance, .. } = &self.open {
            self.host.lock().ops.browser_children.remove(app_instance);
        }
    }
}

fn rejected(error: RpcError) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, error.message)
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<BrowserCommand>> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await?;
    let len = u32::from_be_bytes(header) as usize;
    let mut body = [0; MAX_FRAME];
    if !(1..=MAX_FRAME).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid browser frame length",
        ));
    }
    reader.read_exact(&mut body[..len]).await?;
    serde_json::from_slice(&body[..len])
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid browser command"))
}

async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    command: &BrowserCommand,
) -> io::Result<()> {
    let body = serde_json::to_vec(command).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "browser frame exceeds limit",
        ));
    }
    writer.write_u32(body.len() as u32).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::host_service::tests::{Fixture, PARENT, fixture_catalog};
    use ddg_agents_proto::app::BrowserV1;
    use std::{sync::Arc, time::Duration};
    use tokio::{io::DuplexStream, task::JoinHandle, time::timeout};

    fn parent() -> BrowserParent {
        BrowserParent {
            host_id: "test".into(),
            session_id: PARENT.into(),
            run_generation: 1.try_into().unwrap(),
        }
    }

    async fn connect(
        host: &Arc<HostService>,
    ) -> (DuplexStream, BrowserCommand, JoinHandle<io::Result<()>>) {
        let (server, mut peer) = tokio::io::duplex(MAX_FRAME);
        let host = host.clone();
        let task = tokio::spawn(async move {
            host.serve_browser_child(server, parent(), BrowserMode::Agent)
                .await
        });
        let open = timeout(Duration::from_secs(2), read_frame(&mut peer))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        (peer, open, task)
    }

    async fn finish(task: JoinHandle<io::Result<()>>) -> io::Result<()> {
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn browser_channel_validates_the_expected_parent_before_open() {
        let f = Fixture::new(fixture_catalog()).await;
        for wrong in [
            BrowserParent {
                host_id: "wrong".into(),
                ..parent()
            },
            BrowserParent {
                session_id: "ses_00000000000000000000000000".into(),
                ..parent()
            },
            BrowserParent {
                run_generation: 2.try_into().unwrap(),
                ..parent()
            },
        ] {
            let (server, mut peer) = tokio::io::duplex(MAX_FRAME);
            assert_eq!(
                f.host
                    .serve_browser_child(server, wrong, BrowserMode::User)
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(read_frame(&mut peer).await.unwrap().is_none());
            assert!(f.host.lock().ops.browser_children.is_empty());
        }
    }

    #[tokio::test]
    async fn browser_channel_only_applies_its_own_commands() {
        let f = Fixture::new(fixture_catalog()).await;
        let (mut a, open, task_a) = connect(&f.host).await;
        let BrowserCommand::Open {
            app_instance,
            host_id,
            parent_id,
            generation,
            mode,
            ..
        } = open
        else {
            panic!("not Open")
        };
        assert_eq!(
            (host_id, parent_id, generation, mode),
            (
                parent().host_id,
                parent().session_id,
                parent().run_generation,
                BrowserMode::Agent
            )
        );
        let (mut b, _, task_b) = connect(&f.host).await;
        let close = BrowserCommand::Close {
            version: BrowserV1,
            app_instance: app_instance.clone(),
        };
        write_frame(&mut b, &close).await.unwrap();
        assert_eq!(
            finish(task_b).await.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(f.host.lock().ops.browser_children.len(), 1);
        for command in [
            BrowserCommand::Detach {
                version: BrowserV1,
                app_instance: app_instance.clone(),
            },
            BrowserCommand::Attach {
                version: BrowserV1,
                app_instance,
            },
        ] {
            write_frame(&mut a, &command).await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(2), read_frame(&mut a))
                    .await
                    .unwrap()
                    .unwrap(),
                Some(command)
            );
        }
        write_frame(&mut a, &close).await.unwrap();
        finish(task_a).await.unwrap();
        assert!(read_frame(&mut a).await.unwrap().is_none());
        assert!(f.host.lock().ops.browser_children.is_empty());
    }

    #[tokio::test]
    async fn browser_channel_rejects_invalid_frames_and_peer_open() {
        let f = Fixture::new(fixture_catalog()).await;
        for (body, kind) in [
            (
                br#"{"op":"attach","appInstance":"x"}"#.as_slice(),
                io::ErrorKind::InvalidData,
            ),
            (
                br#"{"op":"close","version":2,"appInstance":"x"}"#,
                io::ErrorKind::InvalidData,
            ),
            (
                br#"{"op":"close","version":1,"version":1,"appInstance":"x"}"#,
                io::ErrorKind::InvalidData,
            ),
            (
                br#"{"op":"detach","version":1,"appInstance":"x","url":"https://example.com"}"#,
                io::ErrorKind::InvalidData,
            ),
            (br#"["close",1,"x"]"#, io::ErrorKind::InvalidData),
            (b"", io::ErrorKind::InvalidData),
        ] {
            let (mut peer, _, task) = connect(&f.host).await;
            peer.write_u32(body.len() as u32).await.unwrap();
            peer.write_all(body).await.unwrap();
            assert_eq!(finish(task).await.unwrap_err().kind(), kind);
            assert!(f.host.lock().ops.browser_children.is_empty());
        }
        let (mut peer, _, task) = connect(&f.host).await;
        peer.write_u32(MAX_FRAME as u32 + 1).await.unwrap();
        assert_eq!(
            finish(task).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let (mut peer, open, task) = connect(&f.host).await;
        write_frame(&mut peer, &open).await.unwrap();
        assert_eq!(
            finish(task).await.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(f.host.lock().ops.browser_children.is_empty());
    }

    #[tokio::test]
    async fn browser_channel_eof_and_cancellation_release_the_slot() {
        let f = Fixture::new(fixture_catalog()).await;
        let (peer, _, task) = connect(&f.host).await;
        drop(peer);
        finish(task).await.unwrap();
        assert!(f.host.lock().ops.browser_children.is_empty());
        let (mut peer, _, task) = connect(&f.host).await;
        peer.write_all(&[0, 0]).await.unwrap();
        peer.shutdown().await.unwrap();
        assert_eq!(
            finish(task).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(f.host.lock().ops.browser_children.is_empty());
        let (_peer, _, task) = connect(&f.host).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(f.host.lock().ops.browser_children.is_empty());
    }

    #[tokio::test]
    async fn browser_channel_reports_ready_only_for_its_echoed_detach() {
        let f = Fixture::new(fixture_catalog()).await;
        for valid in [false, true] {
            let (server, mut peer) = tokio::io::duplex(MAX_FRAME);
            let host = f.host.clone();
            let (report, mut ready) = oneshot::channel();
            let task = tokio::spawn(async move {
                BrowserChannel::new(&host, parent(), BrowserMode::Agent)?
                    .serve(server, Some((&mut Some(report), Duration::from_secs(2))))
                    .await
            });
            let Some(BrowserCommand::Open { app_instance, .. }) =
                timeout(Duration::from_secs(2), read_frame(&mut peer))
                    .await
                    .unwrap()
                    .unwrap()
            else {
                panic!("expected Open");
            };
            assert!(matches!(
                ready.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            let detach = BrowserCommand::Detach {
                version: BrowserV1,
                app_instance: if valid {
                    app_instance.clone()
                } else {
                    "foreign".into()
                },
            };
            write_frame(&mut peer, &detach).await.unwrap();
            if valid {
                assert_eq!(
                    timeout(Duration::from_secs(2), read_frame(&mut peer))
                        .await
                        .unwrap()
                        .unwrap(),
                    Some(detach)
                );
                assert_eq!(ready.await.unwrap().unwrap(), app_instance);
                f.host.reconcile(&mut f.host.lock(), &[]);
                finish(task).await.unwrap();
            } else {
                assert_eq!(
                    finish(task).await.unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                assert!(ready.await.is_err());
            }
            assert!(f.host.lock().ops.browser_children.is_empty());
        }
    }

    #[tokio::test]
    async fn browser_channel_parent_revocation_closes_idle_stream() {
        let f = Fixture::new(fixture_catalog()).await;
        let (mut peer, _, task) = connect(&f.host).await;
        f.host.reconcile(&mut f.host.lock(), &[]);
        finish(task).await.unwrap();
        assert!(read_frame(&mut peer).await.unwrap().is_none());
        assert!(f.host.lock().ops.browser_children.is_empty());
    }
}
