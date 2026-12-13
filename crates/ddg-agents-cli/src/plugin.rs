use crate::{
    Args, HostError, config_path, connect, ordered,
    output::{Error, Output, Result},
    profile, selected,
};
use ddg_agents_proto::{
    host::{PluginInspectResult, PluginListResult},
    plugin::{
        ExpectedOldState, PluginInfo, PluginManifest, PluginSource, PluginStatus, admin::*,
        UNSUPPORTED_PLUGIN_PROTOCOL, is_valid_ext_method, is_valid_plugin_name,
        require_plugin_protocol,
    },
    rpc::{JSONRPC_VERSION, Request, Response, RpcError},
};
use ddg_agents_transport::{
    HostProfile, HostTransport, RemotePlatform,
    remote_plugin::{AdminError, Operation, PinnedPluginSsh},
};
use ddg_agents_update::{
    archive::{ExtractPolicy, extract_tar_gz_with_policy, extract_zip_with_policy},
    config::RepoSlug,
    github::{MAX_JSON_BYTES, fetch_public_bytes, validate_fetch_url},
    integrity::verify_sha256,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Cursor, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    task::JoinSet,
    time::timeout,
};

const ADMIN_HEADER: usize = 16 * 1024;
const ADMIN_REPLY: usize = 4 * 1024 * 1024;
const ADMIN_TIMEOUT: Duration = Duration::from_secs(130);

// Serialize first so control characters inside nested values and keys stay escaped.
// JSON itself permits literal bidi/line separators and C1 controls, so escape those too.
fn escape(text: &str) -> String {
    let mut result = String::new();
    for c in text.chars() {
        if c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
        {
            use std::fmt::Write;
            write!(result, "\\u{:04x}", c as u32).expect("write to String");
        } else {
            result.push(c);
        }
    }
    result
}

fn line(value: &impl Serialize) -> String {
    escape(&serde_json::to_string(value).expect("serializable plugin output"))
}

fn show(out: Output, value: &impl Serialize, plain: impl FnOnce() -> String) -> Result {
    let text = if out.0 {
        format!("{}\n", line(value))
    } else {
        plain()
    };
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

fn rpc_error(mut error: RpcError) -> Error {
    error.message = escape(&ddg_agents_update::redact::redact_sensitive_text(
        &error.message,
    ));
    error.data.code = error.data.code.map(|code| escape(&code));
    let hint = error.data.hint.take();
    let mut error = Error::from(error);
    match error.code.as_str() {
        "revision_conflict" | "manifest_changed" | "approval_required" => {
            error
                .message
                .push_str("; review the current state and approve again");
        }
        "plugin_busy_drain_timeout" => error
            .message
            .push_str("; retry once in-flight calls finish"),
        _ => {
            if let Some(hint) = hint {
                error.message.push_str("; ");
                error
                    .message
                    .push_str(&Error::new("hint", escape(&hint)).message);
            }
        }
    }
    error
}

pub async fn run(args: &Args<'_>, out: Output) -> Result {
    use crate::Action::*;
    let management = !matches!(args.action, PluginLs | PluginInspect | PluginCall);
    if management && !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        return Err(Error::new(
            "approval_required",
            "plugin management requires a TTY on stdin and stderr",
        ));
    }
    if management
        && args
            .host
            .is_some_and(|id| id.trim().eq_ignore_ascii_case("all"))
    {
        return Err(Error::new(
            "multi_host_write_unsupported",
            "plugin management requires exactly one host",
        ));
    }
    let name = args.pos.first().copied().unwrap_or_default();
    let call_params = if args.action == PluginCall {
        if !name
            .strip_prefix("ext.")
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(plugin, _)| is_valid_ext_method(plugin, name))
        {
            return Err(Error::usage("expected ext.<name>.<method>"));
        }
        if args.has("stdin") {
            Some(serde_json::from_reader(io::stdin().lock())?)
        } else {
            Some(
                args.value("params")
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or_else(|| json!({})),
            )
        }
    } else {
        if !matches!(args.action, PluginLink | PluginLs | PluginInstall)
            && !is_valid_plugin_name(name)
        {
            return Err(Error::usage("invalid plugin name"));
        }
        None
    };

    let config = crate::load_selected_config(args, &config_path(args)?).await?;
    if args.action == PluginLs {
        let mut results = Vec::new();
        let mut errors = Vec::new();
        if args
            .host
            .is_some_and(|id| id.trim().eq_ignore_ascii_case("all"))
        {
            let mut jobs = JoinSet::new();
            for (idx, host) in config.hosts.iter().cloned().enumerate() {
                jobs.spawn(async move { (idx, list(&host).await) });
            }
            for result in ordered(jobs).await? {
                match result {
                    Ok(row) => results.push(row),
                    Err(error) => errors.push(error),
                }
            }
        } else {
            results.push(list(selected(args, &config)?).await.map_err(|e| e.error)?);
        }
        return show_list(out, results, errors);
    }
    if !management {
        let host = selected(args, &config)?;
        let (client, _events) = connect(host).await?;
        let result = if let Some(params) = call_params {
            client.call_raw(name, params).await
        } else {
            client
                .call_raw("host.plugin_inspect", json!({"name": name}))
                .await
        };
        client.close();
        let value = result.map_err(rpc_error)?;
        return if args.action == PluginInspect {
            let PluginInspectResult { plugin } = serde_json::from_value(value)?;
            show(out, &json!({"host": host.id, "plugin": plugin}), || {
                format!("Host: {}\nPlugin: {}\n", line(&host.id), line(&plugin))
            })
        } else {
            show(out, &value, || format!("{}\n", line(&value)))
        };
    }

    let host = profile(&config, args.host.unwrap_or("local"))?;
    let target = AdminTarget::new(host, args.action)?;
    let params = || NameParams { name: name.into() };
    let value: Value = match args.action {
        PluginLink => link(&target, host, name).await?,
        PluginUnlink => {
            if host.expected_host_id.is_some() {
                target.inspect(host, name).await?;
            }
            local_admin(target.local(), None, "admin.plugin_unlink", params(), None).await?
        }
        PluginTrust => trust(&target, host, name).await?,
        PluginInstall => install(&target, host, name).await?,
        PluginReload => target.call(Operation::Reload, params()).await?,
        PluginRevoke => target.call(Operation::Revoke, params()).await?,
        PluginUninstall => target.call(Operation::Uninstall, params()).await?,
        _ => unreachable!(),
    };
    show(out, &value, || format!("{}\n", line(&value)))
}

