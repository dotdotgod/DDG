#![cfg(unix)]

use ddg_agents_proto::{
    holder,
    id::encode_base64,
    rpc::{Request, Response},
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const DDG: &str = env!("CARGO_BIN_EXE_ddg");

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
    host: Option<Process>,
    core: Option<Process>,
}

impl Sandbox {
    fn new() -> Self {
        // Keep the socket suffix short under the caller's TMPDIR (macOS sun_path: 104 bytes).
        let dir = tempfile::Builder::new().prefix("d").tempdir().unwrap();
        Self {
            root: dir.path().to_path_buf(),
            _dir: dir,
            host: None,
            core: None,
        }
    }

    fn start() -> Self {
        let mut sandbox = Self::new();
        sandbox.start_daemons(None);
        sandbox
    }

    fn start_daemons(&mut self, holder_path: Option<&Path>) {
        let mut core = self.command(sibling("ddg-terminal-server"));
        let mut host = self.command(sibling("ddg-agents-host"));
        if let Some(path) = holder_path {
            core.env("PATH", path);
            host.env("PATH", &self.root);
        }
        self.core = Some(Process(core.arg("core").spawn().unwrap()));
        eventually(|| UnixStream::connect(self.root.join("r/terminal.sock")).ok());
        self.host = Some(Process(host.arg("serve").spawn().unwrap()));
        eventually(|| UnixStream::connect(self.root.join("r/host.sock")).ok());
    }

    fn command(&self, bin: impl AsRef<Path>) -> Command {
        let mut cmd = Command::new(bin.as_ref());
        cmd.env("DDG_STATE_DIR", self.root.join("state"))
            .env("DDG_RUN_DIR", self.root.join("r"))
            .env("DDG_CONFIG_DIR", self.root.join("config"))
            .env("DDG_PLUGINS_DIR", self.root.join("plugins"))
            .env("DDG_TERMINAL_SERVER_BIN", sibling("ddg-terminal-server"))
            .env("DDG_AGENTS_HOST_BIN", sibling("ddg-agents-host"))
            .env("HOME", &self.root)
            .env("SHELL", "/bin/sh")
            .env_remove("DDG_HUB_ENABLED")
            .env_remove("DDG_SESSION_TOKEN")
            .env_remove("DDG_HOST_SOCK")
            .stdin(Stdio::null());
        cmd
    }

    fn cli(&self, argv: &[&str]) -> Output {
        self.command(DDG).args(argv).output().unwrap()
    }

    fn checked(&self, argv: &[&str]) -> String {
        let out = self.cli(argv);
        assert!(
            out.status.success(),
            "{argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, argv: &[&str]) -> Value {
        let mut cmd = argv.to_vec();
        let before = cmd.iter().position(|arg| *arg == "--").unwrap_or(cmd.len());
        cmd.insert(before, "--json");
        serde_json::from_str(&self.checked(&cmd)).unwrap()
    }

    fn background(&self, script: &str, args: &[&str]) -> Value {
        let mut argv = vec![
            "session",
            "create",
            "--background",
            "--",
            "/bin/sh",
            "-c",
            script,
            "ddg-test",
        ];
        argv.extend(args);
        self.json(&argv)
    }

    fn start_cli(&self, argv: &[&str]) -> Process {
        Process(
            self.command(DDG)
                .args(argv)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn error(&self, argv: &[&str], code: &str) -> String {
        let mut cmd = argv.to_vec();
        cmd.insert(0, "--json");
        let out = self.cli(&cmd);
        assert!(!out.status.success(), "{cmd:?}");
        assert!(out.stdout.is_empty());
        let value: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(value["error"]["code"], code, "{cmd:?}: {value}");
        value["error"]["message"].as_str().unwrap().into()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        drop(self.host.take());
        drop(self.core.take());
        if let Ok(mut socket) = UnixStream::connect(self.root.join("r/holder.sock")) {
            let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = socket.write_all(&holder::encode_json(
                holder::HELLO,
                0,
                &holder::HolderHello {
                    version: holder::HOLDER_PROTO_VERSION,
                },
            ));
            let _ = socket.write_all(&holder::encode_json(
                holder::GOODBYE,
                0,
                &holder::HolderGoodbye::Shutdown,
            ));
            while let Ok(Some((kind, _, _))) = holder::read_frame(&mut socket) {
                if kind == holder::BYE {
                    break;
                }
            }
        }
    }
}

fn sibling(name: &str) -> PathBuf {
    let path = Path::new(DDG).with_file_name(name);
    assert!(
        path.is_file(),
        "{} not built; run cargo test --workspace",
        path.display()
    );
    path
}

fn eventually<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(result) = check() {
            return result;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for test condition"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn finish(mut process: Process) -> Output {
    let status = eventually(|| process.0.try_wait().unwrap());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    process
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    process
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    Output {
        status,
        stdout,
        stderr,
    }
}

fn termios(slave: &File) -> libc::termios {
    let mut attributes = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut attributes) },
        0
    );
    attributes
}

