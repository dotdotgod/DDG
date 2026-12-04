// Each integration binary uses a different subset of the shared isolated harness.
#![allow(dead_code)]

use ddg_agents_proto::frame::{CONTROL_CHANNEL, Frame, FrameKind, read_frame, write_frame};
use ddg_agents_proto::holder as hp;
use ddg_agents_proto::host::{CatalogSubscribeResult, RoomCreateResult, SessionCreateResult};
use ddg_agents_proto::rpc::{Request, Response, RpcError};
use ddg_agents_proto::terminal::{HelloParams, PROTOCOL_VERSION};
use ddg_agents_vt::Vt;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN_MARKERS: &str = r#"printf 'TOKEN:%s\nSECRET:%s\nROOM:%s\n' "${DDG_SESSION_TOKEN%.*}" "${DDG_SESSION_TOKEN##*.}" "$DDG_ROOM_ID"; "#;

pub struct HostSandbox {
    pub root: PathBuf,
    pub state: PathBuf,
    pub run: PathBuf,
    pub config: PathBuf,
    pub space: PathBuf,
    host: Option<Child>,
    core: Option<Child>,
    phase: &'static str,
}

impl HostSandbox {
    pub fn new(name: &'static str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Keep the socket path under sockaddr_un's limit even in the workspace TMPDIR.
        let root = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("h{:x}.{n:x}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => break path,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("could not create fixture directory: {err}"),
            }
        };
        // Hook installation opens each ancestor with O_NOFOLLOW (macOS /tmp is a link).
        let root = root.canonicalize().unwrap();
        let state = root.join("st");
        let run = root.join("rn");
        let config = root.join("cfg");
        let space = root.join("my-space");
        for path in [&state, &run, &config, &space] {
            std::fs::create_dir_all(path).unwrap();
        }
        Self {
            root,
            state,
            run,
            config,
            space,
            host: None,
            core: None,
            phase: name,
        }
    }

    pub fn set_phase(&mut self, phase: &'static str) {
        self.phase = phase;
    }

    fn host_bin() -> &'static str {
        env!("CARGO_BIN_EXE_ddg-host")
    }

    fn term_bin() -> PathBuf {
        Path::new(Self::host_bin())
            .parent()
            .unwrap()
            .join("ddg-terminal-server")
    }

    pub fn configure(&self, command: &mut Command) {
        command
            .env("DDG_STATE_DIR", &self.state)
            .env("DDG_RUN_DIR", &self.run)
            .env("DDG_CONFIG_DIR", &self.config)
            .env("DDG_DISABLE_LOGIN_PATH_IMPORT", "1")
            .env_remove("DDG_HUB_ENABLED")
            .env_remove("DDG_SESSION_TOKEN")
            .env("DDG_PLUGINS_DIR", self.root.join("plugins"))
            .env("DDG_TERMINAL_SERVER_BIN", Self::term_bin())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }

    pub fn start_host(&mut self) {
        self.start_host_with(|_| {});
    }

    pub fn start_hub(&mut self) {
        self.start_host_with(|command| { command.env("DDG_HUB_ENABLED", "1"); });
    }

    pub fn start_host_with(&mut self, configure: impl FnOnce(&mut Command)) {
        let mut command = Command::new(Self::host_bin());
        self.configure(command.arg("serve"));
        configure(&mut command);
        self.host = Some(spawn_daemon(&mut command, self.phase, "host.sock", &self.root));
        wait_for_socket(self.phase, &self.run.join("host.sock"), self.host.as_mut().unwrap(), &self.root);
    }

    pub fn start_core(&mut self) {
        let mut command = Command::new(Self::term_bin());
        self.configure(command.arg("core"));
        self.core = Some(spawn_daemon(&mut command, self.phase, "terminal.sock", &self.root));
        wait_for_socket(self.phase, &self.run.join("terminal.sock"), self.core.as_mut().unwrap(), &self.root);
    }

    pub fn wait_core_exit(&mut self) {
        assert!(self.core.take().unwrap().wait().unwrap().success());
    }

    pub fn crash_core(&mut self) {
        let mut core = self.core.take().unwrap();
        core.kill().unwrap();
        core.wait().unwrap();
    }

    pub fn stop_host(&mut self) {
        stop(self.phase, "host.sock", &mut self.host, &self.root);
        stop_replacement(self.phase, &self.run.join("host.sock"));
    }

    pub fn stop_host_and_terminal(&mut self) {
        self.stop_host();
        stop(self.phase, "terminal.sock", &mut self.core, &self.root);
        stop_replacement(self.phase, &self.run.join("terminal.sock"));
        if let Ok(mut holder) = UnixStream::connect(self.run.join("holder.sock")) {
            holder
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let _ = holder.write_all(&hp::encode_json(
                hp::HELLO,
                0,
                &hp::HolderHello {
                    version: hp::HOLDER_PROTO_VERSION,
                },
            ));
            let _ = holder.write_all(&hp::encode_json(
                hp::GOODBYE,
                0,
                &hp::HolderGoodbye::Shutdown,
            ));
            while let Ok(Some((kind, _, _))) = hp::read_frame(&mut holder) {
                if kind == hp::BYE {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(80));
        for name in [
            "host.sock",
            "terminal.sock",
            "holder.sock",
            "host-admin.sock",
            "terminal-admin.sock",
        ] {
            let _ = std::fs::remove_file(self.run.join(name));
        }
    }

    pub fn bridge(&self) -> HostClient {
        let mut command = Command::new(Self::host_bin());
        self.configure(command.arg("connect"));
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let writer = child.stdin.take().unwrap();
        let reader = child.stdout.take().unwrap();
        HostClient::new(Box::new(writer), Box::new(reader), Some(child))
    }

    pub fn connect(&self) -> HostClient {
        HostClient::socket(&self.run.join("host.sock"))
    }
    pub fn terminal(&self) -> HostClient {
        HostClient::socket(&self.run.join("terminal.sock"))
    }

    pub fn get_token(&self, id: &str) -> (String, String) {
        let mut term = self.terminal();
        eventually(|| {
            let result = term
                .call::<Value>(
                    "session.read_screen",
                    json!({"session_id": id, "lines": 24, "max_bytes": 8192}),
                )
                .ok()?;
            let plain = result["text"].as_str()?;
            let prefix = plain
                .lines()
                .find_map(|line| line.trim().strip_prefix("TOKEN:"))?;
            let secret = plain
                .lines()
                .find_map(|line| line.trim().strip_prefix("SECRET:"))?;
            let room = plain
                .lines()
                .find_map(|line| line.trim().strip_prefix("ROOM:"))?;
            (secret.len() == 64 && !room.is_empty())
                .then(|| (format!("{prefix}.{secret}"), room.to_owned()))
        })
    }
}

impl Drop for HostSandbox {
    fn drop(&mut self) {
        self.stop_host_and_terminal();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const WAIT: Duration = Duration::from_secs(6);
const POLL: Duration = Duration::from_millis(20);

fn spawn_daemon(command: &mut Command, phase: &str, socket: &str, root: &Path) -> Child {
    let file = File::create(root.join(format!("{socket}.stderr"))).unwrap();
    command.stderr(file).spawn().unwrap_or_else(|err| {
        panic!("{phase}: start {socket}: spawn failed ({:?})", err.kind())
    })
}

fn stderr_tail(root: &Path, socket: &str) -> String {
    const TAIL_BYTES: u64 = 2048;
    let read_tail = || -> io::Result<Vec<u8>> {
        let mut file = File::open(root.join(format!("{socket}.stderr")))?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
        let mut tail = Vec::new();
        file.take(TAIL_BYTES).read_to_end(&mut tail)?;
        Ok(tail)
    };
    let Ok(tail) = read_tail() else {
        return "stderr tail unavailable".into();
    };
    // Never copy arbitrary child output. Report only fixed diagnostic classes.
    let text = String::from_utf8_lossy(&tail);
    let hints: Vec<_> = [
        "Address already in use", "Permission denied", "No such file or directory",
        "Resource temporarily unavailable", "Connection refused", "panicked at",
        "already listens at", "timed out waiting for holder socket",
        "holder closed before WELCOME", "incompatible Holder protocol",
        "ddg-terminal-server did not listen within 5s",
    ]
    .into_iter()
    .filter(|hint| text.contains(hint))
    .collect();
    format!("stderr tail: {} bytes, hints={hints:?} (raw text withheld)", tail.len())
}

fn stop_failure(message: String) {
    if std::thread::panicking() {
        eprintln!("{message}");
    } else {
        panic!("{message}");
    }
}

fn stop(phase: &str, socket: &str, proc: &mut Option<Child>, root: &Path) {
    let Some(child) = proc.as_mut() else { return };
    let started = Instant::now();
    if matches!(child.try_wait(), Ok(None)) {
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    }
    loop {
        let reason = match child.try_wait() {
            Ok(Some(_)) => { proc.take(); return; }
            Ok(None) if started.elapsed() < WAIT => {
                std::thread::sleep(POLL);
                continue;
            }
            Ok(None) => "child still running after SIGTERM".into(),
            Err(err) => format!("child status unavailable ({:?})", err.kind()),
        };
        let _ = child.kill();
        stop_failure(format!("{phase}: stop {socket} after {:?}: {reason}; {}", started.elapsed(), stderr_tail(root, socket)));
        return;
    }
}

fn stop_replacement(phase: &str, path: &Path) {
    if let Ok(stream) = UnixStream::connect(path)
        && let Ok(peer) = ddg_agents_os::ipc::peer_credentials(&stream)
        && peer.uid == unsafe { libc::geteuid() }
        && let Some(pid) = peer.pid.filter(|pid| *pid > 1)
    {
        let started = Instant::now();
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        let signal_error = (rc != 0).then(io::Error::last_os_error);
        loop {
            let last = match UnixStream::connect(path) {
                Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => return,
                Err(err) => format!("connect: {err}"),
                Ok(current) => match ddg_agents_os::ipc::peer_credentials(&current) {
                    Ok(current) if current == peer => "same peer still listening".into(),
                    Ok(_) => "different peer now listening".into(),
                    Err(err) => format!("peer credentials: {err}"),
                },
            };
            if started.elapsed() >= WAIT {
                stop_failure(format!("{phase}: stop replacement {:?} pid={pid} after {:?}: {last}; SIGTERM error={signal_error:?}", path.file_name().unwrap(), started.elapsed()));
                return;
            }
            std::thread::sleep(POLL);
        }
    }
}

pub fn plain_rpc(path: &Path, method: &str, params: Value) -> Response {
    let mut stream = UnixStream::connect(path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(16)))
        .unwrap();
    writeln!(stream, "{}", json!(Request::new(1, method, params))).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn wait_for_socket(phase: &str, path: &Path, child: &mut Child, root: &Path) {
    let socket = path.file_name().unwrap().to_str().unwrap();
    let started = Instant::now();
    let hello = Request::new(1, "hello", json!(HelloParams {
        protocol_version: PROTOCOL_VERSION,
        framed: false,
        client_id: Some("host-test-ready".into()),
    }));
    let mut last = "socket probe not attempted".into();
    loop {
        let status = child.try_wait();
        let elapsed = started.elapsed();
        if !matches!(status, Ok(None)) || elapsed >= WAIT {
            panic!("{phase}: start {socket} after {elapsed:?}: child={status:?}; last probe={last}; {}", stderr_tail(root, socket));
        }
        let probe = || -> io::Result<bool> {
            let mut stream = UnixStream::connect(path)?;
            let timeout = (WAIT - elapsed).min(Duration::from_millis(100));
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            writeln!(stream, "{}", json!(hello))?;
            let mut line = String::new();
            BufReader::new(stream).take(8192).read_line(&mut line)?;
            Ok(serde_json::from_str::<Response>(&line).is_ok_and(|reply| {
                reply.id == 1 && reply.error.is_none()
                    && reply.result.is_some_and(|r| r["protocol_version"] == PROTOCOL_VERSION)
            }))
        };
        last = match probe() {
            Ok(true) => return,
            Ok(false) => "no valid hello reply".into(),
            Err(err) => err.to_string(),
        };
        std::thread::sleep(POLL);
    }
}

#[track_caller]
pub fn eventually<T>(mut check: impl FnMut() -> Option<T>) -> T {
    eventually_with(|| check().ok_or(()), |_| "condition")
}

#[track_caller]
pub fn eventually_with<T, E, D: std::fmt::Display>(
    mut check: impl FnMut() -> Result<T, E>,
    describe: impl FnOnce(E) -> D,
) -> T {
    let started = Instant::now();
    loop {
        match check() {
            Ok(result) => return result,
            Err(last) if started.elapsed() >= WAIT => {
                panic!("timed out after {:?}: {}", started.elapsed(), describe(last));
            }
            Err(_) => std::thread::sleep(POLL),
        }
    }
}

pub struct HostClient {
    child: Option<Child>,
    writer: Box<dyn Write>,
    reader: BufReader<Box<dyn Read>>,
    next_id: u64,
    pending: VecDeque<Frame>,
    pub hello: Value,
}

impl HostClient {
    fn new(mut writer: Box<dyn Write>, reader: Box<dyn Read>, child: Option<Child>) -> Self {
        let mut reader = BufReader::new(reader);
        let req = Request::new(
            1,
            "hello",
            json!(HelloParams {
                protocol_version: PROTOCOL_VERSION,
                framed: true,
                client_id: Some("host-test".into())
            }),
        );
        writeln!(writer, "{}", json!(req)).unwrap();
        writer.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let r: Response = serde_json::from_str(&line).unwrap();
        assert!(r.error.is_none());
        let hello = r.result.unwrap();
        assert_eq!(hello["protocol_version"], PROTOCOL_VERSION);
        Self {
            child,
            writer,
            reader,
            next_id: 2,
            pending: VecDeque::new(),
            hello,
        }
    }

    fn socket(path: &Path) -> Self {
        let reader = UnixStream::connect(path).unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        let writer = reader.try_clone().unwrap();
        Self::new(Box::new(writer), Box::new(reader), None)
    }

    pub fn call<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = Request::new(id, method, params);
        self.send(Frame::data(
            CONTROL_CHANNEL,
            serde_json::to_vec(&req).unwrap(),
        ));
        let frame =
            self.read_where(|frame| control_note(frame).is_some_and(|value| value["id"] == id));
        let resp: Response = serde_json::from_slice(&frame.payload).unwrap();
        match resp.error {
            Some(err) => Err(err),
            None => Ok(serde_json::from_value(resp.result.unwrap()).unwrap()),
        }
    }

    pub fn send(&mut self, frame: Frame) {
        write_frame(&mut self.writer, &frame).unwrap();
        self.writer.flush().unwrap();
    }

    pub fn read_where(&mut self, mut check: impl FnMut(&Frame) -> bool) -> Frame {
        if let Some(i) = self.pending.iter().position(&mut check) {
            return self.pending.remove(i).unwrap();
        }
        loop {
            let frame = read_frame(&mut self.reader)
                .unwrap()
                .expect("unexpected socket EOF");
            if check(&frame) {
                return frame;
            }
            self.pending.push_back(frame);
        }
    }

    pub fn send_input(&mut self, channel: u32, bytes: &[u8]) {
        self.send(Frame::data(channel, bytes.to_vec()));
    }

    pub fn read_until(&mut self, channel: u32, vt: &mut Vt, needle: &str) {
        while !vt.plain_text().contains(needle) {
            let frame = self.read_where(|f| f.channel == channel && f.kind == FrameKind::Data);
            vt.write(&frame.payload);
            self.send(Frame::credit(channel, frame.payload.len() as u32));
        }
    }

    pub fn catalog(&mut self) -> CatalogSubscribeResult {
        self.call("host.catalog_subscribe", json!({})).unwrap()
    }

    pub fn visible(&mut self) -> RoomCreateResult {
        self.call(
            "host.room_create",
            json!({"cols":80, "rows":24, "executor": executor("exec cat")}),
        )
        .unwrap()
    }

    pub fn hidden(&mut self, token: &str, script: &str) -> SessionCreateResult {
        self.call(
            "host.session_create",
            json!({"session_token": token, "executor": executor(script)}),
        )
        .unwrap()
    }
}

impl Drop for HostClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn control_note(frame: &Frame) -> Option<Value> {
    (frame.channel == CONTROL_CHANNEL && frame.kind == FrameKind::Data)
        .then(|| serde_json::from_slice(&frame.payload).unwrap())
}

pub fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

pub fn git_repo(path: &Path) {
    std::fs::create_dir(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    git(
        path,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "initial",
        ],
    );
}

pub fn executor(script: &str) -> Value {
    json!({"kind": "command", "argv": ["/bin/sh", "-c", format!("{TOKEN_MARKERS}{script}")]})
}

pub fn code(error: RpcError) -> String {
    match &error.data.code {
        Some(code) => code.clone(),
        None => panic!("RPC error has no string code: {error:?}"),
    }
}