#[derive(Serialize)]
struct HostPlugins {
    host: String,
    plugins: Vec<PluginInfo>,
}

async fn list(host: &HostProfile) -> std::result::Result<HostPlugins, HostError> {
    let (client, _events) = connect(host).await.map_err(|error| HostError {
        host: host.id.clone(),
        status: crate::output::dial_status(error.kind),
        error: error.into(),
    })?;
    let result = client.call("host.plugin_list", json!({})).await;
    client.close();
    let PluginListResult { plugins } = result.map_err(|error| HostError {
        host: host.id.clone(),
        status: "unavailable",
        error: rpc_error(error),
    })?;
    Ok(HostPlugins {
        host: host.id.clone(),
        plugins,
    })
}

fn show_list(out: Output, results: Vec<HostPlugins>, errors: Vec<HostError>) -> Result {
    show(out, &json!({"hosts": results, "errors": errors}), || {
        use std::fmt::Write;
        let mut text = String::from("HOST\tNAME\tVERSION\tSOURCE\tSTATE\tCAPS\tMETHODS\n");
        let mut unapproved = false;
        for HostPlugins { host, plugins } in &results {
            for p in plugins {
                let mut caps = line(&p.capabilities);
                if p.status == PluginStatus::Unapproved {
                    unapproved = true;
                    caps = format!("- (declared: {caps})");
                }
                let error = p
                    .error
                    .as_ref()
                    .map_or(String::new(), |e| format!(" ({})", line(e)));
                let status = serde_json::to_value(&p.status).expect("serializable status");
                writeln!(
                    text,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}{error}",
                    line(host),
                    line(&p.name),
                    line(&p.version),
                    line(&p.source),
                    status.as_str().unwrap(),
                    caps,
                    p.methods.len()
                )
                .unwrap();
            }
        }
        for e in &errors {
            writeln!(
                text,
                "{}: {}: {}",
                line(&e.host),
                e.error.code,
                e.error.message
            )
            .unwrap();
        }
        if unapproved {
            text.push_str("Hint: Run `ddg plugin trust <name>` locally to review and freeze a manual plugin.\n");
        }
        text
    })
}