fn attach_and_detach(sb: &Sandbox, id: &str) {
    let (mut master, mut slave) = (-1, -1);
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        assert_eq!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    let before = termios(&slave);
    let flags = unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_GETFL) };
    assert_ne!(before.c_lflag & libc::ICANON, 0);
    let mut child = Process(
        sb.command(DDG)
            .args(["session", "attach", id, "--json"])
            .stdin(slave.try_clone().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    eventually(|| (termios(&slave).c_lflag & libc::ICANON == 0).then_some(()));
    let mut stdout = child.0.stdout.take().unwrap();
    let mut poll = libc::pollfd {
        fd: stdout.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 6000) }, 1);
    master.write_all(b"ATTACH_INPUT\r\x1d").unwrap();
    let status = eventually(|| child.0.try_wait().unwrap());
    assert!(status.success());
    let mut stream = String::new();
    stdout.read_to_string(&mut stream).unwrap();
    let frame: Value = serde_json::from_str(stream.lines().next().unwrap()).unwrap();
    assert_eq!(frame["session_id"], id);
    assert!(!frame["data_b64"].as_str().unwrap().is_empty());
    let after = termios(&slave);
    // BSD may set the kernel-owned PENDIN bit when canonical mode is restored.
    let user_flags = |t: libc::termios| (t.c_iflag, t.c_oflag, t.c_lflag & !libc::PENDIN, t.c_cc);
    assert_eq!(user_flags(after), user_flags(before));
    assert_eq!(
        unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_GETFL) },
        flags
    );
}

#[test]
fn skill_prints_and_installs_without_host_or_config() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let sb = Sandbox::new();
    let skill = include_str!("../src/SKILL.md");
    let version = env!("CARGO_PKG_VERSION");
    for flag in ["--skill", "--skills", "skill"] {
        assert_eq!(sb.checked(&[flag]), skill);
    }
    assert_eq!(
        serde_json::from_str::<Value>(&sb.checked(&["--skill", "--json"]))?,
        json!({"skill": skill, "version": version})
    );
    assert!(
        !sb.error(&["--token=secret", "--skill"], "invalid_params")
            .contains("secret")
    );

    let dir = sb.root.join("custom/agent skill");
    let path = dir.join("SKILL.md");
    let args = ["skill", "install", "--dir", dir.to_str().unwrap()];
    assert_eq!(sb.checked(&args), format!("installed {}\n", path.display()));
    assert_eq!(fs::read_to_string(&path)?, skill);

    fs::write(&path, "old skill")?;
    let mut old = File::open(&path)?;
    assert_eq!(
        sb.json(&args),
        json!({"path": path, "bytes": skill.len(), "version": version})
    );
    assert_eq!(fs::read_to_string(&path)?, skill);
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o644);
    assert_eq!(fs::read_dir(&dir)?.count(), 1);
    let mut replaced = String::new();
    old.read_to_string(&mut replaced)?;
    assert_eq!(
        replaced, "old skill",
        "install should replace, not truncate"
    );
    sb.checked(&["skill", "install"]);
    assert_eq!(
        fs::read_to_string(sb.root.join(".agents/skills/ddg/SKILL.md"))?,
        skill
    );
    assert!(!sb.root.join("config").exists());
    assert!(!sb.root.join("r").exists());
    Ok(())
}

