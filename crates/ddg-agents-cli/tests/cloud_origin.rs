#![cfg(unix)]

use ddg_agents_cloud::origin::{DEFAULT_CLOUD_ORIGIN, Origin};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    os::unix::{ffi::OsStrExt, net::UnixListener},
    process::Command,
    time::Duration,
};

#[test]
fn help_shows_the_default_cloud_origin() {
    let output = Command::new(env!("CARGO_BIN_EXE_ddg"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains(DEFAULT_CLOUD_ORIGIN));
}

#[test]
fn cloud_machine_status_sends_the_resolved_origin() {
    for (env, explicit, expected) in [
        (None, None, DEFAULT_CLOUD_ORIGIN),
        (Some("https://env.invalid"), None, "https://env.invalid"),
        (
            Some(""),
            Some("http://localhost:8084"),
            "http://localhost:8084",
        ),
    ] {
        let scratch = tempfile::Builder::new().prefix("d").tempdir().unwrap();
        let socket = UnixListener::bind(scratch.path().join("host-admin.sock")).unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_ddg"));
        command
            .args(["--json", "cloud", "machine", "status"])
            .env("DDG_RUN_DIR", scratch.path())
            .env_remove("DDG_CLOUD_URL");
        if let Some(env) = env {
            command.env("DDG_CLOUD_URL", env);
        }
        if let Some(explicit) = explicit {
            command.args(["--origin", explicit]);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let child = command
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stream = loop {
            match socket.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "no admin request");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(req["method"], "cloud.status");
        assert_eq!(
            req["params"]["cloudOrigin"],
            Origin::parse(expected).unwrap().as_str()
        );
        writeln!(
            stream,
            "{}",
            json!({"jsonrpc":"2.0", "id":req["id"], "result":{"status":"not_enrolled"}})
        )
        .unwrap();
        assert!(child.wait_with_output().unwrap().status.success());
    }
}

#[test]
fn invalid_origin_is_reported_before_store_or_ipc() {
    let scratch = tempfile::tempdir().unwrap();
    for (env, explicit) in [
        (OsStr::new(""), None),
        (OsStr::new(" \t"), None),
        (OsStr::new("not a URL"), None),
        (OsStr::from_bytes(b"invalid\xff"), None),
        (OsStr::new("https://env.invalid"), Some("")),
        (OsStr::new("https://env.invalid"), Some("not a URL")),
    ] {
        for (args, code) in [
            (["cloud", "machine", "status"], "invalid_cloud_input"),
            (["cloud", "access", "status"], "cloud_access_unavailable"),
        ] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ddg"));
            command
                .arg("--json")
                .args(args)
                .env("DDG_CLOUD_URL", env)
                .env("DDG_RUN_DIR", scratch.path().join("unused"));
            if let Some(explicit) = explicit {
                command.args(["--origin", explicit]);
            }
            let output = command.output().unwrap();
            assert!(!output.status.success());
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["error"]["code"], code);
            assert_eq!(error["error"]["message"], "invalid Cloud origin");
        }
    }
}
