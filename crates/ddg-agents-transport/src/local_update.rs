use crate::dial::{DialError, DialErrorKind, DialPolicy, dial_with_policy, sanitize_dial_error};
use crate::profile::{HostProfile, HostTransport};
use ddg_agents_proto::host::HostHelloResult;
use ddg_agents_update::{
    UpdateError, UpdateErrorCode as Code, manager::{UpdatePaths, recorded_state},
    rollback::reject_legacy_rollback, state::UpdateState, version::ReleaseTag,
};
use std::{path::Path, time::Duration};

fn dial_error(err: DialError) -> UpdateError {
    let code = match err.kind {
        DialErrorKind::ProtocolIncompatible => Code::ProtocolIncompatible,
        DialErrorKind::InvalidProfile
        | DialErrorKind::SecurityBlocked
        | DialErrorKind::HostKeyMismatch
        | DialErrorKind::AuthRequired
        | DialErrorKind::HostIdMismatch => Code::HostSecurityBlocked,
        DialErrorKind::HostNotInstalled | DialErrorKind::Unavailable => Code::NetworkError,
    };
    UpdateError::new(code, sanitize_dial_error(&err.message))
}

pub async fn preflight_local_update(
    paths: &UpdatePaths, install: &Path,
) -> Result<(UpdateState, Option<HostHelloResult>), UpdateError> {
    let storage = |error: std::io::Error| UpdateError::new(Code::InstallDirNotWritable, error.to_string());
    let install = install.to_string_lossy();
    let legacy = |reason| UpdateError::legacy_migration("local", &install, reason);
    reject_legacy_rollback(&paths.rollback_dir(), None, "local", &install)?;
    let recorded = recorded_state(&paths.state_dir)?;
    reject_legacy_rollback(&paths.rollback_dir(), recorded.as_ref().and_then(|s| s.rollback.as_ref()), "local", &install)?;
    let run = ddg_agents_os::paths::run_dir().map_err(storage)?;
    let socket = run.join("host.sock");
    let hello = if local_socket(&socket).await?.is_some() {
        let target = HostProfile {
            transport: HostTransport::Local { sock_path: Some(socket.to_string_lossy().into_owned()) },
            ..HostProfile::local_default()
        };
        let hello = dial_with_policy(&target, "ddg-update", DialPolicy::Standard).await.map_err(dial_error)?.hello;
        validate_update_metadata(&hello, false, "local", &install)?;
        if local_socket(&run.join("host-admin.sock")).await?.is_none() {
            return Err(UpdateError::new(Code::DaemonSwapFailedRollbackFailed,
                "A versioned Host is missing its admin socket"));
        }
        Some(hello)
    } else {
        let state = recorded.as_ref().ok_or_else(|| legacy("Stopped Host has no recorded version"))?;
        ReleaseTag::parse(&state.current_version).map_err(|_| legacy("Stopped Host has no valid recorded version"))?;
        None
    };
    if hello.as_ref().is_none_or(|h| h.terminal_server_version.is_none())
        && let Some(stream) = local_socket(&run.join("terminal.sock")).await?
        && !local_core_has_version(stream).await?
    {
        return Err(legacy("Running Core omitted version metadata"));
    }
    Ok((recorded.unwrap_or_default(), hello))
}

async fn local_socket(path: &Path) -> Result<Option<ddg_agents_os::ipc::AsyncStream>, UpdateError> {
    use ddg_agents_os::ipc::{connect_async, peer_credentials, peer_is_current_user};
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    match connect_async(path).await {
        Ok(stream) if peer_credentials(&stream).is_ok_and(|peer| peer_is_current_user(&peer)) => Ok(Some(stream)),
        Ok(_) => Err(UpdateError::new(Code::HostSecurityBlocked, "Local socket peer is not the current user")),
        Err(error) if matches!(error.kind(), NotFound | ConnectionRefused) => Ok(None),
        Err(error) => Err(UpdateError::new(Code::NetworkError, error.to_string())),
    }
}

async fn local_core_has_version(mut stream: ddg_agents_os::ipc::AsyncStream) -> Result<bool, UpdateError> {
    use ddg_agents_proto::{rpc::{Request, Response}, terminal::{HelloResult, PROTOCOL_VERSION}};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let protocol = |reason: &str| UpdateError::new(Code::ProtocolIncompatible, reason);
    let reply = tokio::time::timeout(Duration::from_secs(5), async {
        let request = Request::new(1, "hello", serde_json::json!({"protocol_version": PROTOCOL_VERSION, "framed": false}));
        let mut raw = serde_json::to_vec(&request)?;
        raw.push(b'\n');
        stream.write_all(&raw).await?;
        let mut reply = String::new();
        BufReader::new(stream).take(64 * 1024).read_line(&mut reply).await?;
        Ok::<_, std::io::Error>(reply)
    }).await.map_err(|_| protocol("Local Core hello timed out"))?.map_err(|err| protocol(&err.to_string()))?;
    let reply: Response = serde_json::from_str(&reply).map_err(|_| protocol("Invalid local Core hello"))?;
    let hello: HelloResult = reply.result.filter(|_| reply.id == 1 && reply.error.is_none())
        .and_then(|result| serde_json::from_value(result).ok())
        .ok_or_else(|| protocol("Local Core did not return hello metadata"))?;
    Ok(hello.app_version.is_some())
}

fn validate_update_metadata(
    hello: &HostHelloResult, core_live: bool, target: &str, install: &str,
) -> Result<(), UpdateError> {
    let legacy = |reason| UpdateError::legacy_migration(target, install, reason);
    if hello.app_version.is_none() || hello.platform.is_none() {
        return Err(legacy("Running Host omitted version or platform metadata"));
    }
    if hello.terminal_server_version.is_none()
        && (core_live || hello.holder_protocol_version.is_some() || hello.active_pty_count.is_some())
    {
        return Err(legacy("Running Core omitted version metadata"));
    }
    Ok(())
}