enum AdminTarget<'a> {
    Local { path: PathBuf, pin: Option<&'a str> },
    Ssh(PinnedPluginSsh<'a>),
}

impl<'a> AdminTarget<'a> {
    fn new(host: &'a HostProfile, action: crate::Action) -> Result<Self> {
        match &host.transport {
            HostTransport::CloudMesh { .. } => Err(Error::new("host_security_blocked", "plugin administration requires local or SSH access")),
            HostTransport::Local { sock_path } => {
                let path = match sock_path {
                    Some(path) => Path::new(path).with_file_name("host-admin.sock"),
                    None => ddg_agents_os::paths::run_dir()?.join("host-admin.sock"),
                };
                Ok(Self::Local {
                    path,
                    pin: host.expected_host_id.as_deref(),
                })
            }
            HostTransport::Ssh { .. }
                if matches!(
                    action,
                    crate::Action::PluginLink | crate::Action::PluginUnlink
                ) =>
            {
                Err(Error::new(
                    "host_security_blocked",
                    "plugin link and unlink are local only",
                ))
            }
            HostTransport::Ssh { .. } => Ok(Self::Ssh(PinnedPluginSsh::new(host)?)),
            HostTransport::ContainerSsh { .. } | HostTransport::DockerExec { .. } => {
                Err(Error::new(
                    "container_plugin_install_unsupported",
                    "manage container plugins in the image, not in place",
                ))
            }
        }
    }

    fn local(&self) -> &Path {
        let Self::Local { path, .. } = self else {
            unreachable!()
        };
        path
    }

    async fn call<T: DeserializeOwned>(&self, op: Operation, params: impl Serialize) -> Result<T> {
        match self {
            Self::Local { path, pin } => local_admin(path, *pin, op.rpc(), params, None).await,
            Self::Ssh(ssh) => Ok(serde_json::from_value(
                ssh.call(op, params).await.map_err(remote_error)?,
            )?),
        }
    }

    async fn inspect(&self, host: &HostProfile, name: &str) -> Result<InspectReadonlyResult> {
        let old: InspectReadonlyResult = self
            .call(Operation::InspectReadonly, NameParams { name: name.into() })
            .await?;
        if host
            .expected_host_id
            .as_ref()
            .is_some_and(|id| id != &old.host_id)
        {
            return Err(Error::new(
                "host_id_mismatch",
                "admin daemon does not match the selected host",
            ));
        }
        Ok(old)
    }

    async fn install(&self, params: &ReleaseInstallParams, asset: &[u8]) -> Result<AckResult> {
        let ack = match self {
            Self::Local { path, .. } => {
                local_admin(
                    path,
                    None,
                    "admin.plugin_release_install",
                    params,
                    Some(asset),
                )
                .await?
            }
            Self::Ssh(ssh) => ssh.install(params, asset).await.map_err(remote_error)?,
        };
        if !ack.ok {
            return Err(commit_uncertain());
        }
        Ok(ack)
    }
}

fn commit_uncertain() -> Error {
    Error::new("commit_uncertain", "plugin install outcome is unknown")
}

fn remote_error(error: AdminError) -> Error {
    match error {
        AdminError::Rpc(error) => rpc_error(error),
        AdminError::Dial(error) => error.into(),
        AdminError::InvalidResponse => Error::new(
            "unavailable",
            "plugin-admin SSH command failed or returned an invalid response",
        ),
        AdminError::CommitUncertain => commit_uncertain(),
    }
}

fn admin_request(id: u64, method: &str, params: impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&Request::new(id, method, serde_json::to_value(params)?))?;
    bytes.push(b'\n');
    if bytes.len() > ADMIN_HEADER {
        return Err(Error::usage("plugin admin request exceeds 16 KiB"));
    }
    Ok(bytes)
}

async fn admin_reply(reader: &mut BufReader<impl AsyncRead + Unpin>, id: u64) -> Result<Response> {
    let mut reply = String::new();
    reader
        .take(ADMIN_REPLY as u64)
        .read_line(&mut reply)
        .await?;
    if !reply.ends_with('\n') {
        return Err(Error::new(
            "invalid_response",
            "missing or oversized plugin admin response",
        ));
    }
    let response: Response = serde_json::from_str(&reply)?;
    if response.jsonrpc != JSONRPC_VERSION || response.id != id {
        return Err(Error::new(
            "invalid_response",
            "unexpected plugin admin response",
        ));
    }
    Ok(response)
}

fn admin_result<T: DeserializeOwned>(response: Response) -> Result<T> {
    if let Some(error) = response.error {
        return Err(rpc_error(error));
    }
    Ok(serde_json::from_value(response.result.ok_or_else(
        || Error::new("invalid_response", "missing plugin admin result"),
    )?)?)
}

