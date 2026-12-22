//! Native's private Node stdio multiplex. Only the bundled entry may use this path.

use super::*;
use std::{
    collections::HashMap,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
};
use tokio::{
    io::ReadBuf,
    process::{Child, ChildStdin},
    time::Instant,
};

#[cfg(test)]
mod tests;

const MAX_BOOTSTRAP: usize = 8 * 1024 * 1024;
const PREFIX: usize = 23; // 20 digits + two TABs + one opcode
const WRITE_QUEUE: usize = 64;
const MAX_LANES: usize = 128;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const READ_QUEUE: usize = 4;
static CURRENT: tokio::sync::Mutex<Current> = tokio::sync::Mutex::const_new(Current {
    pool: None,
    last: 0,
});

struct Current {
    pool: Option<Arc<Pool>>,
    last: u64,
}

struct Pool {
    state: Mutex<State>,
    abort: tokio::sync::Notify,
    finished: watch::Receiver<bool>,
}

struct State {
    writer: Option<mpsc::Sender<Write>>,
    lanes: HashMap<u64, Lane>,
    first: u64,
    last: u64,
}

struct Write {
    bytes: Vec<u8>,
    deadline: Instant,
    ack: Option<oneshot::Sender<io::Result<()>>>,
    discard_expired: bool,
}

struct Lane {
    events: mpsc::Sender<Vec<u8>>,
    closed: oneshot::Sender<io::Result<()>>,
}

pub(super) struct Input {
    pool: Arc<Pool>,
    id: u64,
}

pub(super) struct Output {
    events: mpsc::Receiver<Vec<u8>>,
    remaining: std::io::Cursor<Vec<u8>>,
}

#[derive(Debug)]
pub(super) struct LaneEnded;

impl std::fmt::Display for LaneEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bundled Browser pool lane closed")
    }
}

impl std::error::Error for LaneEnded {}

fn lost() -> io::Error {
    io::Error::other(LaneEnded)
}

#[derive(Clone, Copy, Debug)]
enum Failure {
    Process,
    Read,
    Write,
    Protocol,
}

impl Failure {
    fn error(self) -> io::Error {
        match self {
            Self::Process => io::Error::other(
                "Bundled Browser pool process stopped. Reopen Browser. [POOL_PROCESS_EXITED]",
            ),
            Self::Read => io::Error::other(
                "Could not read from the Bundled Browser pool. Reopen Browser. [POOL_READ_FAILED]",
            ),
            Self::Write => io::Error::other(
                "Could not write to the Bundled Browser pool. Reopen Browser. [POOL_WRITE_FAILED]",
            ),
            Self::Protocol => io::Error::new(
                io::ErrorKind::InvalidData,
                "Bundled Browser pool sent an invalid record. Reopen Browser. [POOL_PROTOCOL_FAILED]",
            ),
        }
    }
}

fn context_error(code: &[u8]) -> io::Error {
    let message = match code {
        b"CHROME_LAUNCH_FAILED" => {
            "Could not start Chrome. Check that Chrome or Chromium is installed and can run. [CHROME_LAUNCH_FAILED]"
        }
        b"CONTEXT_CREATE_FAILED" => {
            "Could not create a Browser context. Reopen Browser. [CONTEXT_CREATE_FAILED]"
        }
        b"CDP_ATTACH_FAILED" => {
            "Could not connect to the Chrome tab. Reopen Browser. [CDP_ATTACH_FAILED]"
        }
        b"POOL_LIMIT_EXCEEDED" => {
            "The Browser pool limit was reached. Close other Browser tabs and try again. [POOL_LIMIT_EXCEEDED]"
        }
        b"CONTROL_QUEUE_OVERFLOW" => {
            "The Browser could not keep up with commands. Reopen Browser and try again. [CONTROL_QUEUE_OVERFLOW]"
        }
        b"INVALID_BOOTSTRAP" => {
            "Browser startup settings were rejected. Reopen Browser and reselect the service if needed. [INVALID_BOOTSTRAP]"
        }
        b"INVALID_CONTROL" => {
            "The Browser rejected a command. Reopen Browser and try again. [INVALID_CONTROL]"
        }
        b"FETCH_FAILED" => {
            "Browser request handling failed. Check that the service is running, then reopen Browser. [FETCH_FAILED]"
        }
        b"CHROME_DISCONNECTED" => "Chrome disconnected. Reopen Browser. [CHROME_DISCONNECTED]",
        b"CONTEXT_FAILED" => "The Browser context failed. Reopen Browser. [CONTEXT_FAILED]",
        _ => "The Browser context failed. Reopen Browser.",
    };
    io::Error::other(message)
}

fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid Browser pool record")
}

fn record(id: u64, op: char, payload: &[u8]) -> Vec<u8> {
    let mut bytes = format!("{id}\t{op}\t").into_bytes();
    bytes.extend_from_slice(payload);
    bytes.push(b'\n');
    bytes
}

fn parse(line: &[u8]) -> io::Result<(u64, u8, &[u8])> {
    let line = line.strip_suffix(b"\n").ok_or_else(malformed)?;
    let id_end = line
        .iter()
        .take(21)
        .position(|&b| b == b'\t')
        .ok_or_else(malformed)?;
    let (id, rest) = line.split_at(id_end);
    if id.first().is_none_or(|&b| b == b'0') || !id.iter().all(u8::is_ascii_digit) {
        return Err(malformed());
    }
    let id = std::str::from_utf8(id)
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(malformed)?;
    match rest {
        [b'\t', b'D', b'\t', payload @ ..]
            if !payload.is_empty() && payload.len() < MAX_BROWSER_EVENT_LINE =>
        {
            Ok((id, b'D', payload))
        }
        [b'\t', b'C', b'\t'] => Ok((id, b'C', &[])),
        [b'\t', b'E', b'\t', code @ ..]
            if code.first().is_none_or(u8::is_ascii_uppercase)
                && code
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_') =>
        {
            Ok((id, b'E', code))
        }
        _ => Err(malformed()),
    }
}