#[test]
fn preset_workflow_uses_holder_path_without_running_candidates() -> io::Result<()> {
    let mut sb = Sandbox::new();
    let bins = sb.root.join("bin");
    let executions = sb.root.join("preset-executions");
    let agents = sb.root.join("config/agents.json");
    fs::create_dir_all(&bins)?;
    for name in ["pi", "codex"] {
        let bin = bins.join(name);
        fs::write(
            &bin,
            "#!/bin/sh\nprintf '%s\\n' \"${0##*/}\" >> \"$HOME/preset-executions\"\n",
        )?;
        fs::set_permissions(bin, fs::Permissions::from_mode(0o700))?;
    }

    let offline = sb.json(&["agent", "presets", "--no-detect"]);
    assert_eq!(offline["detection_supported"], false);
    let rows = offline["presets"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row["status"] == "unknown"));
    assert!(!agents.exists());
    assert!(!sb.root.join("r").exists());

    sb.start_daemons(Some(&bins));
    let detected = sb.json(&["agent", "presets", "--host", "local"]);
    assert_eq!(detected["host_id"], "local");
    assert_eq!(detected["detection_supported"], true);
    let rows = detected["presets"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    for (row, (id, status)) in rows.iter().zip([
        ("pi", "found"),
        ("antigravity", "not_found"),
        ("codex", "found"),
        ("opencode", "not_found"),
        ("claude-code", "not_found"),
    ]) {
        assert_eq!(row["id"], id);
        assert_eq!(row["status"], status, "{id}");
        assert_eq!(row["registered"], false);
    }
    assert!(!agents.exists());
    assert_eq!(
        sb.json(&["agent", "add", "--preset", "pi", "--label", "My Pi"])["id"],
        "pi"
    );
    assert_eq!(
        sb.json(&["agent", "add", "--detected"]),
        json!({"host_id": "local", "added": ["codex"], "skipped": ["pi"], "unknown": []})
    );
    let saved = fs::read(&agents)?;
    assert_eq!(sb.json(&["agent", "add", "--detected"])["added"], json!([]));
    assert_eq!(fs::read(&agents)?, saved);
    assert_eq!(
        sb.json(&["agent", "ls"]),
        json!({"default_agent_id": null, "agents": [
            {"id": "pi", "label": "My Pi", "default": false},
            {"id": "codex", "label": "Codex", "default": false}
        ]})
    );
    assert_eq!(
        sb.json(&["session", "ls", "--include-hidden"])["sessions"],
        json!([])
    );
    assert!(!executions.exists());

    let run = sb.json(&["run", "pi", "--bg"]);
    let id = run["session_id"].as_str().unwrap();
    let outcome = sb.json(&["session", "wait", id, "--timeout", "5"]);
    assert_eq!(outcome["reason"], "exited");
    assert_eq!(outcome["exit_code"], 0);
    assert_eq!(fs::read_to_string(executions)?, "pi\n");
    assert_eq!(fs::read(agents)?, saved);
    Ok(())
}

fn git(sb: &Sandbox, dir: &Path, args: &[&str]) {
    let out = sb
        .command("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn legacy_host_refuses_worktree_commands_without_fallback() {
    let sb = Sandbox::new();
    let socket = sb.root.join("h.sock");
    let listener = ddg_agents_os::ipc::LocalListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = sb.root.join("hosts.json");
    fs::write(&config, json!({
        "schema_version": 1,
        "default_host_id": "local",
        "hosts": [
            { "id": "local", "label": "Legacy", "transport": { "kind": "local", "sock_path": socket } }
        ]
    }).to_string()).unwrap();
    for command in [
        &["worktree", "ls", "room"][..],
        &[
            "session",
            "create",
            "--room",
            "room",
            "--repo",
            "repo",
            "--worktree",
            "/tree",
        ][..],
    ] {
        let mut argv = vec![
            "--json",
            "--config",
            config.to_str().unwrap(),
            "-H",
            "local",
        ];
        argv.extend(command);
        let process = sb.start_cli(&argv);
        let stream = eventually(|| listener.accept().ok()).0;
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut peer = BufReader::new(stream);
        let mut hello = String::new();
        peer.read_line(&mut hello).unwrap();
        let req: Request = serde_json::from_str(&hello).unwrap();
        assert_eq!(req.method, "hello");
        writeln!(
            peer.get_mut(),
            "{}",
            json!(Response::ok(
                req.id,
                json!({
                    "protocol_version": 1, "host_id": "legacy", "conn_id": 1, "boot_generation": 1,
                    "features": []
                })
            ))
        )
        .unwrap();
        let output = finish(process);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "host_update_required");
    }
}

