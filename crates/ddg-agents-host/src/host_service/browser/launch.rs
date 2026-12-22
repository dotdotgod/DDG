//! Private, agent-only launcher. Install provenance is checked by the trusted caller.

use super::{BrowserMode, BrowserParent, HostService, Uuid, channel::BrowserChannel};
use std::{
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

const READY_TIMEOUT: Duration = Duration::from_secs(20);
// The peer may have to finish CDP startup before it can close Chrome on EOF.
const GRACE_PERIOD: Duration = Duration::from_secs(20);

type Ready = oneshot::Receiver<io::Result<String>>;

/// Dropping this handle requests EOF and leaves the supervisor to reap the peer.
#[allow(dead_code)] // No production caller in this slice.
#[must_use = "dropping the launch cancels the browser peer"]
pub(crate) struct BrowserLaunch {
    cancel: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
    #[cfg(test)]
    scratch: PathBuf,
}

#[allow(dead_code)] // Reserved for the trusted local caller; no RPC entry point.
impl BrowserLaunch {
    /// `node` and `peer` must be absolute paths from a verified local install.
    /// Readiness means the peer's scoped Detach was applied and echoed, not that
    /// the process will remain healthy. Keep the handle to retain the peer.
    pub(crate) fn start(
        host: Arc<HostService>,
        parent: BrowserParent,
        node: &Path,
        peer: &Path,
    ) -> io::Result<(Self, Ready)> {
        Self::start_with_limits(host, parent, node, peer, READY_TIMEOUT, GRACE_PERIOD)
    }

    fn start_with_limits(
        host: Arc<HostService>,
        parent: BrowserParent,
        node: &Path,
        peer: &Path,
        ready_limit: Duration,
        grace: Duration,
    ) -> io::Result<(Self, Ready)> {
        if !node.is_absolute() || !peer.is_absolute() || !fs::metadata(peer)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected verified absolute browser paths",
            ));
        }
        let scratch = Scratch::new()?;
        let mut command = Command::new(node);
        command
            .arg(peer)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &scratch.0)
            .env("TMPDIR", &scratch.0)
            .current_dir(&scratch.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);

        let (report, ready) = oneshot::channel();
        let (cancel, mut cancelled) = oneshot::channel();
        #[cfg(test)]
        let scratch_path = scratch.0.clone();
        let task = tokio::spawn(async move {
            let mut report = Some(report);
            let result = async {
                if !matches!(
                    cancelled.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ) {
                    return Err(cancelled_error());
                }
                // Authorize the current run and reserve a slot before starting Node.
                let channel = BrowserChannel::new(&host, parent, BrowserMode::Agent)?;
                let mut child = command.spawn()?;
                let stream =
                    tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
                let served = tokio::select! {
                    biased;
                    _ = &mut cancelled => Ok(()),
                    result = channel.serve(stream, Some((&mut report, ready_limit))) => result,
                };
                // The channel (and stdin) has been dropped on every branch, including
                // cancellation. Keep owning the process until it has been reaped.
                let unready = report.is_some();
                if let Some(report) = report.take() {
                    let error = served
                        .as_ref()
                        .err()
                        .map_or_else(cancelled_error, |e| io::Error::new(e.kind(), e.to_string()));
                    let _ = report.send(Err(error));
                }
                stop(&mut child, grace).await?;
                served?;
                if unready {
                    Err(cancelled_error())
                } else {
                    Ok(())
                }
            }
            .await;
            if let Some(report) = report {
                let error = result.as_ref().unwrap_err();
                let _ = report.send(Err(io::Error::new(error.kind(), error.to_string())));
            }
            let cleanup = scratch.remove();
            result.and(cleanup)
        });
        Ok((
            Self {
                cancel,
                task,
                #[cfg(test)]
                scratch: scratch_path,
            },
            ready,
        ))
    }

    /// Wait for exit, reaping and scratch cleanup. Dropping this future cancels.
    pub(crate) async fn wait(self) -> io::Result<()> {
        let result = self.task.await;
        drop(self.cancel);
        result.map_err(io::Error::other)?
    }

    /// Request graceful shutdown and wait for reaping and scratch cleanup.
    pub(crate) async fn shutdown(self) -> io::Result<()> {
        let _ = self.cancel.send(());
        self.task.await.map_err(io::Error::other)?
    }
}

