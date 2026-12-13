use crate::{
    args::{Action, Args},
    output::{Error, Output, Result},
};
use ddg_agents_cloud::{
    Error as CloudError,
    auth::{Operator, Organization, Session},
    client::Client,
    enrollment::{ApprovalState, EnrollmentProof, HostMetadata},
    origin::{OperatorKind, Origin, resolve_cloud_origin},
    store::Store,
};
use ddg_agents_proto::rpc::{JSONRPC_VERSION, Request, Response};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    time::{Instant, timeout},
};

pub async fn run(args: &Args<'_>, out: Output) -> Result {
    use Action::*;
    let origin = resolve_cloud_origin(args.value("origin")).map_err(error)?;
    if args.action == CloudMachineStatus {
        return show(out, &machine_status(&origin, args.has("sync")).await?);
    }
    let operator = Operator::new(
        Client::new(origin.clone()).map_err(error)?,
        Store::platform(ddg_agents_os::paths::state_dir()?)
            .await
            .map_err(error)?,
        OperatorKind::Cli,
    );
    let value = match args.action {
        CloudLogin => {
            let session = if args.has("device") || headless() {
                let login = operator.start_device("DDG CLI").await.map_err(error)?;
                let i = login.instructions();
                instruction(
                    out,
                    &format!(
                        "Open {} and enter code {} (expires in {}s).\nDirect link: {}\nWaiting for approval (Ctrl-C to cancel).\n",
                        i.verification_uri, i.user_code, i.expires_in, i.verification_uri_complete
                    ),
                )?;
                login.finish().await.map_err(error)?
            } else {
                let login = operator.start_pkce("DDG CLI").await.map_err(error)?;
                browser(login.authorize_url().as_str()).await.map_err(|_| {
                    Error::new(
                        "browser_unavailable",
                        "Could not open the browser; run ddg cloud login --device",
                    )
                })?;
                login.finish().await.map_err(error)?
            };
            return show_session(out, &origin, &session);
        }
        CloudStatus => match operator.me().await {
            Ok(_) => return show_session(out, &origin, &operator.session().await.map_err(error)?),
            Err(CloudError::SignedOut) => json!({"status":"signed_out", "origin":origin.as_str()}),
            Err(e) => return Err(error(e)),
        },
        CloudLogout => {
            let mesh = ddg_agents_transport::mesh_operator::MeshOperator::new(operator.clone(), ddg_agents_os::paths::run_dir()?, ddg_agents_os::paths::state_dir()?);
            let _ = mesh.leave_current().await;
            match operator.logout().await {
                Ok(()) | Err(CloudError::SignedOut) => {}
                Err(e) => return Err(error(e)),
            }
            json!({"status":"signed_out", "origin":origin.as_str()})
        }
        CloudOrgLs => json!({"organizations":operator.organizations().await.map_err(error)?}),
        CloudMachineLs => {
            let organizations = operator.organizations().await.map_err(error)?;
            let org = org(&organizations, args.value("org"))?;
            json!({"organization":org, "machines":operator.machines(org.id).await.map_err(error)?, "notice":"Contact status reflects Cloud heartbeats, not tunnel reachability."})
        }
        CloudUnenroll => {
            let status = machine_status(&origin, false).await?;
            let machine = field(&status, "machineId")?;
            let org_id = field(&status, "organizationId")?
                .parse()
                .map_err(|_| bad_reply())?;
            let org = operator.organization(org_id).await.map_err(error)?;
            let mut url =
                url::Url::parse(&format!("{origin}/machines")).map_err(|_| bad_reply())?;
            url.query_pairs_mut()
                .append_pair("org", &org.slug)
                .append_pair("revoke", machine);
            launch_confirmation(args, url.as_str()).await;
            json!({"status":"pending_browser","revoke_url":url.as_str(),"host_id":field(&status,"hostId")?})
        }
        CloudEnroll => return enroll(args, out, &operator, &origin).await,
        _ => unreachable!(),
    };
    show(out, &value)
}

