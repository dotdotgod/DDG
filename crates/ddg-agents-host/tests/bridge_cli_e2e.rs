#![cfg(unix)]

mod common;

use common::{HostSandbox, eventually, git_repo};
use ddg_agents_proto::host::RoomCreateResult;
use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn skill_flags_work_without_session_environment_and_reject_tokens() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ddg-host"))
            .args(args)
            .env_remove("DDG_SESSION_TOKEN")
            .env_remove("DDG_HOST_SOCK")
            .output()
            .unwrap()
    };
    for flag in ["--skill", "--skills"] {
        let output = run(&[flag]);
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, include_bytes!("../src/SKILL.md"));
        let skill = String::from_utf8(output.stdout).unwrap();
        assert!(skill.contains("[--name <name>]"));
        assert!(!skill.contains("--title"));
        for args in [&[flag, "--token", "secret"][..], &["--token=secret", flag]] {
            let output = run(args);
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let err = String::from_utf8(output.stderr).unwrap();
            assert!(err.contains("--token is not allowed") && !err.contains("secret"));
        }
    }
}

#[test]
fn named_bridge_create_does_not_send_rpc_to_an_older_host() {
    use ddg_agents_proto::frame::read_frame;
    use ddg_agents_proto::rpc::{Request, Response};
    use ddg_agents_proto::terminal::PROTOCOL_VERSION;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::process::Stdio;
    use std::time::Duration;

    let sb = HostSandbox::new("old-bridge");
    let socket = sb.run.join("old.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ddg-host"));
    sb.configure(&mut command);
    let child = command
        .args(["session", "create", "--name="])
        .env("DDG_HOST_SOCK", &socket)
        .env("DDG_SESSION_TOKEN", "fixture-only")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (stream, _) = eventually(|| match listener.accept() {
        Ok(peer) => Some(peer),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(e) => panic!("fixture accept: {e}"),
    });
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let hello: Request = serde_json::from_str(&line).unwrap();
    assert_eq!(hello.method, "hello");
    let response = Response::ok(hello.id, json!({
        "protocol_version":PROTOCOL_VERSION, "host_id":"older-fixture-host",
        "boot_generation":1, "conn_id":1, "features":[],
    }));
    writeln!(reader.get_mut(), "{}", json!(response)).unwrap();
    assert!(read_frame(&mut reader).unwrap().is_none(), "named RPC leaked to old host");

    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("TAB_CREATE_NAME_UNSUPPORTED"), "{error}");
    assert!(!error.contains("fixture-only"));
}

#[test]
fn shell_uses_injected_environment_to_run_bridge_commands() {
    let mut sb = HostSandbox::new("cli-e2e");
    sb.start_host();
    let mut host = sb.connect();
    let script = r#"
exec 2> "$OUT/stderr"
trap 'echo failed > "$OUT/done"' EXIT
set -eu
: "${DDG_SESSION_ID:?}" "${DDG_ROOM_ID:?}" "${DDG_HOST_ID:?}" "${DDG_SESSION_TOKEN:?}"
test -S "$DDG_HOST_SOCK" && test -S "$DDG_TERMINAL_SOCK"
"$BRIDGE" host list > "$OUT/hosts"
"$BRIDGE" msg recv --max 1 --wait-ms 10 > "$OUT/empty"
printf '%s' 'hello from stdin' | "$BRIDGE" msg send --to "$DDG_SESSION_ID" --stdin > "$OUT/send"
"$BRIDGE" msg recv > "$OUT/inbox"
"$BRIDGE" msg send "$DDG_SESSION_ID" 'streamed' > /dev/null
"$BRIDGE" msg subscribe > "$OUT/subscription" &
sub=$!
for n in 1 2 3 4 5 6 7 8 9 10; do
    test ! -s "$OUT/subscription" || break
    sleep 0.1
done
kill "$sub"
wait "$sub" || true
test -s "$OUT/subscription"
"$BRIDGE" session create --host local --cwd "$OUT" --name 'Bridge alias' -- /bin/sh -c 'read input; printf "REPLIED:%s\n" "$input"; exec cat' > "$OUT/create"
id=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["session"]["session_id"])' < "$OUT/create")
"$BRIDGE" session list --include-hidden > "$OUT/list"
printf 'cli write' | "$BRIDGE" session write "$id" --stdin --enter --expect-gen 1 > "$OUT/write"
for n in 1 2 3 4 5 6 7 8 9 10; do
    "$BRIDGE" session screen "$id" --lines 10 --max-bytes 4096 > "$OUT/screen"
    grep -q 'REPLIED:cli write' "$OUT/screen" && break
    sleep 0.1