#[test]
fn operator_repo_worktree_workflow_uses_real_git_and_daemons() {
    let sb = Sandbox::start();
    let root = sb.root.canonicalize().unwrap();
    let api = root.join("api");
    let web = root.join("web");
    for repo in [&api, &web] {
        fs::create_dir(repo).unwrap();
        git(&sb, repo, &["init", "-b", "main"]);
        git(
            &sb,
            repo,
            &[
                "-c",
                "user.name=DDG Test",
                "-c",
                "user.email=ddg-test@example.test",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
    }
    let external = root.join("external tree");
    let external_path = external.to_str().unwrap();
    git(
        &sb,
        &api,
        &["worktree", "add", "--detach", "--", external_path, "HEAD"],
    );

    let room = sb.json(&["room", "create", "--name", "worktree room"]);
    let room = room["room"]["id"].as_str().unwrap();
    let a = sb.json(&[
        "repo",
        "attach",
        room,
        api.to_str().unwrap(),
        "--label",
        "Backend",
        "-H",
        "local",
    ]);
    let b = sb.json(&["repo", "attach", room, web.to_str().unwrap()]);
    let a_id = a["repo"]["id"].as_str().unwrap();
    let b_id = b["repo"]["id"].as_str().unwrap();
    assert_ne!(a_id, b_id);
    assert_eq!(a["repo"]["label"], "Backend");

    let listing = sb.json(&["worktree", "ls", room, "-H", "local"]);
    assert_eq!(listing["repos"].as_array().unwrap().len(), 2);
    for (id, repo) in [(a_id, &api), (b_id, &web)] {
        let listed = listing["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["repo_id"] == id)
            .unwrap();
        assert!(
            listed["status"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["path"] == repo.to_str().unwrap()
                    && item["branch"].as_str().unwrap().ends_with("main")
                    && item["is_main"] == true)
        );
    }
    let filtered = sb.json(&["worktree", "ls", room, "--repo", a_id]);
    assert_eq!(filtered["repos"].as_array().unwrap().len(), 1);
    assert!(
        filtered["repos"][0]["status"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["path"] == external_path && item["detached"] == true)
    );

    let agent_cwd = web.to_str().unwrap();
    sb.json(&[
        "agent",
        "add",
        "worktree-agent",
        "--cwd",
        agent_cwd,
        "--",
        "/bin/sh",
        "-c",
        "printf 'ACTUAL:%s\\n' \"$PWD\"; exec cat",
    ]);
    let scoped = |path, explicit_cwd| {
        let mut args = vec![
            "session",
            "create",
            "--room",
            room,
            "--repo",
            a_id,
            "--worktree",
            path,
            "--agent",
            "worktree-agent",
            "-H",
            "local",
        ];
        if let Some(cwd) = explicit_cwd {
            args.extend(["--cwd", cwd]);
        }
        sb.json(&args)
    };
    let tab = scoped(external_path, None);
    assert_eq!(tab["tab"]["space_cwd"], external_path);
    assert_eq!(
        tab["tab"]["worktree_scope"],
        json!({"repo_id": a_id, "worktree_path": external_path})
    );
    let tab_id = tab["tab"]["id"].as_str().unwrap();
    eventually(|| {
        sb.checked(&["session", "read", tab_id])
            .contains(&format!("ACTUAL:{external_path}"))
            .then_some(())
    });
    let unscoped = sb.json(&[
        "session",
        "create",
        "--room",
        room,
        "--agent",
        "worktree-agent",
    ]);
    assert!(unscoped["tab"]["worktree_scope"].is_null());
    assert_eq!(unscoped["tab"]["space_cwd"], agent_cwd);

    fs::write(external.join("dirty"), "untracked").unwrap();
    let remove = ["worktree", "rm", room, a_id, external_path];
    sb.error(&remove, "git_command_failed");
    assert!(external.join("dirty").exists());
    let mut forced = remove.to_vec();
    forced.extend(["--force", "-H", "local"]);
    let deleted = sb.json(&forced);
    assert_eq!(deleted["git_removed"], true);
    assert_eq!(deleted["catalog_saved"], true);
    assert_eq!(deleted["reclassified_tabs"], json!([tab_id]));
    assert!(!external.exists());

    let partial = root.join("partial");
    let path = partial.to_str().unwrap();
    let added = sb.json(&[
        "worktree",
        "add",
        room,
        a_id,
        path,
        "--new-branch",
        "sandbox",
        "--from",
        "main",
    ]);
    assert_eq!(added["worktree"]["path"], path);
    let tab = scoped(path, Some(agent_cwd));
    assert_eq!(tab["tab"]["space_cwd"], agent_cwd);
    assert_eq!(tab["tab"]["worktree_scope"]["worktree_path"], path);

    let caller = sb.background(
        r#"set -e
           create() { "$1" --json session create --room "$2" --repo "$3" --worktree "$4" -- /bin/sleep 30; }
           create "$@" > "$5/scoped-child.json"
           if DDG_SESSION_TOKEN=invalid-test-token create "$@" > "$5/rejected.out" 2> "$5/rejected.json"; then
               exit 1
           fi
           printf 'SCOPED_LINEAGE_READY\n'
           read stop"#,
        &[DDG, room, a_id, path, root.to_str().unwrap()],
    );
    let caller = caller["tab"]["id"].as_str().unwrap();
    let ready = sb.json(&[
        "session",
        "wait",
        caller,
        "--output",
        "SCOPED_LINEAGE_READY",
        "--timeout",
        "5",
    ]);
    assert_eq!(ready["reason"], "output");
    let read_json = |name: &str| -> Value {
        serde_json::from_slice(&fs::read(root.join(name)).unwrap()).unwrap()
    };
    let child = read_json("scoped-child.json");
    assert_eq!(child["tab"]["parent_session_id"], caller);
    assert_eq!(child["tab"]["worktree_scope"]["worktree_path"], path);
    assert_eq!(read_json("rejected.json")["error"]["code"], "token_invalid");
    assert_eq!(fs::metadata(root.join("rejected.out")).unwrap().len(), 0);
    sb.json(&["session", "close", caller]);

    let catalog = sb.root.join("state/catalog.json");
    let backup = catalog.with_extension("backup");
    fs::rename(&catalog, &backup).unwrap();
    fs::create_dir(&catalog).unwrap();
    let removed = sb.json(&["worktree", "rm", room, a_id, path]);
    assert_eq!(removed["git_removed"], true);
    assert_eq!(removed["catalog_saved"], false);
    assert!(
        removed["catalog_save_error"]
            .as_str()
            .unwrap()
            .contains("reconcile")
    );
    assert_eq!(removed["reclassified_tabs"], json!([]));
    assert!(!partial.exists());
    fs::remove_dir(&catalog).unwrap();
    fs::rename(&backup, &catalog).unwrap();
    sb.json(&["worktree", "ls", room, "--repo", a_id]);

    sb.json(&["worktree", "add", room, a_id, path, "--detach", "HEAD"]);
    git(&sb, &api, &["worktree", "lock", "--", path]);
    sb.error(
        &["worktree", "rm", room, a_id, path, "--force"],
        "git_command_failed",
    );
    assert!(partial.exists());
    let removed = sb.json(&["worktree", "rm", room, a_id, path, "--force-locked"]);
    assert_eq!(removed["git_removed"], true);
    assert_eq!(removed["catalog_saved"], true);
    assert!(!partial.exists());

    let detached = sb.json(&["repo", "detach", room, a_id, "-H", "local"]);
    assert_eq!(detached["reclassified_tabs"], json!([]));
    assert!(api.join(".git").exists());

    fs::rename(web.join(".git"), web.join("offline")).unwrap();
    let unavailable = sb.json(&["worktree", "ls", room, "--repo", b_id]);
    assert_eq!(unavailable["repos"][0]["status"]["kind"], "error");
    assert_eq!(unavailable["repos"][0]["status"]["code"], "path_missing");
    sb.error(&["worktree", "ls", room, "--repo", a_id], "not_found");
    sb.error(
        &[
            "worktree",
            "rm",
            room,
            b_id,
            "--force",
            "--force-locked",
            path,
        ],
        "invalid_params",
    );
    sb.json(&["room", "close", room, "--yes"]);
}

#[test]
fn operator_workflow_uses_the_local_host_end_to_end() -> io::Result<()> {
    let sb = Sandbox::start();
    let list = sb.json(&["machine", "ls"]);
    assert_eq!(list[0]["id"], "local");
    assert_eq!(list[0]["default"], true);
    let host = sb.json(&["machine", "test", "local"]);
    let host_id = host["host_id"].as_str().unwrap();
    assert!(!host_id.is_empty());
    assert_eq!(sb.json(&["m", "ls", "--probe"])[0]["host_id"], host_id);

    let room = sb.json(&["room", "create", "--name", "dev"]);
    let room_id = room["room"]["id"].as_str().unwrap();
    let tab = sb.json(&[
        "session",
        "create",
        "--room",
        room_id,
        "--title",
        "worker",
        "--",
        "/bin/sh",
        "-c",
        "stty -echo; printf 'READY\\n'; exec cat",
    ]);
    let id = tab["tab"]["id"].as_str().unwrap();
    assert_eq!(tab["tab"]["title"], "worker");
    eventually(|| {
        let screen = sb.json(&["session", "read", id]);
        screen["text"]
            .as_str()
            .unwrap()
            .contains("READY")
            .then_some(())
    });
    attach_and_detach(&sb, id);
    eventually(|| {
        sb.checked(&["session", "read", id])
            .contains("ATTACH_INPUT")
            .then_some(())
    });
    assert_eq!(
        sb.json(&["session", "send", id, "HELLO_CLI", "--enter"])["byte_len"],
        10
    );
    eventually(|| {
        sb.checked(&["session", "read", id])
            .contains("HELLO_CLI")
            .then_some(())
    });
    sb.error(
        &["s", "send", id, "discard", "--expect-gen", "2"],
        "generation_mismatch",
    );

    let split = sb.json(&[
        "session",
        "split",
        id,
        "--vertical",
        "--ratio",
        "35",
        "--title",
        "pane",
        "-H",
        "local",
        "--",
        "/bin/cat",
    ]);
    let pane = split["tab"]["id"].as_str().unwrap();
    assert_eq!(split["tab"]["title"], "pane");
    assert_eq!(split["room"]["id"], room_id);
    assert_eq!(
        split["room"]["layout"]["groups"][1],
        json!({
            "kind": "split", "axis": "vertical", "ratio_bp": 3500,
            "first": {"kind": "leaf", "tab_id": id},
            "second": {"kind": "leaf", "tab_id": pane},
        })
    );
    let plain = sb.checked(&[
        "s", "split", pane, "--cols", "80", "--rows", "24", "--", "/bin/cat",
    ]);
    let (new_id, new_room) = plain.strip_suffix('\n').unwrap().split_once('\t').unwrap();
    assert!(new_id.starts_with("ses_"));
    assert_eq!(new_room, room_id);
    sb.checked(&["session", "close", new_id]);
    sb.checked(&["session", "close", pane]);

    let bg = sb.json(&[
        "session",
        "create",
        "--background",
        "--title",
        "bgjob",
        "--",
        "/bin/sh",
        "-c",
        "exec sleep 30",
    ]);
    let bg_id = bg["tab"]["id"].as_str().unwrap();
    assert!(
        !sb.json(&["session", "ls"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["session_id"] == bg_id)
    );
    let hidden = sb.json(&["session", "ls", "--include-hidden"]);
    let hidden = hidden["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == bg_id)
        .unwrap();
    assert_eq!(hidden["title"], "bgjob");
    let hidden_room_id = hidden["room_id"].as_str().unwrap();
    assert!(hidden_room_id.starts_with("rm_bg_"));
    sb.error(
        &["room", "close", hidden_room_id, "--yes"],
        "permission_denied",
    );
    let moved = sb.json(&["session", "move", bg_id, "--new-room", "promoted"]);
    assert_eq!(moved["session"]["session_id"], bg_id);
    assert_eq!(moved["session"]["visibility"], "visible");
    let renamed = sb.json(&["room", "rename", room_id, "dev-renamed"]);
    assert_eq!(renamed["room"]["name"], "dev-renamed");
    sb.error(&["room", "close", room_id], "invalid_params");
    let closed = sb.json(&["room", "close", room_id, "--yes"]);
    assert_eq!(closed["closed"].as_array().unwrap().len(), 2);
    assert_eq!(sb.json(&["session", "close", bg_id])["removed_room"], true);
    let status = sb.json(&["status"]);
    assert_eq!(status["hosts"][0]["host_id"], host_id);
    assert_eq!(status["hosts"][0]["room_count"], 0);
    assert_eq!(status["errors"], json!([]));

    // One failing local Unix socket must not hide the reachable host or trigger SSH.
    let config = sb.root.join("test-hosts.json");
    fs::write(
        &config,
        serde_json::to_vec(
            &json!({"schema_version": 1, "default_host_id": "offline", "hosts": [
                {"id": "local", "label": "Local", "transport": {"kind": "local"}},
                {"id": "offline", "label": "Offline", "transport": {"kind": "local", "sock_path": sb.root.join("missing.sock")}},
            ]}),
        )?,
    )?;
    let path = config.to_str().unwrap();
    for group in ["room", "session"] {
        let all = sb.json(&[group, "ls", "--config", path, "-H", "all"]);
        assert_eq!(all["errors"][0]["host"], "offline");
        sb.error(&[group, "ls", "--config", path], "unavailable");
    }
    let all = sb.json(&["--config", path, "ls"]);
    assert_eq!(all["hosts"][0]["host"], "local");
    assert_eq!(all["errors"][0]["host"], "offline");
    assert!(
        !sb.error(&["ls", "--token=should-not-echo"], "invalid_params")
            .contains("should-not-echo")
    );
    Ok(())
}

#[test]
fn background_wait_and_operator_inbox_delivery() {
    let sb = Sandbox::start();
    assert!(
        sb.error(&["msg", "recv"], "missing_env")
            .contains("DDG_SESSION_TOKEN or DDG_HOST_SOCK")
    );
    sb.error(&["msg", "subscribe"], "missing_env");
    let inbox = sb.root.join("inbox.json");
    let tab = sb.background(
        r#"stty -echo; printf 'BOOT\n'; read go; sleep 0.2
           printf '\033[32mRE\033[0m'; sleep 0.15; printf '\033[32mADY\033[0m\n'
           "$1" msg recv --wait-ms 5000 --json > "$2" && printf 'INBOX_DONE\n'
           read stop; sleep 0.4; printf '\033[35mFINAL\033[0m\n'; exit 7"#,
        &[DDG, inbox.to_str().unwrap()],
    );
    let id = tab["tab"]["id"].as_str().unwrap();
    sb.error(&["session", "wait", id, "--or-message"], "missing_env");
    assert_eq!(
        sb.json(&["session", "wait", id, "--output", "BOOT", "--timeout", "5"])["reason"],
        "output"
    );
    let ready = sb.start_cli(&[
        "s",
        "wait",
        id,
        "--output",
        "READY",
        "--timeout",
        "5",
        "--json",
    ]);
    sb.json(&["session", "send", id, "go", "--enter"]);
    let ready = finish(ready);
    assert!(
        ready.status.success(),
        "{}",
        String::from_utf8_lossy(&ready.stderr)
    );
    let result: Value = serde_json::from_slice(&ready.stdout).unwrap();
    assert_eq!(result["reason"], "output");
    assert_eq!(result["matched"], true);
    assert_eq!(result["run_generation"], 1);

    let sent = sb.json(&["msg", "send", id, "ping-from-op"]);
    let done = sb.json(&[
        "session",
        "wait",
        id,
        "--output",
        "INBOX_DONE",
        "--timeout",
        "5",
    ]);
    assert_eq!(done["reason"], "output");
    let received: Value = serde_json::from_slice(&fs::read(inbox).unwrap()).unwrap();
    let message = &received.as_array().unwrap()[0];
    assert_eq!(message["from_session_id"], "operator");
    assert_eq!(
        message["from_host_id"],
        sb.json(&["machine", "test", "local"])["host_id"]
    );
    assert_eq!(message["is_remote"], false);
    assert_eq!(message["message_id"], sent["message_id"]);
    assert_eq!(message["data_b64"], encode_base64(b"ping-from-op"));

    let timeout = sb.json(&["session", "wait", id, "--timeout", "1"]);
    assert_eq!(timeout["reason"], "timeout");
    assert_eq!(timeout["state"], "running");
    let exit = sb.start_cli(&["session", "wait", id, "--json"]);
    let missing_output =
        sb.start_cli(&["session", "wait", id, "--output", "NEVER_PRINTED", "--json"]);
    let tail = sb.start_cli(&["session", "wait", id, "--output", "FINAL", "--json"]);
    sb.json(&["session", "send", id, "stop", "--enter"]);
    let tail = finish(tail);
    assert!(
        tail.status.success(),
        "{}",
        String::from_utf8_lossy(&tail.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&tail.stdout).unwrap()["reason"],
        "output"
    );
    let exit = finish(exit);
    assert!(
        exit.status.success(),
        "{}",
        String::from_utf8_lossy(&exit.stderr)
    );
    let result: Value = serde_json::from_slice(&exit.stdout).unwrap();
    assert_eq!(result["reason"], "exited");
    assert_eq!(result["exit_code"], 7);
    let missing_output = finish(missing_output);
    assert!(!missing_output.status.success());
    assert!(missing_output.stdout.is_empty());
    let result: Value = serde_json::from_slice(&missing_output.stderr).unwrap();
    assert_eq!(result["error"]["code"], "session_exited");

    let close = sb.background("read line", &[]);
    let id = close["tab"]["id"].as_str().unwrap();
    assert_eq!(sb.json(&["session", "close", id])["removed_room"], false);
    sb.error(&["session", "wait", id], "session_not_found");
}

#[test]
fn visible_wait_observes_catalog_exit_and_reports_already_exited() {
    let sb = Sandbox::start();
    let result = sb.json(&[
        "room",
        "create",
        "--",
        "/bin/sh",
        "-c",
        "stty -echo; read stop; sleep 0.4; exit 3",
    ]);
    let id = result["room"]["tabs"][0]["id"].as_str().unwrap();
    let wait = sb.start_cli(&["session", "wait", id, "--json"]);
    sb.json(&["session", "send", id, "stop", "--enter"]);
    let wait = finish(wait);
    assert!(
        wait.status.success(),
        "{}",
        String::from_utf8_lossy(&wait.stderr)
    );
    let first: Value = serde_json::from_slice(&wait.stdout).unwrap();
    assert_eq!(first["reason"], "exited");
    assert_eq!(first["state"], "exited");
    assert!(first["exit_status"].is_string());
    assert_eq!(sb.json(&["session", "wait", id, "--timeout", "1"]), first);
    sb.error(
        &["session", "wait", id, "--output", "NEVER_PRINTED"],
        "session_exited",
    );
}

#[test]
fn in_session_creates_use_same_host_lineage_and_invalid_token_fallback() {
    let sb = Sandbox::start();
    sb.json(&["agent", "add", "worker", "--", "/bin/sleep", "30"]);
    let caller = sb.background(
        r#"set -e
           "$1" run worker --bg --json > "$2/run.json"
           "$1" session create --json -- /bin/sleep 30 > "$2/child.json"
           DDG_HOST_ID=unrelated-host "$1" session create --json -- /bin/sleep 30 > "$2/foreign.json"
           DDG_SESSION_TOKEN=invalid-test-token "$1" session create --json -- /bin/sleep 30 > "$2/fallback.json"
           printf 'LINEAGE_CHECK_READY\n'
           read stop"#,
        &[DDG, sb.root.to_str().unwrap()],
    );
    let caller = caller["tab"]["id"].as_str().unwrap();
    let ready = sb.json(&[
        "session",
        "wait",
        caller,
        "--output",
        "LINEAGE_CHECK_READY",
        "--timeout",
        "5",
    ]);
    assert_eq!(ready["reason"], "output");

    let result = |name: &str| -> Value {
        serde_json::from_slice(&fs::read(sb.root.join(format!("{name}.json"))).unwrap()).unwrap()
    };
    let run = result("run");
    assert_eq!(run["background"], true);
    let catalog: Value =
        serde_json::from_slice(&fs::read(sb.root.join("state/catalog.json")).unwrap()).unwrap();
    let tab = catalog["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|room| room["tabs"].as_array().unwrap())
        .find(|tab| tab["id"] == run["session_id"])
        .unwrap();
    assert_eq!(tab["parent_session_id"], caller);
    assert_eq!(result("child")["tab"]["parent_session_id"], caller);
    for name in ["foreign", "fallback"] {
        let created = result(name);
        assert!(created["tab"]["id"].is_string());
        assert!(created["tab"]["parent_session_id"].is_null());
    }
}

#[test]
fn session_sender_wait_message_and_inbox_subscription() {
    let sb = Sandbox::start();
    let target = sb.background("read line", &[]);
    let target = target["tab"]["id"].as_str().unwrap();
    let config = sb.root.join("hosts.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({"schema_version": 1, "default_host_id": "local", "hosts": [
            {"id": "local", "label": "Local", "transport": {"kind": "local", "sock_path": sb.root.join("r/host.sock")}}
        ]})).unwrap(),
    ).unwrap();
    let caller = sb.background(
        r#"set -e; stty -echo; export DDG_CONFIG_DIR="$3"
           "$1" inbox send --to "$DDG_SESSION_ID" from-session
           printf profile-host | "$1" msg send -H local --to "$DDG_SESSION_ID" --stdin
           "$1" msg send --config "$3/hosts.json" "$DDG_SESSION_ID" profile-config
           "$1" session wait "$2" --output NEVER --or-message --timeout 5 --json > "$3/wait.json"
           "$1" msg recv --json > "$3/rest.json"
           "$1" msg subscribe --json > "$3/stream.json" &
           subscriber=$!; printf 'SUBSCRIBING\n'
           read stop
           kill -TERM "$subscriber"; wait "$subscriber"; printf 'SIGNAL_HANDLED\n'
           read exit"#,
        &[DDG, target, sb.root.to_str().unwrap()],
    );
    let caller = caller["tab"]["id"].as_str().unwrap();
    // Wait until the regular recv has finished, so it cannot claim the stream message.
    let subscribing = sb.json(&[
        "session",
        "wait",
        caller,
        "--output",
        "SUBSCRIBING",
        "--timeout",
        "5",
    ]);
    assert_eq!(subscribing["reason"], "output");
    let sent = sb.json(&["msg", "send", caller, "for-subscriber"]);
    let stream = eventually(|| {
        let bytes = fs::read(sb.root.join("stream.json")).ok()?;
        serde_json::from_slice::<Value>(&bytes).ok()
    });
    assert_eq!(stream["message_id"], sent["message_id"]);
    assert_eq!(stream["data_b64"], encode_base64(b"for-subscriber"));

    let first: Value =
        serde_json::from_slice(&fs::read(sb.root.join("wait.json")).unwrap()).unwrap();
    assert_eq!(first["reason"], "message");
    assert_eq!(first["matched"], false);
    assert_eq!(first["message"]["from_session_id"], caller);
    assert_eq!(first["message"]["data_b64"], encode_base64(b"from-session"));
    let rest: Value =
        serde_json::from_slice(&fs::read(sb.root.join("rest.json")).unwrap()).unwrap();
    let rest = rest.as_array().unwrap();
    assert_eq!(rest.len(), 2);
    for (message, body) in rest.iter().zip(["profile-host", "profile-config"]) {
        assert_eq!(message["from_session_id"], "operator");
        assert_eq!(message["data_b64"], encode_base64(body.as_bytes()));
    }
    sb.json(&["session", "send", caller, "stop", "--enter"]);
    let handled = sb.json(&[
        "session",
        "wait",
        caller,
        "--output",
        "SIGNAL_HANDLED",
        "--timeout",
        "5",
    ]);
    assert_eq!(handled["reason"], "output");
    sb.json(&["session", "close", caller]);
    sb.json(&["session", "close", target]);
}