async fn enroll(args: &Args<'_>, out: Output, operator: &Operator, origin: &Origin) -> Result {
    operator.me().await.map_err(error)?;
    let preferred = match args.value("org") {
        Some(slug) => Some(org(&operator.organizations().await.map_err(error)?, Some(slug))?.id),
        None => None,
    };
    let proof = admin("cloud.enroll_begin", json!({"cloudOrigin":origin.as_str()})).await?;
    let display = args
        .value("name")
        .unwrap_or(field(&proof, "suggestedName")?)
        .to_owned();
    let metadata = HostMetadata {
        os: opt(&proof, "os"),
        arch: opt(&proof, "arch"),
        host_version: opt(&proof, "hostVersion"),
    };
    let proof: EnrollmentProof = serde_json::from_value(proof).map_err(|_| bad_reply())?;
    let grant = operator
        .start_enrollment(&proof, &display, &metadata, preferred)
        .await
        .map_err(error)?;
    instruction(
        out,
        &format!(
            "Confirm registration in browser: {} (code: {}, host_id: {}).\n",
            grant.approve_url, grant.user_code, proof.host_id
        ),
    )?;
    launch_confirmation(args, &grant.approve_url).await;
    let deadline = Instant::now() + Duration::from_secs(grant.expires_in);
    timeout(deadline.saturating_duration_since(Instant::now()), async {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            match operator
                .enrollment_approval(grant.enrollment_id)
                .await
                .map_err(error)?
                .status
            {
                ApprovalState::Pending => {}
                ApprovalState::Approved => return Ok(()),
                ApprovalState::Denied => return Err(error(CloudError::Denied)),
                ApprovalState::Expired => return Err(error(CloudError::Expired)),
                ApprovalState::Consumed => return Err(error(CloudError::Consumed)),
            }
        }
    })
    .await
    .map_err(|_| error(CloudError::Expired))??;
    let r = admin("cloud.enroll_complete", json!({"cloudOrigin":origin.as_str(), "enrollmentId":grant.enrollment_id,"enrollmentNonce":proof.enrollment_nonce})).await?;
    if r["status"] == "uncertain" {
        return Err(Error::new(
            "enrollment_uncertain",
            "Could not confirm enrollment. Run ddg cloud machine status --sync or check /machines in your browser.",
        ));
    }
    if r["status"] != "enrolled" {
        return Err(Error::new(
            "registration_not_active",
            "Cloud registration is not active; check the machine in your browser.",
        ));
    }
    show(
        out,
        &json!({"status":r["status"], "origin":origin.as_str(),"machine_id":r["machineId"],"organization_id":r["organizationId"],"host_id":r["hostId"],"display_name":r["displayName"],"heartbeat_interval_seconds":r["heartbeatIntervalSeconds"]}),
    )
}

fn opt(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::to_owned)
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().ok_or_else(bad_reply)
}
fn org<'a>(orgs: &'a [Organization], slug: Option<&str>) -> Result<&'a Organization> {
    orgs.iter()
        .find(|o| slug.map_or(o.kind == "personal", |s| s == o.slug))
        .ok_or_else(|| Error::new("organization_not_found", "Organization not found"))
}
fn show_session(out: Output, origin: &Origin, session: &Session) -> Result {
    let a = &session.account;
    out.show(&json!({"status":"signed_in", "origin":origin.as_str(), "client_type":"cli", "session_id":session.session_id,"idle_expires_at":session.idle_expires_at,"account":{"user_id":a.user_id,"name":a.name,"email":a.email}}), || format!("Signed in as {} (CLI session).\n", crate::output::cell(a.name.as_deref().or(a.email.as_deref()).unwrap_or("Cloud user"))))
}
fn show(out: Output, value: &Value) -> Result {
    out.show(value, || {
        format!("{}\n", serde_json::to_string_pretty(value).unwrap())
    })
}
fn instruction(out: Output, text: &str) -> Result {
    write_instruction(out.0, text, io::stdout().lock(), io::stderr().lock())?;
    Ok(())
}
#[cfg(test)]
#[test]
fn json_approval_instruction_does_not_write_to_stdout() {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let prompt = "Open https://fixture.invalid/auth/device and enter code ABCD-EFGH";
    write_instruction(true, prompt, &mut stdout, &mut stderr).unwrap();
    assert!(stdout.is_empty());
    assert_eq!(stderr, prompt.as_bytes());
}