fn cancelled_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "browser launch ended before ready",
    )
}

async fn stop(child: &mut Child, grace: Duration) -> io::Result<()> {
    let pid = child.id().expect("peer has not been waited on") as libc::pid_t;
    match timeout(grace, child.wait()).await {
        Ok(status) => {
            if status?.success() {
                Ok(())
            } else {
                Err(io::Error::other("browser peer exited unsuccessfully"))
            }
        }
        Err(_) => {
            // Kill Chrome too if it still belongs to the peer's process group.
            // The leader has not been reaped, so this group ID cannot be reused.
            if unsafe { libc::kill(-pid, libc::SIGKILL) } == -1 {
                // If the group no longer exists, the child may already have exited.
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    child.start_kill()?;
                }
            }
            child.wait().await?;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "browser peer did not shut down gracefully",
            ))
        }
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        let root = fs::canonicalize(std::env::temp_dir())?;
        let path = root.join(format!("ddg-browser-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(&self.0)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_service::{
        PtyEvent,
        tests::{Fixture, PARENT, fixture_catalog},
    };

    fn parent() -> BrowserParent {
        BrowserParent {
            host_id: "test".into(),
            session_id: PARENT.into(),
            run_generation: 1.try_into().unwrap(),
        }
    }

    #[tokio::test]
    async fn browser_launch_times_out_and_reaps_stuck_peer() {
        let f = Fixture::new(fixture_catalog()).await;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("peer.mjs");
        // Stand-in for a peer that never reads its input or exits on EOF.
        fs::write(&script, "echo $$ > pid\nexec /bin/sleep 60\n").unwrap();
        let (launch, ready) = BrowserLaunch::start_with_limits(
            f.host.clone(),
            parent(),
            Path::new("/bin/sh"),
            &script,
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap();
        let scratch = launch.scratch.clone();
        assert_eq!(
            ready.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        let pid: libc::pid_t = fs::read_to_string(scratch.join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), launch.wait())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        assert!(!scratch.exists());
        assert!(f.host.lock().ops.browser_children.is_empty());
    }

    #[tokio::test]
    async fn browser_launch_dropped_handle_closes_stdin() {
        let f = Fixture::new(fixture_catalog()).await;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("peer.mjs");
        fs::write(
            &script,
            "echo started > started\ncat > /dev/null\necho stopped > \"$0.stopped\"\n",
        )
        .unwrap();
        let (launch, ready) =
            BrowserLaunch::start(f.host.clone(), parent(), Path::new("/bin/sh"), &script).unwrap();
        let scratch = launch.scratch.clone();
        timeout(Duration::from_secs(5), async {
            while !scratch.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(launch);
        assert_eq!(
            ready.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        timeout(Duration::from_secs(5), async {
            while scratch.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(script.with_extension("mjs.stopped")).unwrap(),
            "stopped\n"
        );
        assert!(f.host.lock().ops.browser_children.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires verified absolute DDG_TEST_NODE and DDG_TEST_BROWSER_PEER paths and installed Chromium"]
    async fn browser_launch_real_peer_revokes_and_cleans_up() {
        let node = PathBuf::from(std::env::var_os("DDG_TEST_NODE").expect("DDG_TEST_NODE"));
        let peer = PathBuf::from(
            std::env::var_os("DDG_TEST_BROWSER_PEER").expect("DDG_TEST_BROWSER_PEER"),
        );
        let f = Fixture::new(fixture_catalog()).await;
        let (launch, ready) = BrowserLaunch::start(f.host.clone(), parent(), &node, &peer).unwrap();
        let scratch = launch.scratch.clone();
        let id = timeout(READY_TIMEOUT + Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            f.host.lock().ops.browser_children[&id].child.state(),
            super::super::BrowserChildState::Detached
        );
        assert!(fs::read_dir(&scratch).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("ddg-chrome-")
        }));
        f.event(PtyEvent::Exited {
            pty_id: 10,
            session_id: PARENT.into(),
            run_generation: 1,
            exit_code: Some(0),
            signal: None,
        })
        .await;
        timeout(GRACE_PERIOD + Duration::from_secs(5), launch.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!scratch.exists());
        assert!(f.host.lock().ops.browser_children.is_empty());
    }
}
