#![cfg(unix)]

use ddg_agents_proto::{
    holder,
    rpc::Request,
    terminal::{PtyInfo, PtyListResult},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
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

#[test]
fn update_legacy_backup_and_unrecorded_stopped_host_are_non_mutating() {
    use ddg_agents_update::{rollback::RollbackRecord, state::{PendingHolderRestart, UpdateStateStore}};
    let sandbox = Sandbox::new();
    let state = sandbox.root.join("state");
    let prev = state.join("rollback/prev");
    let marker = prev.join("legacy-host");
    for action in ["apply", "rollback"] {
        let answer = sandbox.cli(&["--json", "update", action, "--yes"]);
        assert!(!answer.status.success());
        let json: Value = serde_json::from_slice(&answer.stdout).unwrap();
        assert_eq!(json["error"]["code"], "legacy_migration_required", "{json}");
        assert!(!state.exists());
    }
    UpdateStateStore::new(&state).update(|s| {
        s.current_version = "0.1.0".into();
        s.pending_holder_restart = Some(PendingHolderRestart { to_version: "2.0.0".into(), active_pty_count: 1 });
        s.rollback = Some(RollbackRecord { version: "0.1.0".into(), archive_rel_path: "ddg-host".into(), ..Default::default() });
        Ok(())
    }).unwrap();
    let recorded = fs::read(state.join("update-state.json")).unwrap();
    let status = || serde_json::from_str::<Value>(&sandbox.checked(&["--json", "update", "status"])).unwrap();
    assert_eq!(status()["rollback_version"], "0.1.0");
    fs::create_dir_all(&prev).unwrap();
    fs::write(&marker, b"legacy bytes").unwrap();
    assert!(status()["rollback_version"].is_null());
    for action in ["apply", "rollback"] {
        let answer = sandbox.cli(&["--json", "update", action, "--yes"]);
        assert!(!answer.status.success());
        let json: Value = serde_json::from_slice(&answer.stdout).unwrap();
        assert_eq!(json["error"]["code"], "legacy_migration_required", "{json}");
        assert!(json["error"]["message"].as_str().unwrap().contains("manually stop"));
        assert_eq!(fs::read(&marker).unwrap(), b"legacy bytes");
        assert_eq!(fs::read(state.join("update-state.json")).unwrap(), recorded);
        assert!(!state.join("staging").exists());
    }
}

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
        let mut host = self.command(sibling("ddg-host"));
        if let Some(path) = holder_path {
            core.env("PATH", path);
            host.env("PATH", &self.root);
        }
        self.core = Some(Process(core.arg("core").spawn().unwrap()));
        eventually(|| UnixStream::connect(self.root.join("run/terminal.sock")).ok());
        self.host = Some(Process(host.arg("serve").spawn().unwrap()));
        eventually(|| UnixStream::connect(self.root.join("run/host.sock")).ok());
    }

    fn command(&self, bin: impl AsRef<Path>) -> Command {
        let mut cmd = Command::new(bin.as_ref());
        cmd.env("DDG_STATE_DIR", self.root.join("state"))
            .env("DDG_RUN_DIR", self.root.join("run"))
            .env("DDG_CONFIG_DIR", self.root.join("config"))
            .env("DDG_DISABLE_LOGIN_PATH_IMPORT", "1")
            .env("DDG_PLUGINS_DIR", self.root.join("plugins"))
            .env("DDG_TERMINAL_SERVER_BIN", sibling("ddg-terminal-server"))
            .env("DDG_AGENTS_HOST_BIN", sibling("ddg-host"))
            .env("HOME", &self.root)
            .env("SHELL", "/bin/sh")
            .env_remove("DDG_HUB_ENABLED")
            .env_remove("DDG_SESSION_TOKEN")
            .env_remove("DDG_HOST_SOCK")
            .env_remove("DDG_TERMINAL_SOCK")
            .env_remove("DDG_HOST_ID")
            .env_remove("DDG_ROOM_ID")
            .env_remove("DDG_SESSION_ID")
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

    fn catalog(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root.join("state/catalog.json")).unwrap()).unwrap()
    }

    fn ptys(&self) -> Vec<PtyInfo> {
        let mut socket = UnixStream::connect(self.root.join("run/terminal.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        serde_json::to_writer(&mut socket, &Request::new(1, "pty.list", json!({}))).unwrap();
        socket.write_all(b"\n").unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        let mut response: Value = serde_json::from_str(&line).unwrap();
        serde_json::from_value::<PtyListResult>(response["result"].take())
            .unwrap()
            .ptys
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
        if let Ok(mut socket) = UnixStream::connect(self.root.join("run/holder.sock")) {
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

fn tty_pair() -> (File, File) {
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
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        assert_eq!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    (master, slave)
}

fn run_and_detach(mut cmd: Command, argv: &[&str]) {
    let (mut master, slave) = tty_pair();
    let mut child = Process(
        cmd.args(argv)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    eventually(|| {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "run exited before attaching: {argv:?}"
        );
        (termios(&slave).c_lflag & libc::ICANON == 0).then_some(())
    });
    master.write_all(b"\x1d").unwrap();
    let status = eventually(|| child.0.try_wait().unwrap());
    assert!(status.success(), "isolated tty run failed: {argv:?}");
}

fn catalog_tabs(catalog: &Value) -> impl Iterator<Item = (&Value, &Value)> {
    catalog["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|room| {
            room["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .map(move |tab| (room, tab))
        })
}

fn attach_and_detach(sb: &Sandbox, id: &str) {
    let (mut master, slave) = tty_pair();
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
fn skill_updates_only_unmodified_managed_content() -> io::Result<()> {
    use sha2::{Digest, Sha256};
    let sb = Sandbox::new();
    let dir = sb.root.join("pack");
    let args = |action: &'static str| ["skill", action, "--dir", dir.to_str().unwrap()];
    let status = || sb.json(&args("status"))["status"].clone();
    let path = dir.join("SKILL.md");
    let manifest = dir.join(".ddg-skill.json");
    fs::create_dir(&dir)?;
    fs::write(&path, "legacy")?;
    assert_eq!(status(), "modified");
    for action in ["install", "update"] {
        let message = sb.error(&args(action), "skill_modified");
        assert!(message.contains("back up") && message.contains("empty directory"));
        assert_eq!(fs::read_to_string(&path)?, "legacy");
        assert!(!manifest.exists());
    }
    fs::remove_file(&path)?;
    assert_eq!(sb.json(&args("install"))["status"], "current");
    assert_eq!(status(), "current");
    let mut record: Value = serde_json::from_slice(&fs::read(&manifest)?)?;
    fs::write(&path, "old skill")?;
    assert_eq!(status(), "modified");
    record["files"]["SKILL.md"] = json!(format!("{:x}", Sha256::digest(b"old skill")));
    fs::write(&manifest, record.to_string())?;
    assert_eq!(status(), "outdated");
    let reference = dir.join("references/worktree.md");
    fs::write(&reference, "notes")?;
    assert_eq!(status(), "modified");
    sb.error(&args("update"), "skill_modified");
    assert_eq!(fs::read_to_string(&reference)?, "notes");
    assert_eq!(fs::read_to_string(&path)?, "old skill");
    fs::write(&reference, include_str!("../src/references/worktree.md"))?;
    let mut old = File::open(&path)?;
    assert_eq!(sb.json(&args("update"))["status"], "current");
    let mut replaced = String::new();
    old.read_to_string(&mut replaced)?;
    assert_eq!(replaced, "old skill", "replace, do not truncate");
    assert_eq!(fs::read_to_string(&path)?, include_str!("../src/SKILL.md"));
    fs::remove_file(&reference)?;
    assert_eq!(status(), "missing");
    sb.checked(&args("update"));
    assert_eq!(status(), "current");
    fs::write(&manifest, "invalid")?;
    assert_eq!(status(), "modified");
    sb.error(&args("install"), "skill_modified");
    Ok(())
}

#[test]
fn skill_rejects_symlink_targets() -> io::Result<()> {
    use std::os::unix::fs::symlink;
    let sb = Sandbox::new();
    let outside = sb.root.join("outside");
    fs::create_dir(&outside)?;
    for name in ["", "references", "references/terminal.md", "SKILL.md", ".ddg-skill.json"] {
        let dir = sb.root.join("pack");
        let link = if name.is_empty() { dir.clone() } else { dir.join(name) };
        fs::create_dir_all(link.parent().unwrap())?;
        symlink(&outside, &link)?;
        let path = dir.to_str().unwrap();
        assert_eq!(sb.json(&["skill", "status", "--dir", path])["status"], "modified");
        sb.error(&["skill", "update", "--dir", path], "skill_modified");
        assert!(link.is_symlink());
        fs::remove_file(link)?;
        assert_eq!(fs::read_dir(&outside)?.count(), 0);
    }
    Ok(())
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

    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o644);
    let all = sb.checked(&["skill", "all"]);
    assert_eq!(sb.checked(&["--skill", "all"]), all);
    let help = sb.checked(&["--help"]);
    let mut expected = skill.to_owned();
    for topic in ["terminal", "agent", "orchestration", "browser", "annotation", "device",
                  "cloud", "worktree", "plugin", "troubleshooting"] {
        let name = format!("references/{topic}.md");
        assert!(skill.contains(&name) && help.contains(topic));
        let body = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(&name))?;
        assert_eq!(fs::read_to_string(dir.join(&name))?, body);
        assert_eq!(sb.checked(&["--skill", topic]), body);
        assert_eq!(sb.json(&["skill", topic])["skill"], body);
        expected.push('\n');
        expected.push_str(&body);
    }
    assert_eq!(all, expected);
    sb.error(&["--skill", "unknown"], "invalid_params");
    sb.error(&["skill", "update", "--force"], "invalid_params");
    assert_eq!(sb.json(&["skill", "status"])["status"], "missing");
    assert!(!sb.root.join(".agents/skills/ddg").exists());
    sb.checked(&["skill", "install"]);
    assert_eq!(
        fs::read_to_string(sb.root.join(".agents/skills/ddg/SKILL.md"))?,
        skill
    );
    assert!(!sb.root.join("config").exists());
    assert!(!sb.root.join("run").exists());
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
    assert!(!sb.root.join("run").exists());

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
    assert!(run["session_id"].is_string());
    // A short-lived background tab can be removed before a second CLI connects.
    eventually(|| (fs::read_to_string(&executions).ok().as_deref() == Some("pi\n")).then_some(()));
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
fn operator_parser_rejects_manual_repository_commands() {
    let sb = Sandbox::new();
    for argv in [
        &["repo", "attach", "room", "/repo", "--label", "name"][..],
        &["repo", "detach", "room", "repo_0000000000000000"][..],
    ] {
        assert!(sb.error(argv, "invalid_params").contains("expected a command"));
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

    let create = |repo: &Path| sb.json(&["room", "create", "--cwd", repo.to_str().unwrap(), "--", "/bin/cat"]);
    let room = create(&api);
    let web_room = create(&web);
    let plain_room = create(&root);
    let plain_room = plain_room["room"]["id"].as_str().unwrap();
    assert_eq!(sb.json(&["worktree", "ls", plain_room]), json!({}));
    assert_eq!(sb.checked(&["worktree", "ls", plain_room]), "No repository detected\n");
    let first_id = room["room"]["tabs"][0]["id"].as_str().unwrap();
    let room = room["room"]["id"].as_str().unwrap();
    let web_room = web_room["room"]["id"].as_str().unwrap();
    let list = |id| eventually(|| {
        let listing = sb.json(&["worktree", "ls", id, "-H", "local"]);
        (listing["repo"].is_object()).then_some(listing)
    });
    let a = list(room);
    let b = list(web_room);
    let a_id = a["repo"]["repo_id"].as_str().unwrap();
    let b_id = b["repo"]["repo_id"].as_str().unwrap();
    assert_ne!(a_id, b_id);
    assert_eq!(a["repo"]["status"]["kind"], "ok");
    let items = a["repo"]["status"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["path"], external_path);
    assert_eq!(items[0]["is_main"], false);
    assert_eq!(items[0]["detached"], true);
    sb.error(&["worktree", "ls", room, "--repo", a_id], "invalid_params");

    let plain = sb.checked(&["worktree", "ls", room]);
    let mut lines = plain.lines();
    assert_eq!(lines.next(), Some("REPO_ID\tPATH\tBRANCH\tHEAD\tFLAGS"));
    let row: Vec<_> = lines.next().unwrap().split('\t').collect();
    assert_eq!(row.len(), 5);
    assert_eq!(&row[..3], &[a_id, external_path, "-"]);
    assert_eq!(row[4], "detached");
    assert_eq!(lines.next(), None);

    assert_eq!(b["repo"]["status"], json!({"kind": "ok", "items": []}));
    let plain = sb.checked(&["worktree", "ls", web_room]);
    let discovered_id = plain.strip_suffix(": no linked worktrees\n").unwrap();
    assert_eq!(discovered_id, b_id);
    let web_linked = root.join("web linked");
    let web_linked_path = web_linked.to_str().unwrap();
    let created = sb.json(&[
        "worktree",
        "add",
        web_room,
        discovered_id,
        web_linked_path,
        "--detach",
        "HEAD",
    ]);
    assert_eq!(created["worktree"]["path"], web_linked_path);
    assert_eq!(
        sb.json(&["worktree", "rm", web_room, discovered_id, web_linked_path])["git_removed"],
        true
    );
    assert_eq!(sb.checked(&["worktree", "ls", web_room]), plain);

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
    sb.json(&["worktree", "ls", room]);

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

    // The first surviving tab must be the unscoped one in web, not the
    // reclassified tab still pointing at the deleted external checkout.
    sb.json(&["session", "close", tab_id]);
    sb.json(&["session", "close", first_id]);
    eventually(|| {
        let listing = sb.json(&["worktree", "ls", room]);
        (listing["repo"]["repo_id"] == b_id).then_some(())
    });
    assert!(api.join(".git").exists());

    fs::rename(web.join(".git"), web.join("offline")).unwrap();
    let unavailable = sb.json(&["worktree", "ls", web_room]);
    assert_eq!(unavailable["repo"]["status"]["kind"], "error");
    assert_eq!(unavailable["repo"]["status"]["code"], "path_missing");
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
    sb.json(&["room", "close", web_room, "--yes"]);
}

#[test]
fn room_icons_create_edit_and_clear() {
    let sb = Sandbox::start();
    let before = sb.json(&["room", "ls"]);
    sb.error(&["room", "create", "--icon", "/nonexistent/icon"], "invalid_params");
    assert_eq!(sb.json(&["room", "ls"]), before);

    let image = concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/ddg-icon.png");
    let created = sb.json(&["room", "create", "--name", "lab", "--icon", image]);
    let id = created["room"]["id"].as_str().unwrap();
    let icon = &created["room"]["icon"];
    assert_eq!(icon["mime"], "image/png");
    let renamed = sb.json(&["room", "edit", id, "--name", "dev"]);
    assert_eq!(&renamed["room"]["icon"], icon);
    let cleared = sb.json(&["room", "edit", id, "--clear-icon"]);
    assert!(cleared["room"]["icon"].is_null());
    assert_eq!(cleared["room"]["name"], "dev");
    let restored = sb.json(&["room", "edit", id, "--icon", image]);
    assert_eq!(&restored["room"]["icon"], icon);
    assert_eq!(restored["room"]["name"], "dev");
    sb.json(&["room", "close", id]);
}

#[test]
fn browser_create_and_open_negotiate_placement_before_sending_a_typed_request() {
    use ddg_agents_proto::{
        frame::{CONTROL_CHANNEL, FrameKind, HEADER_LEN, decode_header, encode_frame},
        host::view_control::*,
        rpc::Response,
    };
    use std::os::unix::net::UnixListener;

    let sb = Sandbox::new();
    let run = sb.root.join("run");
    fs::create_dir(&run).unwrap();
    let listener = UnixListener::bind(run.join("host.sock")).unwrap();
    let browser_id = ddg_agents_proto::id::generate_browser_id().unwrap();
    let parent = "ses_00000000000000000000000001";
    let want = browser_id.clone();
    let worker = std::thread::spawn(move || {
        for (features, request) in [
            (vec![FEATURE_VIEW_CONTROL_V1], Some((VIEW_CONTROL_RUN, json!({"kind":"split","axis":"vertical","ratio_bp":7500})))),
            (vec![FEATURE_VIEW_CONTROL_V1], None),
            (vec![FEATURE_VIEW_CONTROL_V1, FEATURE_VIEW_PLACEMENT_V2], Some((VIEW_CONTROL_RUN_V2, json!({"kind":"tab"})))),
        ] {
            let (peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut peer = BufReader::new(peer);
            let mut line = String::new();
            peer.read_line(&mut line).unwrap();
            let hello: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(hello.method, "hello");
            let hello = Response::ok(hello.id, json!({"protocol_version": 1,
                "host_id": "unit", "conn_id": 1, "boot_generation": 1, "features": features}));
            writeln!(peer.get_mut(), "{}", serde_json::to_string(&hello).unwrap()).unwrap();
            let Some((method, layout)) = request else {
                assert_eq!(peer.read(&mut [0]).unwrap(), 0, "unsupported host received a request");
                continue;
            };
            let mut header = [0; HEADER_LEN];
            peer.read_exact(&mut header).unwrap();
            let (channel, kind, len) = decode_header(&header).unwrap();
            assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
            let mut bytes = vec![0; len];
            peer.read_exact(&mut bytes).unwrap();
            let req: Request = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(req.method, method);
            assert_eq!(req.params, json!({"command":{"action":"create","parent":parent,
                "url":"http://localhost:3000/","layout":layout}}));
            let ok = Response::ok(req.id, json!({"browser": {"id":want,
                "parent":{"session_id":parent,"run_generation":2},"layout":layout}}));
            peer.get_mut().write_all(&encode_frame(channel, kind, &serde_json::to_vec(&ok).unwrap()).unwrap()).unwrap();
        }
    });
    let create = sb.json(&["browser", "create", "--parent", parent, "--url", "http://localhost:3000/",
        "--split", "vertical", "--ratio", "75"]);
    assert_eq!(create["browser"]["id"], browser_id);
    assert_eq!(create["browser"]["parent"]["run_generation"], 2);
    let open = ["browser", "open", "http://localhost:3000/", "--parent", parent, "--tab"];
    let failed = sb.cli(&[&["--json"][..], &open].concat());
    assert!(!failed.status.success());
    let error: Value = serde_json::from_slice(&failed.stderr).unwrap();
    assert_eq!(error["error"]["code"], "host_update_required");
    let answer = sb.json(&open);
    assert_eq!(answer["browser"]["id"], browser_id);
    assert_eq!(answer["browser"]["layout"]["kind"], "tab");
    worker.join().unwrap();
}

#[test]
fn operator_workflow_uses_the_local_host_end_to_end() -> io::Result<()> {
    let sb = Sandbox::start();
    let host = sb.json(&["machine", "test", "local"]);
    let host_id = host["host_id"].as_str().unwrap();
    assert!(!host_id.is_empty());
    assert_eq!(sb.json(&["ls", "-H", "local"])["hosts"][0]["host_id"], host_id);

    let room = sb.json(&["room", "create", "--name", "dev"]);
    assert_eq!(room["room"]["name"], "dev");
    assert!(room["room"]["tabs"][0]["name"].is_null());
    let room_id = room["room"]["id"].as_str().unwrap();
    let tab = sb.json(&[
        "session",
        "create",
        "--room",
        room_id,
        "--name=operator-tab",
        "--",
        "/bin/sh",
        "-c",
        "stty -echo; printf 'READY\\n'; exec cat",
    ]);
    let id = tab["tab"]["id"].as_str().unwrap();
    assert_eq!(tab["tab"]["title"], "operator-tab");
    assert_eq!(tab["tab"]["name"], "operator-tab");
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
        "-H",
        "local",
        "--",
        "/bin/cat",
    ]);
    let pane = split["tab"]["id"].as_str().unwrap();
    assert_eq!(split["tab"]["title"], "");
    assert!(split["tab"]["name"].is_null());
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
        "--name",
        "move-me",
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
    assert_eq!(hidden["name"], "move-me");
    assert_eq!(hidden["title"], "move-me");
    let hidden_room_id = hidden["room_id"].as_str().unwrap();
    assert!(hidden_room_id.starts_with("rm_bg_"));
    sb.error(
        &["room", "close", hidden_room_id, "--yes"],
        "permission_denied",
    );
    let moved = sb.json(&["session", "move", bg_id, "--new-room", "promoted"]);
    assert_eq!(moved["session"]["session_id"], bg_id);
    assert_eq!(moved["session"]["visibility"], "visible");
    assert_eq!(moved["session"]["name"], "move-me");
    let catalog = sb.catalog();
    let (destination, _) = catalog_tabs(&catalog)
        .find(|(_, tab)| tab["id"] == bg_id)
        .unwrap();
    assert_eq!(destination["name"], "promoted");
    let renamed = sb.json(&["room", "rename", room_id, "dev-renamed"]);
    assert_eq!(renamed["room"]["name"], "dev-renamed");
    sb.error(&["room", "close", room_id], "invalid_params");
    let closed = sb.json(&["room", "close", room_id, "--yes"]);
    assert_eq!(closed["closed"].as_array().unwrap().len(), 2);
    assert_eq!(sb.json(&["session", "close", bg_id])["removed_room"], false);
    let status = sb.json(&["status"]);
    assert_eq!(status["hosts"][0]["host_id"], host_id);
    assert_eq!(status["hosts"][0]["room_count"], 2);
    assert_eq!(status["errors"], json!([]));

    let legacy_path = sb.root.join("legacy-hosts.json");
    let legacy = serde_json::to_vec(&json!({
        "schema_version": 1, "default_host_id": "old", "hosts": [
            {"id":"old", "label":"Retired", "transport":{"kind":"ssh", "target":"fixture.invalid"}},
            {"id":"local", "label":"Saved", "transport":{"kind":"local"}}
        ]
    }))?;
    fs::write(&legacy_path, &legacy)?;
    let path = legacy_path.to_str().unwrap();
    sb.error(&["room", "ls", "--config", path], "host_not_found");
    sb.error(&["room", "ls", "--config", path, "-H", "old"], "host_not_found");
    let local = sb.json(&["ls", "--config", path, "-H", "local"]);
    assert_eq!(local["hosts"][0]["label"], "Saved");
    assert_eq!(local["hosts"][0]["host_id"], host_id);
    assert_eq!(fs::read(legacy_path)?, legacy);

    // One failing local Unix socket must not hide the reachable host.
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
fn background_wait_observes_output_timeout_and_exit() {
    let sb = Sandbox::start();
    let tab = sb.background(
        r#"stty -echo; printf 'BOOT\n'; read go; sleep 0.2
           printf '\033[32mRE\033[0m'; sleep 0.15; printf '\033[32mADY\033[0m\n'
           read stop; sleep 0.4; printf '\033[35mFINAL\033[0m\n'; exit 7"#,
        &[],
    );
    let id = tab["tab"]["id"].as_str().unwrap();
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
fn session_send_selectors_do_not_bypass_bridge_authentication() {
    let sb = Sandbox::start();
    let tab = sb.background("stty -echo; printf 'BOOT\\n'; while read -r line; do printf '<%s>\\n' \"$line\"; done", &[]);
    let id = tab["tab"]["id"].as_str().unwrap();
    sb.json(&["session", "wait", id, "--output", "BOOT", "--timeout", "5"]);
    let sock = sb.root.join("run/host.sock");
    let send = |token: Option<&str>, extra: &[&str], text: &str| {
        let mut command = sb.command(DDG);
        command.env("DDG_HOST_SOCK", &sock);
        if let Some(token) = token {
            command.env("DDG_SESSION_TOKEN", token);
        }
        command.args(["--json", "session", "send", id, text, "--enter", "--expect-gen", "1"])
            .args(extra).output().unwrap()
    };
    let invalid = "invalid-fixture-token";
    let config = sb.root.join("override.json");
    fs::write(&config, json!({"schema_version":1,"default_host_id":"local","hosts":[{
        "id":"local","label":"Local","transport":{"kind":"local","sock_path":sock}
    }]}).to_string()).unwrap();
    let config_path = config.to_str().unwrap();
    for (selector, auth_error) in [
        (&[][..], "token_invalid"),
        (&["-H", "local"][..], "token_invalid"),
        (&["-H", "remote"][..], "invalid_params"),
        (&["--config", config_path][..], "invalid_params"),
    ] {
        for (token, code) in [(None, "missing_env"), (Some(invalid), auth_error)] {
            let out = send(token, selector, "must-not-arrive");
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
            assert!(!String::from_utf8_lossy(&out.stderr).contains(invalid));
            let error: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(error["error"]["code"], code, "{selector:?}");
        }
    }
    let config_dir = sb.root.join("config");
    fs::create_dir_all(&config_dir).unwrap();
    let mismatched = fs::read_to_string(config_path).unwrap().replace("/host.sock", "/other.sock");
    fs::write(config_dir.join("hosts.json"), mismatched).unwrap();
    let out = send(Some(invalid), &["-H", "local"], "must-not-arrive");
    assert!(!out.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"]["code"], "invalid_params");
    sb.json(&["--config", config_path, "session", "send", id, "operator-input", "--enter"]);
    assert_eq!(sb.json(&["--config", config_path, "session", "wait", id, "--output", "<operator-input>", "--timeout", "5"])["reason"], "output");
    assert!(!sb.json(&["--config", config_path, "session", "read", id])["text"].as_str().unwrap().contains("must-not-arrive"));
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
           "$1" run worker --bg --name=run-child --cols=97 --rows=31 --json > "$2/run.json"
           "$1" session create --name=direct-child --json -- /bin/sleep 30 > "$2/child.json"
           DDG_HOST_ID=unrelated-host "$1" session create --json -- /bin/sleep 30 > "$2/foreign.json"
           DDG_SESSION_TOKEN=invalid-test-token "$1" session create --json -- /bin/sleep 30 > "$2/fallback.json" 2> "$2/fallback.err"
           DDG_SESSION_TOKEN=invalid-test-token "$1" run worker --bg --json > "$2/run-fallback.json" 2> "$2/run-fallback.err"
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
    assert_eq!(tab["name"], "run-child");
    assert_eq!(tab["title"], "run-child");
    let pty = sb
        .ptys()
        .into_iter()
        .find(|pty| tab["id"] == pty.session_id)
        .unwrap();
    assert_eq!((pty.cols, pty.rows, pty.awaiting_initial_fit), (97, 31, false));
    let child = result("child");
    assert_eq!(child["tab"]["parent_session_id"], caller);
    assert_eq!(child["tab"]["name"], "direct-child");
    assert_eq!(child["tab"]["title"], "direct-child");
    for name in ["foreign", "fallback"] {
        let created = result(name);
        assert!(created["tab"]["id"].is_string());
        assert!(created["tab"]["parent_session_id"].is_null());
    }
    let run_fallback = result("run-fallback");
    let (_, tab) = catalog_tabs(&catalog)
        .find(|(_, tab)| tab["id"] == run_fallback["session_id"])
        .unwrap();
    assert!(tab["parent_session_id"].is_null());
    assert!(tab["name"].is_null());
    for path in ["fallback.err", "run-fallback.err"] {
        assert!(fs::read(sb.root.join(path)).unwrap().is_empty());
    }
}

#[test]
fn run_names_room_and_tab_independently_in_an_isolated_tty() {
    let sb = Sandbox::start();
    sb.json(&[
        "agent",
        "add",
        "worker",
        "--default",
        "--",
        "/bin/sh",
        "-c",
        "exec /bin/sleep 60",
        "fixture",
    ]);
    for (flags, room_name, tab_name) in [
        (&["--room-name=lab"][..], json!("lab"), Value::Null),
        (&["--name=legacy-lab"][..], Value::Null, json!("legacy-lab")),
        (
            &["--room-name=both-room", "--name=both-tab"][..],
            json!("both-room"),
            json!("both-tab"),
        ),
    ] {
        let mut argv = vec!["run", "--new-room", "--cols=97", "--rows=31"];
        argv.extend_from_slice(flags);
        argv.extend(["--", "--name=literal-argv", "--title=literal-argv"]);
        run_and_detach(sb.command(DDG), &argv);
        let after = sb.catalog();
        let new: Vec<_> = catalog_tabs(&after).collect();
        assert_eq!(new.len(), 1, "{flags:?}");
        let (room, tab) = new[0];
        assert_eq!(room["visibility"], "visible");
        assert_eq!(room["name"], room_name, "{flags:?}");
        assert_eq!(tab["name"], tab_name, "{flags:?}");
        if room_name.is_null() {
            assert!(!room["auto_name"].as_str().unwrap().is_empty());
        }
        if !tab_name.is_null() {
            assert_eq!(tab["title"], tab_name, "{flags:?}");
        }
        assert!(tab["parent_session_id"].is_null());
        assert_eq!(tab["agent_profile"], "worker");
        assert_eq!(tab["run_generation"], 1);
        assert_eq!(
            tab["executor"]["argv"],
            json!([
                "/bin/sh",
                "-c",
                "exec /bin/sleep 60",
                "fixture",
                "--name=literal-argv",
                "--title=literal-argv"
            ])
        );
        let pty = sb
            .ptys()
            .into_iter()
            .find(|pty| tab["id"] == pty.session_id)
            .unwrap();
        // Controlling attach resizes the PTY independently of its launch dimensions.
        assert!(!pty.awaiting_initial_fit);
        sb.json(&["room", "close", room["id"].as_str().unwrap()]);
    }
}

// Only the disposable host's PTY emits its credential, to a private file, never to its screen.
fn fixture_parent(sb: &Sandbox) -> (String, String, String) {
    let path = sb.root.join("fixture-credential");
    let parent = sb.json(&[
        "room", "create", "--name=parent-room", "--", "/bin/sh", "-c",
        r#"set -e; umask 077; printf '%s' "$DDG_SESSION_TOKEN" > "$1"; printf 'FIXTURE_READY\n'; exec /bin/sleep 60"#,
        "fixture", path.to_str().unwrap(),
    ]);
    let id = parent["room"]["tabs"][0]["id"].as_str().unwrap();
    assert_eq!(
        sb.json(&[
            "session",
            "wait",
            id,
            "--output",
            "FIXTURE_READY",
            "--timeout",
            "5"
        ])["reason"],
        "output"
    );
    let token = fs::read_to_string(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(!token.is_empty());
    (
        parent["room"]["id"].as_str().unwrap().into(),
        id.into(),
        token,
    )
}

#[test]
fn named_run_keeps_default_explicit_and_parent_placement() {
    let sb = Sandbox::start();
    sb.json(&[
        "agent",
        "add",
        "worker",
        "--default",
        "--",
        "/bin/sleep",
        "60",
    ]);
    let bg = sb.json(&["run", "--bg", "--name=owner-bg"]);
    assert_eq!(bg["background"], true);
    let bg_id = bg["session_id"].as_str().unwrap();
    let catalog = sb.catalog();
    let (room, tab) = catalog_tabs(&catalog)
        .find(|(_, tab)| tab["id"] == bg_id)
        .unwrap();
    assert_eq!(room["visibility"], "hidden");
    assert_eq!(tab["name"], "owner-bg");
    assert!(tab["parent_session_id"].is_null());
    let pty = sb
        .ptys()
        .into_iter()
        .find(|pty| pty.session_id == bg_id)
        .unwrap();
    assert_eq!(
        (pty.cols, pty.rows, pty.awaiting_initial_fit),
        (80, 24, true)
    );
    sb.json(&["session", "close", bg_id]);

    run_and_detach(sb.command(DDG), &["run", "--name=standalone"]);
    let catalog = sb.catalog();
    let (standalone, tab) = catalog_tabs(&catalog).next().unwrap();
    assert_eq!(standalone["visibility"], "visible");
    assert!(standalone["name"].is_null());
    assert_eq!(tab["name"], "standalone");
    assert!(tab["parent_session_id"].is_null());
    let destination = standalone["id"].as_str().unwrap();
    let host = sb.json(&["machine", "test", "local"]);
    let (parent_room, parent, token) = fixture_parent(&sb);
    for (placement, name, room) in [
        (&["--room", destination][..], "explicit", Some(destination)),
        (&[][..], "sibling", Some(parent_room.as_str())),
        (
            &["--new-room", "--room-name=child-room"][..],
            "promoted-child",
            None,
        ),
    ] {
        let mut cmd = sb.command(DDG);
        cmd.env("DDG_HOST_ID", host["host_id"].as_str().unwrap())
            .env("DDG_SESSION_ID", &parent)
            .env("DDG_SESSION_TOKEN", &token);
        let mut argv = vec!["run", "--name", name];
        argv.extend_from_slice(placement);
        run_and_detach(cmd, &argv);
        let after = sb.catalog();
        let (actual_room, tab) = catalog_tabs(&after)
            .find(|(_, tab)| tab["name"] == name)
            .unwrap();
        assert_eq!(tab["parent_session_id"], parent);
        assert_eq!(tab["agent_profile"], "worker");
        assert_eq!(actual_room["visibility"], "visible");
        if let Some(room) = room {
            assert_eq!(actual_room["id"], room);
        } else {
            assert_eq!(actual_room["name"], "child-room");
        }
    }
}

#[test]
fn named_invalid_and_all_revoked_creates_fail_without_pty_or_token_echo() {
    let sb = Sandbox::start();
    let host = sb.json(&["machine", "test", "local"]);
    let (_, parent, revoked) = fixture_parent(&sb);
    sb.json(&["session", "close", &parent]);
    sb.json(&[
        "agent",
        "add",
        "worker",
        "--default",
        "--",
        "/bin/sleep",
        "60",
    ]);
    let get_ids = || {
        sb.ptys()
            .into_iter()
            .map(|pty| pty.pty_id)
            .collect::<BTreeSet<_>>()
    };
    let before = get_ids();
    let catalog = sb.catalog();
    for (mode, token, code) in [
        ("--background", "invalid-fixture-token", "token_invalid"),
        ("--background", "", "token_invalid"),
        ("--tab", "invalid-fixture-token", "token_invalid"),
        ("--modal", revoked.as_str(), "token_revoked"),
    ] {
        let out = sb.command(DDG).env("DDG_HOST_ID", host["host_id"].as_str().unwrap())
            .env("DDG_SESSION_ID", &parent).env("DDG_HOST_SOCK", sb.root.join("run/host.sock"))
            .env("DDG_SESSION_TOKEN", token).args(["--json", "run", mode]).output().unwrap();
        assert!(!out.status.success(), "{mode}");
        assert!(out.stdout.is_empty());
        if !token.is_empty() {
            assert!(!String::from_utf8_lossy(&out.stderr).contains(token));
        }
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["error"]["code"], code, "{mode}: {error}");
        assert_eq!(get_ids(), before);
        assert_eq!(sb.catalog(), catalog);
    }
    for (token, code, options, message) in [
        (
            "invalid-fixture-token",
            "token_invalid",
            &["--name=worker"][..],
            "invalid session token; rerun from an operator shell",
        ),
        (
            "invalid-fixture-token",
            "token_invalid",
            &["--name="][..],
            "invalid session token; rerun from an operator shell",
        ),
        (
            revoked.as_str(),
            "token_revoked",
            &["--name=worker"][..],
            "session token revoked",
        ),
        (
            revoked.as_str(),
            "token_revoked",
            &[][..],
            "session token revoked",
        ),
    ] {
        for (command, tail) in [
            (&["session", "create"][..], &["--", "/bin/sleep", "60"][..]),
            (&["run", "--bg"][..], &[][..]),
        ] {
            let output = sb
                .command(DDG)
                .env("DDG_HOST_ID", host["host_id"].as_str().unwrap())
                .env("DDG_SESSION_TOKEN", token)
                .arg("--json")
                .args(command)
                .args(options)
                .args(tail)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{command:?} {options:?}");
            assert!(output.stdout.is_empty());
            assert!(
                !String::from_utf8_lossy(&output.stderr).contains(token),
                "credential leaked"
            );
            let err: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(err["error"], json!({"code": code, "message": message}));
            assert_eq!(get_ids(), before, "failed create must not spawn a PTY");
            assert_eq!(
                sb.catalog(),
                catalog,
                "failed create must not alter the catalog"
            );
        }
    }
    let background = sb.json(&["run", "--background"]);
    assert_eq!(background["background"], true);
    sb.json(&["session", "close", background["session_id"].as_str().unwrap()]);
}

#[test]
fn naming_help_matches_embedded_migration_manual() {
    let sb = Sandbox::new();
    let help = sb.checked(&["--help"]);
    let skill = sb.checked(&["--skill", "all"]);
    for contract in [
        "tab_create_name_v1",
        "ddg run pi --new-room --name lab",
        "ddg run pi --new-room --room-name lab",
        "--new-room [--room-name <room>]",
        "[--name <name>]",
        "initial terminal title",
        "has no naming option",
        "room create [--name <name>]",
        "session move <session_id> (--room <room_id> | --new-room [name])",
    ] {
        assert!(help.contains(contract), "missing from help: {contract}");
        assert!(skill.contains(contract), "missing from skill: {contract}");
    }
    assert!(!help.contains("--title"));
    assert!(!skill.contains("--title"));
    assert!(!help.contains("--new-room [--name <name>]"));
}

#[test]
fn readonly_tty_fits_only_operator_sessions_launched_without_a_size() {
    let sb = Sandbox::start();
    for explicit in [false, true] {
        let mut args = vec!["session", "create", "--background"];
        if explicit {
            args.extend(["--cols", "80", "--rows", "24"]);
        }
        args.extend([
            "--",
            "/bin/sh",
            "-c",
            "stty -echo; while read line; do printf 'actual '; stty size; done",
        ]);
        let created = sb.json(&args);
        assert!(created["tab"]["parent_session_id"].is_null());
        let id = created["tab"]["id"].as_str().unwrap();
        let (mut master, slave) = tty_pair();
        let size = libc::winsize {
            ws_col: 132,
            ws_row: 40,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size) },
            0
        );
        let mut viewer = Process(
            sb.command(DDG)
                .args(["session", "attach", id, "--readonly"])
                .stdin(slave.try_clone().unwrap())
                .stdout(slave.try_clone().unwrap())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        eventually(|| (termios(&slave).c_lflag & libc::ICANON == 0).then_some(()));
        sb.json(&["session", "send", id, "size", "--enter"]);
        let expected = if explicit {
            "actual 24 80"
        } else {
            "actual 40 132"
        };
        eventually(|| {
            sb.json(&["session", "read", id])["text"]
                .as_str()
                .unwrap()
                .contains(expected)
                .then_some(())
        });
        master.write_all(b"\x1d").unwrap();
        assert!(eventually(|| viewer.0.try_wait().unwrap()).success());
    }
}

#[test]
fn authenticated_children_inherit_unspecified_pty_axes() {
    let sb = Sandbox::start();
    let probe = "printf 'actual '; stty size; read stop";
    sb.json(&["agent", "add", "size-probe", "--", "/bin/sh", "-c", probe]);
    let parent = sb.json(&[
        "session",
        "create",
        "--cols",
        "132",
        "--rows",
        "43",
        "--",
        "/bin/sh",
        "-c",
        r#"set -e
           "$1" session create --json -- /bin/sh -c "$3" > "$2/inherited.json"
           "$1" run size-probe --bg --cols 100 --json </dev/null > "$2/override.json" 2> "$2/override.err"
           printf 'CHILDREN_CREATED\n'
           read stop"#,
        "ddg-test",
        DDG,
        sb.root.to_str().unwrap(),
        probe,
    ]);
    let parent_id = parent["tab"]["id"].as_str().unwrap();
    assert_eq!(
        sb.json(&[
            "session",
            "wait",
            parent_id,
            "--output",
            "CHILDREN_CREATED",
            "--timeout",
            "5"
        ])["reason"],
        "output"
    );
    let result =
        |name| -> Value { serde_json::from_slice(&fs::read(sb.root.join(name)).unwrap()).unwrap() };
    let inherited = result("inherited.json");
    let overridden = result("override.json");
    assert_eq!(inherited["tab"]["parent_session_id"], parent_id);
    for (id, expected) in [
        (&inherited["tab"]["id"], "actual 43 132"),
        (&overridden["session_id"], "actual 43 100"),
    ] {
        assert_eq!(
            sb.json(&[
                "session",
                "wait",
                id.as_str().unwrap(),
                "--output",
                expected,
                "--timeout",
                "5",
            ])["reason"],
            "output",
            "wrong PTY size for {id}: expected {expected}"
        );
    }
}

#[test]
fn wait_output_leaves_child_viewport_unchanged() {
    let sb = Sandbox::start();
    let parent = sb.background(
        r#"set -e
           "$1" session create --cols 132 --rows 40 --json -- /bin/sh -c \
               'stty -echo; printf "SIZE_READY\n"; while read line; do printf "actual "; stty size; done' > "$2/child.json"
           printf 'CHILD_CREATED\n'
           read stop"#,
        &[DDG, sb.root.to_str().unwrap()],
    );
    let parent_id = parent["tab"]["id"].as_str().unwrap();
    assert_eq!(
        sb.json(&[
            "session",
            "wait",
            parent_id,
            "--output",
            "CHILD_CREATED",
            "--timeout",
            "5"
        ])["reason"],
        "output"
    );
    let child: Value =
        serde_json::from_slice(&fs::read(sb.root.join("child.json")).unwrap()).unwrap();
    let id = child["tab"]["id"].as_str().unwrap();
    assert_eq!(child["tab"]["parent_session_id"], parent_id);
    assert_eq!(
        sb.json(&[
            "session",
            "wait",
            id,
            "--output",
            "SIZE_READY",
            "--timeout",
            "5"
        ])["reason"],
        "output"
    );
    // A missing pattern forces wait to attach, even when a screen snapshot is available.
    assert_eq!(
        sb.json(&[
            "session",
            "wait",
            id,
            "--output",
            "NEVER_PRINTED",
            "--timeout",
            "1"
        ])["reason"],
        "timeout"
    );
    sb.json(&["session", "send", id, "size", "--enter"]);
    let screen = eventually(|| {
        let screen = sb.json(&["session", "read", id]);
        screen["text"]
            .as_str()
            .filter(|s| s.contains("actual "))
            .map(str::to_owned)
    });
    assert!(screen.contains("actual 40 132"), "unexpected child PTY size: {screen}");
}

#[test]
fn plugin_management_needs_both_ttys_before_boot_or_contact() {
    let sb = Sandbox::new();
    fs::create_dir_all(&sb.root).unwrap();
    // If an invalid config is read, or boot is attempted, the error won't be approval_required.
    let config = sb.root.join("bad.json");
    fs::write(&config, "not json").unwrap();
    for (op, target) in [
        ("link", "nonexistent"),
        ("trust", "demo"),
        ("reload", "demo"),
        ("revoke", "demo"),
        ("unlink", "demo"),
        ("install", "acme/demo@v1"),
        ("uninstall", "demo"),
    ] {
        for tty_on in [None, Some("stdin"), Some("stderr")] {
            let (mut master, slave) = tty_pair();
            let mut cmd = sb.command(DDG);
            cmd.args([
                "--json",
                "plugin",
                op,
                target,
                "--config",
                config.to_str().unwrap(),
            ]);
            if tty_on == Some("stdin") {
                cmd.stdin(Stdio::from(slave.try_clone().unwrap()));
            }
            if tty_on == Some("stderr") {
                cmd.stderr(Stdio::from(slave.try_clone().unwrap()));
            }
            let out = cmd.output().unwrap();
            assert!(!out.status.success(), "{op} with {tty_on:?}");
            assert!(out.stdout.is_empty());
            let error: Value = if tty_on == Some("stderr") {
                assert_eq!(
                    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
                    0
                );
                let mut buf = String::new();
                BufReader::new(&mut master).read_line(&mut buf).unwrap();
                serde_json::from_str(&buf).unwrap()
            } else {
                serde_json::from_slice(&out.stderr).unwrap()
            };
            assert_eq!(error["error"]["code"], "approval_required");
        }
    }
    assert_eq!(fs::read_dir(&sb.root).unwrap().count(), 1);
    assert!(!sb.root.join("state").exists());
    assert!(!sb.root.join("run").exists());
}

fn plugin_tty(
    sb: &Sandbox,
    argv: &[&str],
    prompt: &str,
    answer: &str,
    before_answer: impl FnOnce(),
) -> (String, Output) {
    plugin_tty_command(sb.command(DDG).args(argv), prompt, answer, before_answer)
}

fn plugin_tty_command(
    cmd: &mut Command,
    prompt: &str,
    answer: &str,
    before_answer: impl FnOnce(),
) -> (String, Output) {
    let (mut master, slave) = tty_pair();
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    let mut child = Process(
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let drain = |master: &mut File, text: &mut Vec<u8>| {
        let mut bytes = [0; 4096];
        loop {
            match master.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => text.extend_from_slice(&bytes[..n]),
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.raw_os_error() == Some(libc::EIO) =>
                {
                    break;
                }
                Err(e) => panic!("PTY read: {e}"),
            }
        }
    };
    let mut text = Vec::new();
    if !prompt.is_empty() {
        eventually(|| {
            drain(&mut master, &mut text);
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "{}",
                String::from_utf8_lossy(&text)
            );
            String::from_utf8_lossy(&text)
                .contains(prompt)
                .then_some(())
        });
        before_answer();
        master.write_all(answer.as_bytes()).unwrap();
    }
    let status = eventually(|| child.0.try_wait().unwrap());
    drain(&mut master, &mut text);
    let mut stdout = Vec::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    (
        String::from_utf8(text).unwrap(),
        Output {
            status,
            stdout,
            stderr: Vec::new(),
        },
    )
}

#[test]
fn plugin_approval_reviews_full_fields_cas_and_replacement() {
    use sha2::{Digest, Sha256};
    let sb = Sandbox::start();
    let dir = sb.root.join("mutable\n\u{202e}");
    fs::create_dir(&dir).unwrap();
    let backend = include_str!("../../ddg-agents-host/examples/demo_plugin.py");
    let spec = json!({"name":"demo", "version":"0.1.0", "protocol_version":2, "methods":["ext.demo.echo","ext.demo.room_count","ext.demo.try_forbidden_write","ext.demo.crash"], "command":["python3", "./demo.py", "bad\n\u{202e}\x1b[31m"], "capabilities":["host_read"]});
    fs::write(dir.join("demo.py"), backend).unwrap();
    let manifest_path = dir.join("plugin.json");
    let spec_bytes = serde_json::to_vec(&spec).unwrap();
    fs::write(&manifest_path, &spec_bytes).unwrap();
    let link = ["--json", "plugin", "link", dir.to_str().unwrap()];
    let prompt = "Approve and activate? [y/N]";
    let (review, failed) = plugin_tty(&sb, &link, prompt, "y\n", || {
        fs::write(&manifest_path, [&spec_bytes[..], b"\n"].concat()).unwrap();
    });
    assert!(!failed.status.success());
    assert!(review.contains("manifest_changed"), "{review}");
    assert!(review.contains(&format!("{:x}", Sha256::digest(&spec_bytes))));
    assert!(review.contains(r"bad\n\u202e\u001b[31m"));
    assert!(!review.contains(['\u{202e}', '\x1b']));
    assert!(review.contains("same OS user (UID)") && review.contains("Mutable development link"));
    assert_eq!(
        sb.json(&["plugin", "ls", "-H", "all"])["hosts"][0]["plugins"],
        json!([])
    );

    let (review, approved) = plugin_tty(&sb, &link, prompt, "y\n", || {});
    assert!(approved.status.success(), "{review}");
    let out = sb
        .command(DDG)
        .args(["--json", "plugin", "call", "ext.demo.echo", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = Process(out);
    child
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"text":"noninteractive\u202e\n\u001b"}"#)
        .unwrap();
    let status = eventually(|| child.0.try_wait().unwrap());
    let mut stdout = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(status.success());
    assert_eq!(stdout.lines().count(), 1);
    assert!(!stdout.contains(['\u{202e}', '\x1b']));
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["echo"],
        "noninteractive\u{202e}\n\x1b"
    );
    assert_eq!(
        sb.json(&["plugin", "inspect", "demo"])["plugin"]["status"],
        "running"
    );
    sb.error(
        &[
            "plugin",
            "call",
            "ext.demo.echo",
            "--params",
            "{}",
            "--stdin",
        ],
        "invalid_params",
    );

    let replacement = sb.root.join("replacement");
    fs::create_dir(&replacement).unwrap();
    let v2 = json!({"name":"demo", "version":"0.2.0", "protocol_version":2,
    "command":["python3", "./demo.py"], "capabilities":["host_read", "ui_badge"],
    "subscriptions":["tab"], "methods":["ext.demo.echo"], "actions":[
        {"kind":"rpc", "id":"echo", "label":"Echo", "scope":"host", "method":"ext.demo.echo", "default_params":{"text":"review\n\u{202e}"}},
        {"kind":"tui", "id":"view", "label":"View", "scope":"room", "mode":"overlay", "argv":["python3","tui\nargv"]}
    ]});
    fs::write(replacement.join("plugin.json"), v2.to_string()).unwrap();
    let replace = ["--json", "plugin", "link", replacement.to_str().unwrap()];
    let (review, rejected) = plugin_tty(&sb, &replace, "retype \"demo\"", "demo \n", || {});
    assert!(!rejected.status.success());
    for text in [
        "Old source",
        "New source",
        "Old capabilities",
        "New capabilities",
        "ui_badge",
        "Subscriptions: [\"tab\"]",
        r#""default_params":{"text":"review\n\u202e"}"#,
        r#""argv":["python3","tui\nargv"]"#,
        r#""mode":"overlay""#,
        "approval_rejected",
    ] {
        assert!(review.contains(text), "missing {text:?} in {review}");
    }
    let (review, accepted_name) = plugin_tty(&sb, &replace, "retype \"demo\"", "demo\n", || {});
    assert!(
        !accepted_name.status.success(),
        "fixture backend is intentionally missing"
    );
    assert!(!review.contains("approval_rejected"), "{review}");
    assert_eq!(
        sb.json(&[
            "plugin",
            "call",
            "ext.demo.echo",
            "--params",
            r#"{"text":"still running"}"#
        ])["echo"],
        "still running"
    );

    fs::write(
        dir.join("demo.py"),
        backend.replace("params.get(\"text\", \"\")", "\"reloaded\""),
    )
    .unwrap();
    let (review, reloaded) = plugin_tty(&sb, &["plugin", "reload", "demo"], "", "", || {});
    assert!(reloaded.status.success(), "{review}");
    assert_eq!(
        sb.json(&["plugin", "call", "ext.demo.echo"])["echo"],
        "reloaded"
    );
    let (review, unlinked) = plugin_tty(&sb, &["plugin", "unlink", "demo"], "", "", || {});
    assert!(unlinked.status.success(), "{review}");
    assert!(dir.join("demo.py").exists());
}

#[test]
fn plugin_trust_freezes_approved_bytes_and_aborts_rejected_stage() {
    let sb = Sandbox::start();
    let dir = sb.root.join("plugins/manual");
    fs::create_dir_all(&dir).unwrap();
    let backend = include_str!("../../ddg-agents-host/examples/demo_plugin.py");
    let script = dir.join("demo.py");
    fs::write(&script, backend).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        concat!("name='demo'\nversion='0.1.0'\nprotocol_version=2\ncommand=['python3', './demo.py']\n",
            "methods=['ext.demo.echo','ext.demo.room_count','ext.demo.try_forbidden_write','ext.demo.crash']\n"),
    )
    .unwrap();
    let args = ["plugin", "trust", "demo"];
    let prompt = "Approve and activate? [y/N]";
    let staging = sb.root.join("state/plugins/staging");
    assert_eq!(
        sb.json(&["plugin", "inspect", "demo"])["plugin"]["status"],
        "unapproved"
    );
    let (review, rejected) = plugin_tty(&sb, &args, prompt, "n\n", || {
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 1);
    });
    assert!(!rejected.status.success(), "{review}");
    let digest = review
        .lines()
        .find_map(|line| line.strip_prefix("Package tree SHA256: "))
        .unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    let (review, approved) = plugin_tty(&sb, &args, prompt, "y\n", || {
        fs::write(&script, "raise RuntimeError('unapproved source')\n").unwrap();
    });
    assert!(approved.status.success(), "{review}");
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    assert_eq!(
        sb.json(&[
            "plugin",
            "call",
            "ext.demo.echo",
            "--params",
            r#"{"text":"frozen"}"#
        ])["echo"],
        "frozen"
    );
    let (review, revoked) = plugin_tty(&sb, &["plugin", "revoke", "demo"], "", "", || {});
    assert!(revoked.status.success(), "{review}");
    assert_eq!(
        sb.json(&["plugin", "inspect", "demo"])["plugin"]["status"],
        "revoked"
    );
    let (review, uninstalled) = plugin_tty(&sb, &["plugin", "uninstall", "demo"], "", "", || {});
    assert!(uninstalled.status.success(), "{review}");
    assert_eq!(sb.json(&["plugin", "inspect", "demo"])["plugin"]["status"], "unapproved");
    assert!(script.exists());
}

#[test]
fn plugin_v2_example_keeps_interleaved_calls_and_refreshes_out_of_order() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../ddg-agents-host/examples/visible_demo/watch.py");
    let sb = Sandbox::new();
    let mut child = Process(
        sb.command("python3")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let call = |id| json!({"id":id,"method":"ext.visible_demo.state"});
    let activity = |instance_gen, event_seq, run_generation, activity_seq, state: &str| {
        json!({
            "method":"plugin.event", "params":{"type":"agent_status_changed", "host_id":"host-1",
            "instance_gen":instance_gen, "event_seq":event_seq, "tab_id":"ses_1", "room_id":"rm_1",
            "run_generation":run_generation, "activity_seq":activity_seq,"seen_seq":0,"state":state}
        })
    };
    let notice = |seq, reason: &str| {
        json!({"method":"plugin.event", "params":{
            "type":"state_resync_required", "instance_gen":7,"event_seq":seq,"reason":reason}
        })
    };
    let snap = |id: &str, event_seq, state: &str| {
        json!({"id":id,"result":{
            "instance_gen":7,"event_seq":event_seq,"catalog":{"rooms":[{
                "id":"rm_1","tabs":[{"id":"ses_1","run_generation":2}]}]},
            "activities":[{"tab_id":"ses_1","room_id":"rm_1","run_generation":2,
                "state":state,"activity_seq":event_seq,"seen_seq":0}]}
        })
    };
    let mut input = child.0.stdin.take().unwrap();
    for message in [
        json!({"id":1,"method":"plugin.hello","params":{"protocol_version":2,
            "instance_gen":7,"subscribed_topics":["room","tab","agent_status"]}}),
        notice(10, "initial"),
        activity(7, 12, 2, 12, "done"),
        call(2),
        snap("snapshot-1", 10, "working"),
        activity(7, 11, 2, 11, "working"),
        activity(6, 90, 2, 90, "working"),
        call(3),
        snap("snapshot-2", 12, "done"),
        activity(7, 13, 1, 90, "working"),
        call(4),
        notice(16, "overflow"),
        call(5),
        snap("snapshot-3", 16, "working"),
        call(6),
    ] {
        let mut wire = message;
        wire["jsonrpc"] = json!("2.0");
        writeln!(input, "{wire}").unwrap();
    }
    drop(input);
    let result = finish(child);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let requests: Vec<_> = lines
        .iter()
        .filter(|l| l["method"] == "host.visible_state_get")
        .map(|l| l["id"].as_str().unwrap())
        .collect();
    assert_eq!(requests, ["snapshot-1", "snapshot-2", "snapshot-3"]);
    let result = |id| &lines.iter().find(|line| line["id"] == id).unwrap()["result"];
    assert_eq!(result(2)["ready"], false);
    assert_eq!(result(3)["event_seq"], 12);
    assert_eq!(result(3)["activities"][0]["state"], "done");
    assert_eq!(result(4)["event_seq"], 12);
    assert_eq!(result(4)["ready"], true);
    assert_eq!(result(5)["ready"], false);
    assert_eq!(result(6)["event_seq"], 16);
    assert_eq!(result(6)["ready"], true);
}

#[test]
fn old_host_prepare_is_aborted_without_showing_the_approval_prompt() {
    use std::os::unix::net::UnixListener;
    let sb = Sandbox::new();
    let run = sb.root.join("run");
    fs::create_dir_all(&run).unwrap();
    let socket = UnixListener::bind(run.join("host-admin.sock")).unwrap();
    socket.set_nonblocking(true).unwrap();
    for protocol in [None, Some(1)] {
        std::thread::scope(|scope| {
            let fixture = scope.spawn(|| {
                for method in ["admin.plugin_trust_prepare", "admin.plugin_stage_abort"] {
                    let stream = eventually(|| match socket.accept() {
                        Ok((stream, _)) => Some(stream),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
                        Err(e) => panic!("{e}"),
                    });
                    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], method);
                    let result = if method.ends_with("trust_prepare") {
                        let mut manifest = json!({"name":"legacy","version":"1","command":["./legacy"]});
                        if let Some(version) = protocol {
                            manifest["protocol_version"] = json!(version);
                        }
                        json!({"stage_id":"stg_fixture","manifest":manifest,"package_tree_sha256":"a".repeat(64),
                               "old_state":{"kind":"absent"}})
                    } else {
                        assert_eq!(request["params"]["stage_id"], "stg_fixture");
                        json!({"ok":true})
                    };
                    writeln!(reader.get_mut(), "{}", json!({"jsonrpc":"2.0","id":request["id"],"result":result})).unwrap();
                }
            });
            let (text, output) = plugin_tty(&sb, &["plugin", "trust", "legacy"], "", "", || {});
            fixture.join().unwrap();
            assert!(!output.status.success());
            assert!(text.contains("unsupported_plugin_protocol"), "{text}");
            assert!(!text.contains("Approve and activate?"), "{text}");
        });
    }
}