async fn local_admin<T: DeserializeOwned>(
    path: &Path,
    pin: Option<&str>,
    method: &str,
    params: impl Serialize,
    asset: Option<&[u8]>,
) -> Result<T> {
    let bytes = admin_request(2, method, params)?;
    let mut attempted = false;
    let result = timeout(ADMIN_TIMEOUT, async {
        let stream = ddg_agents_os::ipc::connect_async(path)
            .await
            .map_err(|error| {
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) {
                    Error::new("host_not_running", "no running local plugin admin daemon")
                } else {
                    error.into()
                }
            })?;
        let mut stream = BufReader::new(stream);
        if let Some(pin) = pin {
            let bind = admin_request(1, "plugin_admin_bind", json!({"expected_host_id": pin}))?;
            stream.get_mut().write_all(&bind).await?;
            let ack: Value = admin_result(admin_reply(&mut stream, 1).await?)?;
            if ack["host_id"].as_str() != Some(pin) {
                return Err(Error::new(
                    "host_id_mismatch",
                    "admin daemon does not match the selected host",
                ));
            }
        }
        let exchange = async {
            attempted = asset.is_some();
            stream.get_mut().write_all(&bytes).await?;
            if let Some(asset) = asset {
                stream.get_mut().write_all(asset).await?;
            }
            admin_reply(&mut stream, 2).await
        }
        .await;
        let response =
            exchange.map_err(|error| if attempted { commit_uncertain() } else { error })?;
        let ambiguous = attempted && response.error.is_none();
        admin_result(response).map_err(|error| if ambiguous { commit_uncertain() } else { error })
    })
    .await;
    result.map_err(|_| {
        if attempted {
            commit_uncertain()
        } else {
            Error::new(
                "timeout",
                "plugin admin timed out; inspect the plugin state before retrying",
            )
        }
    })?
}

async fn link(target: &AdminTarget<'_>, host: &HostProfile, dir: &str) -> Result<Value> {
    let path = target.local();
    let dir = std::path::absolute(dir)?;
    let prepared = local_admin::<Value>(
        path,
        None,
        "admin.plugin_link_prepare",
        LinkPrepareParams {
            dir: dir
                .into_os_string()
                .into_string()
                .map_err(|_| Error::usage("plugin path must be UTF-8"))?,
        },
        None,
    )
    .await?;
    let prepared: LinkPrepareResult = validated_prepare(prepared)?;
    prepared.manifest.validate().map_err(invalid_prepare)?;
    let source = PluginSource::LocalLink {
        canonical_dir: prepared.canonical_dir.clone(),
    };
    let old = target.inspect(host, &prepared.manifest.name).await?;
    check_old_state(&old, &prepared.old_state)?;
    approve(
        host,
        &prepared.manifest,
        &old,
        &source,
        &[("Manifest SHA256", &prepared.manifest_sha256)],
    )?;
    local_admin(
        path,
        None,
        "admin.plugin_link_commit",
        LinkCommitParams {
            canonical_dir: prepared.canonical_dir,
            expected_manifest_sha256: prepared.manifest_sha256,
            expected_old_state: prepared.old_state,
        },
        None,
    )
    .await
}

async fn trust(target: &AdminTarget<'_>, host: &HostProfile, name: &str) -> Result<Value> {
    let response: Value = target
        .call(Operation::TrustPrepare, NameParams { name: name.into() })
        .await?;
    let stage_id = response["stage_id"].as_str().map(str::to_owned);
    let result = async {
        let prepared: TrustPrepareResult = validated_prepare(response)?;
        prepared.manifest.validate().map_err(invalid_prepare)?;
        let source = PluginSource::ManualSnapshot {
            package_tree_sha256: prepared.package_tree_sha256.clone(),
        };
        let old = target.inspect(host, &prepared.manifest.name).await?;
        check_old_state(&old, &prepared.old_state)?;
        approve(
            host,
            &prepared.manifest,
            &old,
            &source,
            &[("Package tree SHA256", &prepared.package_tree_sha256)],
        )?;
        target
            .call(
                Operation::TrustCommit,
                TrustCommitParams {
                    stage_id: prepared.stage_id.clone(),
                    expected_tree_sha256: prepared.package_tree_sha256,
                    expected_old_state: prepared.old_state,
                },
            )
            .await
    }
    .await;
    if let Err(mut error) = result {
        if let Some(stage_id) = stage_id
            && let Err(abort) = target.call::<Value>(Operation::StageAbort, StageAbortParams { stage_id }).await
        {
            error
                .message
                .push_str(&format!("; stage cleanup failed: {}", abort.message));
        }
        return Err(error);
    }
    result
}

fn validated_prepare<T: DeserializeOwned>(response: Value) -> Result<T> {
    if let Some(manifest) = response["manifest"].as_object()
        && !manifest.contains_key("protocol_version")
    {
        require_plugin_protocol(1).map_err(invalid_prepare)?;
    }
    Ok(serde_json::from_value(response)?)
}