pub(super) async fn open(
    node: &Path,
    entry: &Path,
    bootstrap: Option<&[u8]>,
) -> io::Result<(Input, Output, oneshot::Receiver<io::Result<()>>)> {
    open_in(&CURRENT, bootstrap, |id| {
        let mut command = browser_command(node, entry);
        command
            .env("DDG_BROWSER_POOL", "1")
            .env("DDG_BROWSER_EMBEDDED", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = command.spawn().map_err(|error| {
            io::Error::new(error.kind(), "Could not start the Bundled Browser pool. Check the Browser installation. [POOL_START_FAILED]")
        })?;
        Ok(Pool::spawn(child, id))
    })
    .await
}

async fn open_in(
    current: &tokio::sync::Mutex<Current>,
    bootstrap: Option<&[u8]>,
    spawn: impl Fn(u64) -> io::Result<Arc<Pool>>,
) -> io::Result<(Input, Output, oneshot::Receiver<io::Result<()>>)> {
    if bootstrap.is_some_and(|line| line.len() > MAX_BOOTSTRAP) {
        return Err(io::Error::other("Browser bootstrap exceeds 8 MiB"));
    }
    let config = serde_json::to_vec(&json!({ "remote": bootstrap.is_some() }))?;
    let mut current = current.lock().await;
    let id = current
        .last
        .checked_add(1)
        .ok_or_else(|| io::Error::other("Browser pool IDs exhausted"))?;
    loop {
        let pool = match &current.pool {
            Some(pool) => pool.clone(),
            None => {
                let pool = spawn(id)?;
                current.pool = Some(pool.clone());
                pool
            }
        };
        {
            let mut state = pool.state.lock().unwrap();
            if let Some(writer) = &state.writer {
                if state.lanes.len() >= MAX_LANES {
                    return Err(context_error(b"POOL_LIMIT_EXCEEDED"));
                }
                let mut bytes = record(id, 'O', &config);
                if let Some(bootstrap) = bootstrap {
                    bytes.extend(record(
                        id,
                        'D',
                        bootstrap.strip_suffix(b"\n").ok_or_else(malformed)?,
                    ));
                }
                writer
                    .try_send(Write {
                        bytes,
                        deadline: Instant::now() + HANDSHAKE_TIMEOUT,
                        ack: None,
                        discard_expired: false,
                    })
                    .map_err(|_| Failure::Write.error())?;
                let (events, rx) = mpsc::channel(READ_QUEUE);
                let (closed, result) = oneshot::channel();
                state.lanes.insert(id, Lane { events, closed });
                state.last = id;
                current.last = id;
                drop(state);
                return Ok((
                    Input { pool, id },
                    Output {
                        events: rx,
                        remaining: Default::default(),
                    },
                    result,
                ));
            }
        }
        // Don't overlap engines, including when a launch races the last close.
        let mut finished = pool.finished.clone();
        let _ = finished.wait_for(|&done| done).await;
        current.pool = None;
    }
}

impl Pool {
    fn spawn(mut child: Child, first: u64) -> Arc<Self> {
        let (writer, mut writes) = mpsc::channel(WRITE_QUEUE);
        let (done, finished) = watch::channel(false);
        let pool = Arc::new(Self {
            state: Mutex::new(State {
                writer: Some(writer),
                lanes: HashMap::new(),
                first,
                last: first,
            }),
            abort: Default::default(),
            finished,
        });
        let task = pool.clone();
        tokio::spawn(async move {
            let stdin = child.stdin.take().expect("piped pool stdin");
            let stdout = child.stdout.take().expect("piped pool stdout");
            let mut read = std::pin::pin!(task.read(stdout));
            let (exited, failure) = {
                let mut write = std::pin::pin!(write(stdin, &mut writes));
                tokio::select! {
                    biased;
                    _ = task.abort.notified() => (false, Some(Failure::Write)),
                    // Consume final lane results before observing process exit.
                    status = &mut read => (false, status.err()),
                    status = child.wait() => (status.is_ok(), Some(Failure::Process)),
                    status = &mut write => (false, status.err().map(|_| Failure::Write)),
                }
            }; // Dropping the writer closes stdin on failure as well.
            let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
            let drain = matches!(failure, Some(Failure::Write)) && {
                let mut state = task.state.lock().unwrap();
                state.writer = None;
                !state.lanes.is_empty()
            };
            drop(writes);
            if drain {
                // Node may close stdin first and still send final lane results on stdout.
                let _ = tokio::time::timeout_at(deadline, &mut read).await;
            }
            if let Some(failure) = failure {
                task.state.lock().unwrap().fail(failure);
            }
            if !exited
                && tokio::time::timeout_at(deadline, async {
                    tokio::select! {
                        _ = child.wait() => {},
                        _ = async {
                            let _ = read.await;
                            std::future::pending::<()>().await;
                        }, if failure.is_none() => {},
                    }
                })
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
            done.send_replace(true);
        });
        pool
    }

    async fn read(&self, stdout: impl AsyncRead + Unpin) -> Result<(), Failure> {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            if (&mut stdout)
                .take((MAX_BROWSER_EVENT_LINE + PREFIX) as u64)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|_| Failure::Read)?
                == 0
            {
                return Err(Failure::Process);
            }
            let (id, op, payload) = parse(&line).map_err(|_| Failure::Protocol)?;
            let mut state = self.state.lock().unwrap();
            if let Some(lane) = state.lanes.get(&id) {
                if op == b'D' {
                    let mut event = payload.to_vec();
                    event.push(b'\n');
                    // A blocked consumer must not backpressure sibling contexts.
                    if lane.events.try_send(event).is_err() {
                        self.close(
                            &mut state,
                            id,
                            Some(io::Error::other(
                                "Browser event delivery stalled. Reopen Browser.",
                            )),
                        );
                    }
                } else {
                    let lane = state.lanes.remove(&id).unwrap();
                    let _ = lane.closed.send(if op == b'C' {
                        Ok(())
                    } else {
                        Err(context_error(payload))
                    });
                    state.stop_if_idle();
                }
            } else if id < state.first || id > state.last {
                return Err(Failure::Protocol);
            } // A late record for an already retired ID cannot reach a new lane.
        }
    }

    fn close(&self, state: &mut State, id: u64, error: Option<io::Error>) {
        if let Some(lane) = state.lanes.remove(&id) {
            if let Some(error) = error {
                let _ = lane.closed.send(Err(error));
            }
            let close = Write {
                bytes: record(id, 'C', &[]),
                deadline: Instant::now() + HANDSHAKE_TIMEOUT,
                ack: None,
                discard_expired: false,
            };
            if state
                .writer
                .as_ref()
                .is_some_and(|writer| writer.try_send(close).is_err())
            {
                // A close must not be lost behind ordinary traffic.
                state.writer = None;
                self.abort.notify_one();
            }
            state.stop_if_idle();
        }
    }
}

