use super::{HostService, conflict, icon_room, paths};
use ddg_agents_proto::{
    host::browser_tabs::*,
    rpc::{ErrorKind, RpcError},
};
use std::{
    collections::HashSet,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

impl HostService {
    pub(crate) fn browser_tabs_list(
        &self,
        params: BrowserTabsListParams,
        authorize: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<BrowserTabsState, RpcError> {
        let state = self.lock();
        icon_room(&state.catalog, &params.room_id)?;
        let tabs = read(&self.browser_tabs_path(&params.room_id))?;
        authorize()?;
        Ok(tabs)
    }

    pub(crate) fn browser_tabs_save(
        &self,
        params: BrowserTabsSaveParams,
        authorize: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<BrowserTabsState, RpcError> {
        validate_tabs(&params.tabs)?;
        // Serialize the read/check/replace with other saves and room deletion.
        let state = self.lock();
        icon_room(&state.catalog, &params.room_id)?;
        state.ops.check_room_delete(&params.room_id)?;
        save(&self.browser_tabs_path(&params.room_id), params, authorize)
    }

    pub(super) fn remove_browser_tabs(&self, room_id: &str) {
        let path = self.browser_tabs_path(room_id);
        let result = private_parent(&path).and_then(|exists| {
            if exists {
                fs::remove_file(path)
            } else {
                Ok(())
            }
        });
        if result.is_err_and(|err| err.kind() != io::ErrorKind::NotFound) {
            self.audit("browser_tabs_cleanup_failed", room_id);
        }
    }

    pub(super) fn browser_tabs_path(&self, room_id: &str) -> PathBuf {
        self.paths
            .state_dir
            .join("browser-tabs")
            .join(format!("{room_id}.json"))
    }
}

fn storage_error() -> RpcError {
    RpcError::new(
        ErrorKind::Internal,
        "browser tab state storage failed",
        None,
    )
}

fn private_parent(path: &Path) -> io::Result<bool> {
    let dir = path.parent().expect("browser tab state path has a parent");
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o7777 != 0o700 || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    if !metadata.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(windows)]
    ddg_agents_os::fs::ensure_private_dir(dir)?;
    Ok(true)
}

pub(super) fn read(path: &Path) -> Result<BrowserTabsState, RpcError> {
    if !private_parent(path).map_err(|_| storage_error())? {
        return Ok(BrowserTabsState::default());
    }
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    };
    #[cfg(windows)]
    let opened = ddg_agents_os::fs::open_regular(path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BrowserTabsState::default()),
        Err(_) => return Err(storage_error()),
    };
    let metadata = file.metadata().map_err(|_| storage_error())?;
    if !metadata.is_file() || metadata.len() > MAX_BROWSER_TABS_BYTES as u64 {
        return Err(storage_error());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o7777 != 0o600 || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(storage_error());
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_BROWSER_TABS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| storage_error())?;
    if bytes.len() > MAX_BROWSER_TABS_BYTES {
        return Err(storage_error());
    }
    let state: BrowserTabsState = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
    validate_tabs(&state.tabs).map_err(|_| storage_error())?;
    Ok(state)
}

pub(super) fn save(
    path: &Path,
    params: BrowserTabsSaveParams,
    authorize: impl FnOnce() -> Result<(), RpcError>,
) -> Result<BrowserTabsState, RpcError> {
    if params.revision != read(path)?.revision {
        return Err(conflict(
            "browser tab revision changed; reload before saving",
        ));
    }
    let state = BrowserTabsState {
        revision: params
            .revision
            .checked_add(1)
            .ok_or_else(|| conflict("browser tab revision exhausted"))?,
        tabs: params.tabs,
    };
    let bytes = serde_json::to_vec(&state).map_err(|_| storage_error())?;
    if bytes.len() > MAX_BROWSER_TABS_BYTES {
        return Err(RpcError::invalid_params(
            "browser tab state exceeds storage limit",
        ));
    }
    authorize()?;
    ddg_agents_os::fs::ensure_private_dir(
        path.parent().expect("browser tab state path has a parent"),
    )
    .map_err(|_| storage_error())?;
    paths::write_atomic(path, &bytes).map_err(|_| storage_error())?;
    Ok(state)
}

fn validate_tabs(tabs: &[BrowserTab]) -> Result<(), RpcError> {
    let valid_id = |id: &str| {
        (1..=MAX_BROWSER_TAB_ID_BYTES).contains(&id.len()) && !id.chars().any(char::is_control)
    };
    let mut ids = HashSet::new();
    if tabs.len() > MAX_BROWSER_TABS {
        return Err(RpcError::invalid_params("too many browser tabs"));
    }
    for tab in tabs {
        if !valid_id(&tab.id)
            || !valid_id(&tab.profile)
            || matches!(tab.profile.as_str(), "." | "..")
            || !tab
                .profile
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || !ids.insert(&tab.id)
        {
            return Err(RpcError::invalid_params(
                "invalid browser tab or profile ID",
            ));
        }
        if tab.history.len() > MAX_BROWSER_HISTORY || tab.index >= tab.history.len().max(1) {
            return Err(RpcError::invalid_params(
                "invalid browser tab history or index",
            ));
        }
        if !tab.history.iter().all(|url| valid_url(url)) {
            return Err(RpcError::invalid_params(
                "browser tab history requires HTTP(S) URLs without credentials",
            ));
        }
    }
    Ok(())
}

pub(super) fn valid_url(raw: &str) -> bool {
    if raw.len() > MAX_BROWSER_URL_BYTES
        || raw.contains('\\')
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // The URL parser discards empty userinfo (e.g. https://@example.org/).
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || authority.is_empty()
        || authority.contains('@')
    {
        return false;
    }
    url::Url::parse(raw).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none()
    })
}

#[cfg(all(test, unix))]
mod tests;
