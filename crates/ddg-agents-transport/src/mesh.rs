//! Private IPC for the G1 sidecar; never retry an ambiguous mutation.
use ddg_agents_os::ipc::{AsyncStream, connect_async};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub daemon_boot_id: String,
    pub epoch: u64,
    pub cloud_origin: String,
    pub account_id: String,
    pub organization_id: String,
    pub operator_session_id: String,
}

#[derive(Clone)]
pub struct OperatorDial {
    pub socket: PathBuf,
    pub scope: Scope,
    /// Target host's Cloud mesh incarnation, not the operator's node ID.
    pub target_mesh_node_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    Denied,
    Stale,
    Invalid,
    Duplicate,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "mesh sidecar unavailable",
            Self::Denied => "mesh sidecar denied access",
            Self::Stale => "mesh context changed",
            Self::Invalid => "invalid mesh IPC exchange",
            Self::Duplicate => "duplicate mesh preview binding",
        })
    }
}
impl std::error::Error for Error {}

pub async fn open<T: DeserializeOwned>(
    path: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<(T, BufReader<AsyncStream>), Error> {
    tokio::time::timeout(timeout, async {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let meta = std::fs::symlink_metadata(path).map_err(|_| Error::Unavailable)?;
            if !meta.file_type().is_socket()
                || meta.mode() & 0o777 != 0o600
                || meta.uid() != unsafe { libc::geteuid() }
            {
                return Err(Error::Denied);
            }
        }
        // Windows connect_async verifies the named pipe owner before returning.
        let mut stream = connect_async(path).await.map_err(|e| match e.kind() {
            io::ErrorKind::PermissionDenied => Error::Denied,
            _ => Error::Unavailable,
        })?;
        #[cfg(unix)]
        {
            use ddg_agents_os::ipc::{peer_credentials, peer_is_current_user};
            if !peer_credentials(&stream).is_ok_and(|p| peer_is_current_user(&p)) {
                return Err(Error::Denied);
            }
        }
        let mut wire = serde_json::to_vec(&json!({"method": method, "params": params}))
            .map_err(|_| Error::Invalid)?;
        wire.push(b'\n');
        stream
            .write_all(&wire)
            .await
            .map_err(|_| Error::Unavailable)?;
        let mut reader = BufReader::new(stream);
        let reply = event::<Value>(&mut reader)
            .await?
            .ok_or(Error::Unavailable)?;
        if let Some(error) = reply.get("error") {
            return Err(match error.as_str() {
                Some("stale_context") => Error::Stale,
                Some("access_denied") => Error::Denied,
                Some("invalid_request") => Error::Invalid,
                Some("duplicate_binding") => Error::Duplicate,
                _ => Error::Unavailable,
            });
        }
        let result = reply.get("result").ok_or(Error::Invalid)?;
        Ok((T::deserialize(result).map_err(|_| Error::Invalid)?, reader))
    })
    .await
    .map_err(|_| Error::Unavailable)?
}

pub async fn event<T: DeserializeOwned>(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<T>, Error> {
    let mut line = Vec::new();
    loop {
        let chunk = reader.fill_buf().await.map_err(|_| Error::Unavailable)?;
        if chunk.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(Error::Invalid)
            };
        }
        let end = chunk.iter().position(|b| *b == b'\n');
        let n = end.map_or(chunk.len(), |i| i + 1);
        if line.len() + n > 1024 * 1024 {
            return Err(Error::Invalid);
        }
        line.extend_from_slice(&chunk[..n]);
        reader.consume(n);
        if end.is_some() {
            return serde_json::from_slice(&line)
                .map(Some)
                .map_err(|_| Error::Invalid);
        }
    }
}

pub async fn call<T: DeserializeOwned>(
    path: &Path,
    method: &str,
    params: Value,
) -> Result<T, Error> {
    open(path, method, params, Duration::from_secs(2))
        .await
        .map(|(result, _)| result)
}