done
"$BRIDGE" session move "$id" --new-room 'promoted' > "$OUT/move"
"$BRIDGE" session restart "$id" > "$OUT/restart"
"$BRIDGE" session close "$id" > "$OUT/close"
trap - EXIT
echo ok > "$OUT/done"
"#;
    let room: RoomCreateResult = host
        .call(
            "host.room_create",
            json!({
                "cols": 80, "rows": 24,
                "executor": {"kind":"command", "argv":["/bin/sh", "-c", script],
                    "env": {"BRIDGE":env!("CARGO_BIN_EXE_ddg-host"), "OUT":sb.space}},
            }),
        )
        .unwrap();
    let status = eventually(|| {
        fs::read_to_string(sb.space.join("done"))
            .ok()
            .filter(|s| !s.is_empty())
    });
    assert_eq!(
        status.trim(),
        "ok",
        "{}",
        fs::read_to_string(sb.space.join("stderr")).unwrap()
    );
    let read = |name| -> Value {
        serde_json::from_slice(&fs::read(sb.space.join(name)).unwrap()).unwrap()
    };
    let id = &room.room.tabs[0].id;
    assert_eq!(fs::read_to_string(sb.space.join("empty")).unwrap(), "[]\n");
    assert_eq!(read("hosts")["hosts"][0]["host_id"], host.hello["host_id"]);
    assert_eq!(read("inbox")[0]["from_session_id"], *id);
    assert_eq!(read("inbox")[0]["data_b64"], "aGVsbG8gZnJvbSBzdGRpbg==");
    assert_eq!(read("subscription")["data_b64"], "c3RyZWFtZWQ=");
    let created = read("create");
    assert_eq!(created["session"]["title"], "Bridge alias");
    assert_eq!(created["session"]["name"], "Bridge alias");
    assert_eq!(read("move")["session"]["name"], "Bridge alias");
    assert_eq!(read("restart")["session"]["name"], "Bridge alias");
    assert_eq!(created["session"]["visibility"], "hidden");
    assert_eq!(read("list")["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(read("write")["byte_len"], 10);
    assert!(
        read("screen")["text"]
            .as_str()
            .unwrap()
            .contains("REPLIED:cli write")
    );
    assert_eq!(read("move")["session"]["visibility"], "visible");
    assert_eq!(read("restart")["session"]["run_generation"], 2);
    assert_eq!(read("close")["removed_room"], false);
    let moved = read("move");
    let room_id = moved["session"]["room_id"].as_str().unwrap();
    let catalog = host.catalog().catalog;
    let retained = catalog
        .rooms
        .iter()
        .find(|room| room.id == room_id)
        .unwrap();
    assert_eq!(retained.name.as_deref(), Some("promoted"));
    assert!(retained.tabs.is_empty());
}

#[test]
fn bridge_parser_rejects_manual_repository_commands() {
    for (verb, extra) in [("attach", ["--label", "name", "/repo"]), ("detach", ["--repo", "repo_0000000000000000", ""])] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ddg-host"))
            .args(["repo", verb, "--room", "rm_00000000000000000000000001"])
            .args(extra.into_iter().filter(|arg| !arg.is_empty())).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("usage: ddg-host"));
    }
}