fn invalid_prepare(error: String) -> Error {
    if error.starts_with(UNSUPPORTED_PLUGIN_PROTOCOL) {
        Error::new(UNSUPPORTED_PLUGIN_PROTOCOL, escape(&error))
    } else {
        Error::new("invalid_response", escape(&error))
    }
}

fn check_old_state(old: &InspectReadonlyResult, expected: &ExpectedOldState) -> Result {
    if &old.old_state != expected {
        return Err(Error::new(
            "revision_conflict",
            "plugin changed during preparation; review and approve again",
        ));
    }
    Ok(())
}

fn approve(
    host: &HostProfile,
    manifest: &PluginManifest,
    old: &InspectReadonlyResult,
    source: &PluginSource,
    hashes: &[(&str, &str)],
) -> Result {
    Approval {
        host,
        manifest,
        old,
        source,
        hashes,
    }
    .prompt(io::stdin().lock(), io::stderr().lock())
}

struct Approval<'a> {
    host: &'a HostProfile,
    manifest: &'a PluginManifest,
    old: &'a InspectReadonlyResult,
    source: &'a PluginSource,
    hashes: &'a [(&'a str, &'a str)],
}

impl Approval<'_> {
    fn prompt(&self, mut input: impl BufRead, mut stderr: impl Write) -> Result {
        let Self {
            host,
            manifest,
            old,
            source,
            hashes,
        } = *self;
        let expected = &old.old_state;
        let previous = old.plugin.as_ref();
        let replacement = if matches!(expected, ExpectedOldState::Present { .. }) {
            let previous = &previous
                .ok_or_else(|| {
                    Error::new(
                        "invalid_response",
                        "missing installed plugin in approval review",
                    )
                })?
                .source;
            match (previous, source) {
                (
                    PluginSource::Release { repo: old, .. },
                    PluginSource::Release { repo: new, .. },
                ) => !old.eq_ignore_ascii_case(new),
                _ => previous != source,
            }
        } else {
            false
        };
        writeln!(stderr, "Plugin Approval Required (Interactive TTY Only)")?;
        writeln!(
            stderr,
            "Target Host: {} ({}, host_id: {}, prior state: {})",
            line(&host.id),
            if matches!(host.transport, HostTransport::Local { .. }) {
                "local"
            } else {
                "pinned SSH"
            },
            line(&old.host_id),
            line(expected)
        )?;
        writeln!(stderr, "Old source: {}", line(&previous.map(|p| &p.source)))?;
        writeln!(stderr, "New source: {}", line(source))?;
        if let PluginSource::Release { .. } = source {
            writeln!(
                stderr,
                "No build or install scripts run. Hashes do not authenticate the publisher."
            )?;
            writeln!(stderr, "Rejecting makes no target changes or uploads.")?;
        }
        writeln!(
            stderr,
            "Old capabilities: {}",
            line(&previous.map(|p| &p.capabilities))
        )?;
        writeln!(stderr, "New capabilities: {}", line(&manifest.capabilities))?;
        if matches!(source, PluginSource::Release { .. }) {
            let old_caps = previous.map_or(&[][..], |plugin| plugin.capabilities.as_slice());
            let added: Vec<_> = manifest
                .capabilities
                .iter()
                .filter(|cap| !old_caps.contains(cap))
                .collect();
            let removed: Vec<_> = old_caps
                .iter()
                .filter(|cap| !manifest.capabilities.contains(cap))
                .collect();
            writeln!(
                stderr,
                "Capability changes: added {}, removed {}",
                line(&added),
                line(&removed)
            )?;
        }
        for (label, hash) in hashes {
            writeln!(stderr, "{label}: {}", escape(hash))?;
        }
        writeln!(
            stderr,
            "Plugin: {} v{} (protocol {})",
            line(&manifest.name),
            line(&manifest.version),
            manifest.protocol_version
        )?;
        writeln!(stderr, "Command: {}", line(&manifest.command))?;
        writeln!(stderr, "Methods: {}", line(&manifest.methods))?;
        writeln!(stderr, "Actions:")?;
        for action in &manifest.actions {
            writeln!(stderr, "  {}", line(action))?;
        }
        writeln!(stderr, "Subscriptions: {}", line(&manifest.subscriptions))?;
        writeln!(
            stderr,
            "Runs as the same OS user (UID); this is not an OS sandbox."
        )?;
        if matches!(source, PluginSource::LocalLink { .. }) {
            writeln!(
                stderr,
                "Mutable development link: reload runs edited source without reapproval. Changes to command, capabilities, subscriptions or actions require approval again."
            )?;
        } else {
            writeln!(
                stderr,
                "Only the frozen snapshot is approved; external PATH interpreters are not pinned by the tree digest."
            )?;
        }
        if replacement {
            write!(
                stderr,
                "To replace the existing source, retype {} (empty to reject): ",
                line(&manifest.name)
            )?;
        } else if matches!(source, PluginSource::Release { .. }) {
            write!(
                stderr,
                "Approve and activate on {}? [y/N]: ",
                line(&host.id)
            )?;
        } else {
            write!(stderr, "Approve and activate? [y/N]: ")?;
        }
        stderr.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        let answer = answer
            .strip_suffix("\r\n")
            .or_else(|| answer.strip_suffix('\n'))
            .unwrap_or(&answer);
        if if replacement {
            answer == manifest.name
        } else {
            answer.eq_ignore_ascii_case("y")
        } {
            Ok(())
        } else {
            Err(Error::new("approval_rejected", "plugin approval rejected"))
        }
    }
}