fn write_instruction(
    json: bool,
    text: &str,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> io::Result<()> {
    let writer: &mut dyn Write = if json { &mut stderr } else { &mut stdout };
    writer.write_all(text.as_bytes())?;
    writer.flush()
}
fn headless() -> bool {
    let set = |key| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    set("SSH_CONNECTION")
        || set("SSH_TTY")
        || (cfg!(target_os = "linux") && !set("DISPLAY") && !set("WAYLAND_DISPLAY"))
}
fn should_open_confirmation(args: &Args<'_>, headless: bool) -> bool {
    !args.has("no-open") && !headless
}

async fn launch_confirmation(args: &Args<'_>, url: &str) {
    if should_open_confirmation(args, headless()) {
        let _ = browser(url).await;
    }
}

#[cfg(test)]
#[test]
fn no_open_disables_both_confirmation_launches_even_on_desktop() {
    for action in ["enroll", "unenroll"] {
        let words = ["cloud", "machine", action, "--no-open", "--json"].map(str::to_owned);
        let manual = crate::args::parse(&words).unwrap();
        assert!(!should_open_confirmation(&manual, false));
        let default = crate::args::parse(&words[..3]).unwrap();
        assert!(should_open_confirmation(&default, false));
        assert!(!should_open_confirmation(&default, true));
    }
}

async fn browser(url: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = tokio::process::Command::new("open");
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = tokio::process::Command::new("rundll32");
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut cmd = tokio::process::Command::new("xdg-open");
    if !cmd
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await?
        .success()
    {
        return Err(io::Error::other("browser launch failed"));
    }
    Ok(())
}
fn error(e: CloudError) -> Error {
    let code = match &e {
        CloudError::Api { code, .. } if *code != ddg_agents_cloud::ApiCode::Unknown => {
            return Error::new(&code.to_string(), e.to_string());
        }
        CloudError::SignedOut => "signed_out",
        CloudError::ReauthRequired => "reauth_required",
        CloudError::Denied => "access_denied",
        CloudError::Expired => "expired",
        CloudError::Consumed => "already_consumed",
        CloudError::Origin | CloudError::Input => "invalid_cloud_input",
        CloudError::Store(_) => "cloud_store_unavailable",
        _ => "cloud_unavailable",
    };
    Error::new(code, e.to_string())
}
fn bad_reply() -> Error {
    Error::new("invalid_response", "Invalid local Cloud admin response")
}
async fn machine_status(origin: &Origin, sync: bool) -> Result<Value> {
    admin(
        "cloud.status",
        json!({"cloudOrigin":origin.as_str(),"sync":sync}),
    )
    .await
}
pub(crate) async fn admin(method: &str, params: Value) -> Result<Value> {
    let path = ddg_agents_os::paths::run_dir()?.join("host-admin.sock");
    timeout(Duration::from_secs(if method == "mesh.enable" { 150 } else { 35 }), async {
        let stream = ddg_agents_os::ipc::connect_async(&path)
            .await
            .map_err(|_| {
                Error::new(
                    "host_not_running",
                    "Start the local ddg-host before managing Cloud registration",
                )
            })?;
        let mut stream = BufReader::new(stream);
        let mut request = serde_json::to_vec(&Request::new(1, method, params))?;
        request.push(b'\n');
        stream.get_mut().write_all(&request).await?;
        let mut line = String::new();
        stream.take(16 * 1024).read_line(&mut line).await?;
        let r: Response = serde_json::from_str(&line).map_err(|_| bad_reply())?;
        if !line.ends_with('\n') || r.id != 1 || r.jsonrpc != JSONRPC_VERSION {
            return Err(bad_reply());
        }
        if let Some(e) = r.error {
            return Err(e.into());
        }
        r.result.ok_or_else(bad_reply)
    })
    .await
    .map_err(|_| Error::new("cloud_admin_timeout", "Local Cloud admin request timed out"))?
}

#[cfg(test)]
#[test]
fn cloud_arguments_do_not_accept_remote_selection_or_confirmation_bypass() {
    for words in [
        ["-H", "local", "cloud", "status"],
        ["cloud", "status", "--host", "remote"],
        ["cloud", "machine", "enroll", "--yes"],
    ] {
        assert!(crate::args::parse(&words.map(str::to_owned)).is_err());
    }
}