#[test]
fn same_host_worktree_cli_uses_injected_token_and_scopes_its_child() {
    let mut sb = HostSandbox::new("cli-worktrees");
    let root = sb.space.canonicalize().unwrap();
    let repo = root.join("test repo");
    let worktree = root.join("한 글 worktree");
    git_repo(&repo);
    sb.start_host();
    let mut host = sb.connect();
    let script = r#"
exec 2> "$OUT/stderr"
trap 'echo failed > "$OUT/done"' EXIT
set -eu
for attempt in $(seq 1 100); do
    "$BRIDGE" worktree ls --room "$DDG_ROOM_ID" > "$OUT/initial"
    repo_id=$(python3 -c 'import json,sys; repo=json.load(sys.stdin).get("repo"); print(repo["repo_id"] if repo else "")' < "$OUT/initial")
    [ -z "$repo_id" ] || break
    sleep 0.05
done
[ -n "$repo_id" ]
if "$BRIDGE" session create --room "$DDG_ROOM_ID" --repo "$repo_id" --worktree "$REPO" -- /bin/cat > "$OUT/invalid" 2> "$OUT/main-scope-error"; then exit 1; fi
if "$BRIDGE" worktree rm --room "$DDG_ROOM_ID" --repo "$repo_id" --force-level 2 "$REPO" > "$OUT/invalid" 2> "$OUT/main-remove-error"; then exit 1; fi
"$BRIDGE" worktree add --room "$DDG_ROOM_ID" --repo "$repo_id" --detach HEAD "$WORKTREE" > "$OUT/added"
"$BRIDGE" worktree ls --room "$DDG_ROOM_ID" > "$OUT/list"
if "$BRIDGE" worktree ls --room "$DDG_ROOM_ID" --repo "$repo_id" > "$OUT/invalid"; then exit 1; fi
"$BRIDGE" session create --room "$DDG_ROOM_ID" --repo "$repo_id" --worktree "$WORKTREE" --name "Scoped alias" -- /bin/cat > "$OUT/child"
"$BRIDGE" worktree rm --room "$DDG_ROOM_ID" --repo "$repo_id" "$WORKTREE" > "$OUT/removed"
if "$BRIDGE" worktree ls --room "$DDG_ROOM_ID" --host another-host > "$OUT/invalid"; then exit 1; fi
if "$BRIDGE" session create --room "$DDG_ROOM_ID" --repo "$repo_id" --worktree "$WORKTREE" --host another-host > "$OUT/invalid"; then exit 1; fi
if env -u DDG_SESSION_TOKEN "$BRIDGE" worktree ls --room "$DDG_ROOM_ID" > "$OUT/invalid"; then exit 1; fi
trap - EXIT
echo ok > "$OUT/done"
"#;
    let made: RoomCreateResult = host.call("host.room_create", json!({"cols":80,"rows":24,"space_cwd":repo,
        "executor":{"kind":"command","argv":["/bin/sh","-c",script],"env":{
            "BRIDGE":env!("CARGO_BIN_EXE_ddg-host"),"OUT":root,"REPO":repo,"WORKTREE":worktree,
        }}})).unwrap();
    let status = eventually(|| {
        fs::read_to_string(root.join("done"))
            .ok()
            .filter(|s| !s.is_empty())
    });
    let stderr = fs::read_to_string(root.join("stderr")).unwrap();
    assert_eq!(status.trim(), "ok", "{stderr}");
    assert!(stderr.contains("missing_env"));
    let read =
        |name| -> Value { serde_json::from_slice(&fs::read(root.join(name)).unwrap()).unwrap() };
    for (file, message) in [
        ("main-scope-error", "main worktree cannot be used as a worktree scope"),
        ("main-remove-error", "main worktree cannot be removed"),
    ] {
        let raw = fs::read_to_string(root.join(file)).unwrap();
        let error: Value = serde_json::from_str(raw.strip_prefix("ddg-host: ").unwrap()).unwrap();
        assert_eq!(error["data"]["code"], "invalid_params");
        assert_eq!(error["message"], message);
    }
    let added = read("added");
    assert_eq!(added["worktree"]["path"], json!(worktree));
    assert_eq!(added["worktree"]["detached"], true);
    assert_eq!(added["worktree"]["is_main"], false);
    let initial = read("initial");
    let repo_id = initial["repo"]["repo_id"].as_str().unwrap();
    let empty = json!({"repo_id":repo_id,"status":{"kind":"ok","items":[]}});
    let linked = json!({"repo_id":repo_id,"status":{"kind":"ok","items":[added["worktree"]]}});
    assert_eq!(initial, json!({"repo": empty}));
    assert_eq!(added["repo_worktrees"], linked);
    assert_eq!(read("list"), json!({"repo": linked}));
    assert_eq!(read("removed")["repo_worktrees"], empty);
    let child = read("child");
    assert_eq!(child["session"]["parent_session_id"], made.room.tabs[0].id);
    assert_eq!(child["session"]["room_id"], made.room.id);
    assert_eq!(child["session"]["name"], "Scoped alias");
    assert_eq!(child["session"]["title"], "Scoped alias");
    assert_eq!(
        read("removed")["reclassified_tabs"],
        json!([child["session"]["session_id"]])
    );
    let current = host.catalog().catalog.rooms.into_iter().find(|r| r.id == made.room.id).unwrap();
    assert_eq!(current.tabs.len(), 2);
    let child_tab = current.tabs.iter().find(|t| t.id == child["session"]["session_id"]).unwrap();
    assert_eq!(json!(child_tab.space_cwd), json!(worktree));
    assert!(child_tab.worktree_scope.is_none());
    assert!(!worktree.exists() && repo.join(".git").exists());
}