const RELEASE_DECLARATION: &str = "ddg-plugin-release.json";
const DECLARATION_LIMIT: u64 = 1024 * 1024;
const ASSET_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct GitHubRelease {
    id: u64,
    tag_name: String,
    draft: bool,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseDeclaration {
    schema_version: u64,
    plugin_name: String,
    version: String,
    assets: Vec<DeclaredAsset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclaredAsset {
    name: String,
    platform: String,
    size: u64,
    asset_sha256: String,
}

fn invalid_release(message: &str) -> Error {
    Error::new("release_invalid", message)
}

impl GitHubRelease {
    fn asset(&self, repo: &RepoSlug, name: &str, limit: u64) -> Result<&GitHubAsset> {
        let mut matches = self.assets.iter().filter(|asset| asset.name == name);
        let asset = matches
            .next()
            .ok_or_else(|| invalid_release("selected release is missing a required asset"))?;
        if matches.next().is_some() || !(1..=limit).contains(&asset.size) {
            return Err(invalid_release(
                "selected release asset is duplicate or too large",
            ));
        }
        let (owner, repository) = repo.as_str().split_once('/').expect("validated repo");
        if name.contains(['/', '\\']) || matches!(name, "" | "." | "..") {
            return Err(invalid_release("invalid release asset name"));
        }
        let actual = validate_fetch_url(&asset.browser_download_url)?;
        let mut expected = validate_fetch_url("https://github.com")?;
        expected.path_segments_mut().expect("HTTPS URL").extend([
            owner,
            repository,
            "releases",
            "download",
            &self.tag_name,
            name,
        ]);
        // GitHub repository slugs are case-insensitive; the tag and asset are exact.
        let repo_prefix = format!("/{}/", repo.as_str());
        if actual.host_str() != Some("github.com")
            || actual.query().is_some()
            || actual.fragment().is_some()
            || !actual
                .path()
                .get(..repo_prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(&repo_prefix))
            || actual.path().get(repo_prefix.len()..) != expected.path().get(repo_prefix.len()..)
        {
            return Err(invalid_release(
                "asset URL does not belong to the selected repository, tag and asset",
            ));
        }
        Ok(asset)
    }
}

impl ReleaseDeclaration {
    fn select(&self, platform: &str) -> Result<&DeclaredAsset> {
        let mut exact = None;
        let mut any = None;
        let mut names = std::collections::HashSet::new();
        let mut platforms = std::collections::HashSet::new();
        for asset in &self.assets {
            if !names.insert(&asset.name) || !platforms.insert(&asset.platform) {
                return Err(invalid_release(
                    "duplicate asset or platform in release declaration",
                ));
            }
            if asset.platform == platform {
                exact = Some(asset);
            } else if asset.platform == "any" {
                any = Some(asset);
            }
        }
        exact
            .or(any)
            .ok_or_else(|| invalid_release("release has no package for the target platform"))
    }
}

struct PreparedRelease {
    meta: ReleaseMeta,
    manifest: PluginManifest,
    asset: Vec<u8>,
    asset_name: String,
    asset_sha256: String,
    tree_sha256: String,
}

async fn prepare_release(
    spec: &str,
    platform: impl AsyncFnOnce() -> Result<&'static str>,
    fetch: impl AsyncFn(&str, u64, Option<u64>) -> Result<Vec<u8>>,
) -> Result<PreparedRelease> {
    let (slug, tag) = spec
        .split_once('@')
        .map_or((spec, None), |(slug, tag)| (slug, Some(tag)));
    let repo = RepoSlug::parse(slug)?;
    let mut endpoint = validate_fetch_url(&format!(
        "https://api.github.com/repos/{}/releases",
        repo.as_str()
    ))?;
    {
        let mut segments = endpoint.path_segments_mut().expect("HTTPS URL");
        if let Some(tag) = tag {
            if !valid_release_tag(tag) {
                return Err(Error::usage("expected a valid GitHub release tag"));
            }
            segments.extend(["tags", tag]);
        } else {
            segments.push("latest");
        }
    }
    let release: GitHubRelease =
        decode_release(&fetch(endpoint.as_str(), MAX_JSON_BYTES, None).await?)?;
    if release.draft
        || release.id == 0
        || !valid_release_tag(&release.tag_name)
        || tag.is_some_and(|tag| tag != release.tag_name)
    {
        return Err(invalid_release(
            "expected a non-draft public release with the exact tag and a release ID",
        ));
    }
    let asset = release.asset(&repo, RELEASE_DECLARATION, DECLARATION_LIMIT)?;
    let declaration: ReleaseDeclaration =
        decode_release(&fetch_asset(&fetch, asset, DECLARATION_LIMIT).await?)?;
    if declaration.schema_version != 1 || !is_valid_plugin_name(&declaration.plugin_name) {
        return Err(Error::new(
            "release_manifest_mismatch",
            "unsupported release declaration schema or plugin name",
        ));
    }

    // A platform-neutral release needs no SSH probe at all.
    let platform = if declaration
        .assets
        .iter()
        .any(|asset| asset.platform != "any")
    {
        platform().await?
    } else {
        "any"
    };
    let selected = declaration.select(platform)?;
    let asset = release.asset(&repo, &selected.name, ASSET_LIMIT)?;
    if asset.size != selected.size || asset.name == RELEASE_DECLARATION {
        return Err(invalid_release(
            "package size or name disagrees with the release assets",
        ));
    }
    if !(asset.name.ends_with(".zip") || asset.name.ends_with(".tar.gz")) {
        return Err(invalid_release("plugin packages must be .zip or .tar.gz"));
    }
    let body = fetch_asset(&fetch, asset, ASSET_LIMIT).await?;
    verify_sha256(Cursor::new(&body), &selected.asset_sha256)?;

    let asset_sha256 = selected.asset_sha256.to_ascii_lowercase();
    let (manifest, tree_sha256) = verify_package(&asset.name, &body, &declaration)?;
    Ok(PreparedRelease {
        meta: ReleaseMeta {
            repo: slug.to_owned(),
            release_id: release.id,
            tag: release.tag_name.clone(),
            plugin_name: declaration.plugin_name,
            version: declaration.version,
        },
        manifest,
        asset: body,
        asset_name: asset.name.clone(),
        asset_sha256,
        tree_sha256,
    })
}

fn decode_release<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|error| invalid_release(&escape(&error.to_string())))
}