impl State {
    fn fail(&mut self, failure: Failure) {
        self.writer = None;
        for (_, lane) in self.lanes.drain() {
            let _ = lane.closed.send(Err(failure.error()));
        }
    }

    fn stop_if_idle(&mut self) {
        if self.lanes.is_empty() {
            self.writer = None; // Writer drains queued closes, then delivers EOF.
        }
    }
}

async fn write(mut stdin: ChildStdin, writes: &mut mpsc::Receiver<Write>) -> io::Result<()> {
    while let Some(Write {
        bytes,
        deadline,
        ack,
        discard_expired,
    }) = writes.recv().await
    {
        if ack.as_ref().is_some_and(oneshot::Sender::is_closed) {
            continue; // Command canceled before its first byte was sent.
        }
        if Instant::now() >= deadline {
            let expired = || io::Error::new(io::ErrorKind::TimedOut, "Browser pool write expired");
            let Some(ack) = ack else {
                return Err(expired());
            };
            let _ = ack.send(if discard_expired {
                Ok(())
            } else {
                Err(expired())
            });
            continue;
        }
        // An error after a partial envelope invalidates the entire pipe.
        let mut write = std::pin::pin!(stdin.write_all(&bytes));
        let guarded = std::future::poll_fn(|cx| {
            if Instant::now() >= deadline {
                Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
            } else {
                write.as_mut().poll(cx)
            }
        });
        tokio::time::timeout_at(deadline, guarded).await??;
        if let Some(ack) = ack {
            let _ = ack.send(Ok(()));
        }
    }
    drop(stdin);
    Ok(())
}

impl Input {
    pub(super) async fn finish(self) {
        let last = {
            let mut state = self.pool.state.lock().unwrap();
            self.pool.close(&mut state, self.id, None);
            state.lanes.is_empty()
        };
        if last {
            // Native's quit drain waits on the last launch until Node has cleaned up.
            let mut finished = self.pool.finished.clone();
            let _ = finished.wait_for(|&done| done).await;
        }
    }

    pub(super) async fn send(&mut self, line: &[u8], expiry: Option<Instant>) -> io::Result<()> {
        if expiry.is_some_and(|expiry| Instant::now() >= expiry) {
            return Ok(());
        }
        let payload = line.strip_suffix(b"\n").ok_or_else(malformed)?;
        let (tx, rx) = oneshot::channel();
        let deadline = expiry.unwrap_or_else(|| Instant::now() + HANDSHAKE_TIMEOUT);
        {
            let state = self.pool.state.lock().unwrap();
            if !state.lanes.contains_key(&self.id) {
                return Err(lost());
            }
            state
                .writer
                .as_ref()
                .ok_or_else(lost)?
                .try_send(Write {
                    bytes: record(self.id, 'D', payload),
                    deadline,
                    ack: Some(tx),
                    discard_expired: expiry.is_some(),
                })
                .map_err(|error| match error {
                    mpsc::error::TrySendError::Full(_) => Failure::Write.error(),
                    mpsc::error::TrySendError::Closed(_) => lost(),
                })?;
        }
        rx.await.map_err(|_| lost())?
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.pool
            .close(&mut self.pool.state.lock().unwrap(), self.id, None);
    }
}

impl AsyncRead for Output {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.remaining.position() as usize == self.remaining.get_ref().len() {
            let Some(event) = std::task::ready!(self.events.poll_recv(cx)) else {
                return Poll::Ready(Ok(()));
            };
            self.remaining = std::io::Cursor::new(event);
        }
        let start = self.remaining.position() as usize;
        let count = buf.remaining().min(self.remaining.get_ref().len() - start);
        buf.put_slice(&self.remaining.get_ref()[start..start + count]);
        self.remaining.set_position((start + count) as u64);
        Poll::Ready(Ok(()))
    }
}