fn valid_release_tag(tag: &str) -> bool {
    !tag.contains('\\')
        && !tag.chars().any(|c| c.is_control() || c.is_whitespace())
        && tag.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

async fn fetch_asset(
    fetch: impl AsyncFn(&str, u64, Option<u64>) -> Result<Vec<u8>>,
    asset: &GitHubAsset,
    limit: u64,
) -> Result<Vec<u8>> {
    let body = fetch(&asset.browser_download_url, limit, Some(asset.size)).await?;
    if body.len() as u64 != asset.size {
        return Err(invalid_release(
            "downloaded asset byte count differs from the release size",
        ));
    }
    Ok(body)
}

fn verify_package(
    name: &str,
    body: &[u8],
    declaration: &ReleaseDeclaration,
) -> Result<(PluginManifest, String)> {
    let mut stage = tempfile::Builder::new();
    stage.prefix("ddg-plugin-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        stage.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let stage = stage.tempdir()?;
    #[cfg(windows)]
    ddg_agents_os::fs::ensure_private_dir(stage.path())?;
    let package = stage.path().join("package");
    let archive = Cursor::new(body);
    let tree = if name.ends_with(".zip") {
        extract_zip_with_policy(archive, &package, ExtractPolicy::plugin())
    } else {
        extract_tar_gz_with_policy(archive, &package, ExtractPolicy::plugin())
    }
    .map_err(|error| Error::update(error.code, escape(error.message())))?
    .expect("plugin policy collects package metadata");

    let read = |name: &str| match std::fs::read(package.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let manifest = PluginManifest::parse(
        read("plugin.toml")?.as_deref(),
        read("plugin.json")?.as_deref(),
    )
    .map_err(|error| {
        if error.starts_with(UNSUPPORTED_PLUGIN_PROTOCOL) {
            Error::new(UNSUPPORTED_PLUGIN_PROTOCOL, escape(&error))
        } else {
            invalid_release(&escape(&error))
        }
    })?
    .ok_or_else(|| invalid_release("package is missing its plugin manifest"))?;
    if manifest.name != declaration.plugin_name || manifest.version != declaration.version {
        return Err(Error::new(
            "release_manifest_mismatch",
            "release plugin name/version differs from the package manifest",
        ));
    }
    manifest
        .validate_package_entrypoints()
        .map_err(|error| invalid_release(&escape(&error)))?;
    Ok((manifest, tree.package_tree_sha256))
}

#[cfg(all(test, unix))]
#[test]
fn release_verification_preserves_unsupported_protocol_error() {
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("package");
    std::fs::create_dir(&package).unwrap();
    let declaration = ReleaseDeclaration {
        schema_version: 1, plugin_name: "demo".into(), version: "1".into(), assets: vec![],
    };
    let asset = root.path().join("demo.tar.gz");
    for (protocol, expected) in [("", Some(UNSUPPORTED_PLUGIN_PROTOCOL)),
                                 ("protocol_version = 1", Some(UNSUPPORTED_PLUGIN_PROTOCOL)),
                                 ("protocol_version = 2", None)] {
        std::fs::write(package.join("plugin.toml"),
            format!("name='demo'
version='1'
command=['./demo']
{protocol}
")).unwrap();
        assert!(std::process::Command::new("tar").env("COPYFILE_DISABLE", "1")
            .args(["--format=ustar", "-czf"]).arg(&asset).arg("-C").arg(&package)
            .arg("plugin.toml").status().unwrap().success());
        let bytes = std::fs::read(&asset).unwrap();
        match expected {
            Some(code) => assert_eq!(verify_package("demo.tar.gz", &bytes, &declaration).unwrap_err().code, code),
            None => assert_eq!(verify_package("demo.tar.gz", &bytes, &declaration).unwrap().0.protocol_version, 2),
        }
    }
}

async fn install(target: &AdminTarget<'_>, host: &HostProfile, spec: &str) -> Result<Value> {
    install_from(
        target,
        host,
        spec,
        async |url, limit, exact| Ok(fetch_public_bytes(url, limit, exact).await?),
        |approval| approval.prompt(io::stdin().lock(), io::stderr().lock()),
    )
    .await
}

async fn install_from(
    target: &AdminTarget<'_>,
    host: &HostProfile,
    spec: &str,
    fetch: impl AsyncFn(&str, u64, Option<u64>) -> Result<Vec<u8>>,
    confirm: impl FnOnce(Approval<'_>) -> Result,
) -> Result<Value> {
    let prepared = prepare_release(
        spec,
        async || match target {
            AdminTarget::Ssh(ssh) => ssh.platform().await.map_err(remote_error),
            AdminTarget::Local { .. } => match (std::env::consts::OS, std::env::consts::ARCH) {
                ("windows", "x86_64") => Ok("windows-x86_64"),
                ("windows", "aarch64") => Ok("windows-aarch64"),
                _ => RemotePlatform::current()
                    .map(|p| p.slug())
                    .ok_or_else(|| invalid_release("unsupported local plugin platform")),
            },
        },
        fetch,
    )
    .await?;
    let old = target.inspect(host, &prepared.manifest.name).await?;
    let source = PluginSource::Release {
        repo: prepared.meta.repo.clone(),
        release_id: prepared.meta.release_id,
        tag: prepared.meta.tag.clone(),
        asset_name: prepared.asset_name.clone(),
        asset_sha256: prepared.asset_sha256.clone(),
        package_tree_sha256: prepared.tree_sha256.clone(),
    };
    confirm(Approval {
        host,
        manifest: &prepared.manifest,
        old: &old,
        source: &source,
        hashes: &[
            ("Asset SHA256", &prepared.asset_sha256),
            ("Package tree SHA256", &prepared.tree_sha256),
        ],
    })?;

    let params = ReleaseInstallParams {
        expected_host_id: old.host_id,
        expected_release_meta: prepared.meta,
        asset_name: prepared.asset_name,
        expected_asset_sha256: prepared.asset_sha256,
        expected_tree_sha256: prepared.tree_sha256,
        expected_old_state: old.old_state,
        asset_size: prepared.asset.len() as u64,
    };
    let ack = target.install(&params, &prepared.asset).await.map_err(|mut error| {
        if error.code == "commit_uncertain" {
            error.message.push_str(&format!(
                "; do not retry automatically. First run ddg plugin ls -H {} and compare the tree SHA256 {}",
                line(&host.id), params.expected_tree_sha256,
            ));
        }
        error
    })?;
    Ok(
        json!({"ok": ack.ok, "host": host.id, "plugin": params.expected_release_meta.plugin_name, "source": source}),
    )
}

#[cfg(test)]
#[path = "../tests/support/plugin_release.rs"]
mod release_tests;
