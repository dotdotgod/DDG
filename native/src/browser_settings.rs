use ddg_agents_os::{
    fs::{ensure_private_dir, write_atomic},
    lock::FileLock,
    paths,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

mod panel;
pub(super) use panel::{NameInput, Panel};

pub(crate) struct Launch {
    pub key: Option<String>,
    pub label: String,
    pub folder: PathBuf,
    pub ask: bool,
}

pub(crate) fn launch(room: Option<&str>) -> Result<Launch, String> {
    Config::load(&config_path().map_err(|e| e.to_string())?)?.launch(room)
}

pub(crate) fn restore(room: &str, key: &str) -> Result<Launch, String> {
    let config = Config::load(&config_path().map_err(|e| e.to_string())?)?;
    let target = std::iter::once(Target::Default)
        .chain(std::iter::once(Target::workspace(room)))
        .chain(config.custom.keys().cloned().map(Target::Custom))
        .find(|target| target.key().as_deref() == Some(key))
        .ok_or("This browser profile is not on this device. Select a replacement in Browser settings.")?;
    config.launch_target(&target)
}

fn config_path() -> io::Result<PathBuf> {
    Ok(paths::config_dir()?.join("browser").join("settings.json"))
}

fn history_dir() -> io::Result<PathBuf> {
    Ok(paths::state_dir()?.join("native/browser/history"))
}

fn key(scope: &[u8], id: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ddg-browser/");
    hash.update(scope);
    hash.update(b"\0");
    hash.update(id);
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn default_folder() -> Result<PathBuf, String> {
    std::env::home_dir()
        .map(|home| home.join("Downloads"))
        .filter(|path| valid_path(path))
        .ok_or_else(|| "Could not locate Downloads. Choose a download folder in Settings.".into())
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute() && path.to_str().is_some_and(|s| !s.contains('\0'))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && name == super::sanitize_display_text(name, 80)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Selection {
    Default,
    Workspace,
    Custom(String),
    #[default]
    Incognito,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Target {
    #[default]
    Common,
    Default,
    Workspace(String),
    Custom(String),
    Incognito,
}

impl Target {
    fn workspace(room: &str) -> Self {
        Self::Workspace(key(b"workspace", room.as_bytes()))
    }

    fn key(&self) -> Option<String> {
        match self {
            Self::Default => Some(key(b"default", b"")),
            Self::Workspace(key) => Some(key.clone()),
            Self::Custom(id) => Some(key(b"custom", id.as_bytes())),
            Self::Common | Self::Incognito => None,
        }
    }

    fn selection(&self) -> Option<Selection> {
        match self {
            Self::Common => None,
            Self::Default => Some(Selection::Default),
            Self::Workspace(_) => Some(Selection::Workspace),
            Self::Custom(id) => Some(Selection::Custom(id.clone())),
            Self::Incognito => Some(Selection::Incognito),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Prefs {
    folder: Option<PathBuf>,
    ask: Option<bool>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Profile {
    prefs: Prefs,
    extensions: Vec<Extension>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Custom {
    name: String,
    profile: Profile,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    selected: Selection,
    common: Prefs,
    default: Profile,
    workspaces: BTreeMap<String, Profile>,
    custom: BTreeMap<String, Custom>,
    incognito: Prefs,
}

impl Config {
    fn load(path: &Path) -> Result<Self, String> {
        let config: Self =
            read_json(path).map_err(|e| format!("Could not read Browser settings: {e}"))?;
        config.validate()?;
        Ok(config)
    }

    fn change(
        path: &Path,
        edit: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<Self, String> {
        let persist = |e| format!("Could not save Browser settings: {e}");
        ensure_private_dir(path.parent().expect("settings path has a parent")).map_err(persist)?;
        let _lock = FileLock::try_lock_exclusive(&path.with_extension("lock")).map_err(persist)?;
        let mut next = Self::load(path)?;
        edit(&mut next)?;
        next.validate()?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > JSON_LIMIT {
            return Err("Browser settings exceed 1 MiB.".into());
        }
        write_atomic(path, &bytes).map_err(persist)?;
        Ok(next)
    }

    fn validate(&self) -> Result<(), String> {
        if let Selection::Custom(id) = &self.selected
            && !self.custom.contains_key(id)
        {
            return Err("The selected custom browser profile no longer exists.".into());
        }
        let profiles = std::iter::once(&self.default)
            .chain(self.workspaces.values())
            .chain(self.custom.values().map(|c| &c.profile));
        let valid_prefs = |prefs: &Prefs| prefs.folder.as_deref().is_none_or(valid_path);
        if !valid_prefs(&self.common)
            || !valid_prefs(&self.incognito)
            || !self.workspaces.keys().all(|id| valid_key(id))
            || !self
                .custom
                .iter()
                .all(|(id, c)| valid_key(id) && valid_name(&c.name))
            || !profiles
                .into_iter()
                .all(|p| valid_prefs(&p.prefs) && p.extensions.iter().all(Extension::valid))
        {
            return Err("Browser settings contain invalid folders or profile metadata.".into());
        }
        Ok(())
    }

    fn launch(&self, room: Option<&str>) -> Result<Launch, String> {
        let target = match &self.selected {
            Selection::Default => Target::Default,
            Selection::Workspace => Target::workspace(
                room.filter(|r| !r.trim().is_empty())
                    .ok_or("Workspace Browser requires a local parent room.")?,
            ),
            Selection::Custom(id) => Target::Custom(id.clone()),
            Selection::Incognito => Target::Incognito,
        };
        self.launch_target(&target)
    }

    fn launch_target(&self, target: &Target) -> Result<Launch, String> {
        let label = match target {
            Target::Common | Target::Default => "Default",
            Target::Workspace(_) => "Workspace",
            Target::Custom(id) => self.custom[id].name.as_str(),
            Target::Incognito => "Incognito",
        };
        Ok(Launch {
            key: target.key(),
            label: label.into(),
            folder: self.folder(target)?.0,
            ask: self.ask(target).0,
        })
    }

    fn profile(&self, target: &Target) -> Option<&Profile> {
        match target {
            Target::Default => Some(&self.default),
            Target::Workspace(key) => self.workspaces.get(key),
            Target::Custom(id) => self.custom.get(id).map(|c| &c.profile),
            _ => None,
        }
    }

    fn profile_mut(&mut self, target: &Target) -> Result<&mut Profile, String> {
        match target {
            Target::Default => Some(&mut self.default),
            Target::Workspace(key) => Some(self.workspaces.entry(key.clone()).or_default()),
            Target::Custom(id) => self.custom.get_mut(id).map(|c| &mut c.profile),
            _ => None,
        }
        .ok_or_else(|| "Select an existing persistent browser profile.".into())
    }

    fn prefs(&self, target: &Target) -> Option<&Prefs> {
        match target {
            Target::Common => Some(&self.common),
            Target::Incognito => Some(&self.incognito),
            _ => self.profile(target).map(|p| &p.prefs),
        }
    }

    fn prefs_mut(&mut self, target: &Target) -> Result<&mut Prefs, String> {
        match target {
            Target::Common => Ok(&mut self.common),
            Target::Incognito => Ok(&mut self.incognito),
            _ => Ok(&mut self.profile_mut(target)?.prefs),
        }
    }

    // The boolean distinguishes a value set here from an inherited or system value.
    fn folder(&self, target: &Target) -> Result<(PathBuf, bool), String> {
        if let Some(path) = self.prefs(target).and_then(|p| p.folder.clone()) {
            Ok((path, true))
        } else {
            Ok((
                self.common.folder.clone().map_or_else(default_folder, Ok)?,
                false,
            ))
        }
    }

    fn ask(&self, target: &Target) -> (bool, bool) {
        if let Some(value) = self.prefs(target).and_then(|p| p.ask) {
            (value, true)
        } else {
            (self.common.ask.unwrap_or(true), false)
        }
    }

    fn name_custom(&mut self, id: &str, name: &str, create: bool) -> Result<(), String> {
        let name = name.trim();
        if !valid_name(name) {
            return Err("Enter a profile name of 1–80 characters.".into());
        }
        if self
            .custom
            .iter()
            .any(|(other, c)| other != id && c.name.to_lowercase() == name.to_lowercase())
        {
            return Err("A custom profile already uses that name.".into());
        }
        if create {
            if self.custom.contains_key(id) {
                return Err("Could not assign a new profile ID. Try again.".into());
            }
            self.custom.insert(
                id.into(),
                Custom {
                    name: name.into(),
                    profile: Profile::default(),
                },
            );
        } else {
            self.custom
                .get_mut(id)
                .ok_or("This custom profile no longer exists.")?
                .name = name.into();
        }
        Ok(())
    }
}

const JSON_LIMIT: u64 = 1024 * 1024;

fn read_json<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match read_regular(path, JSON_LIMIT) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(err) => Err(err),
    }
}

fn read_regular(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?
    };
    #[cfg(windows)]
    let file = ddg_agents_os::fs::open_regular(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("file is too large"));
    }
    Ok(bytes)
}

fn history(dir: &Path, key: &str) -> io::Result<Vec<String>> {
    let path = history_path(dir, key)?;
    let paths: Vec<String> = read_json(&path)?;
    if paths.len() > 100 || paths.iter().any(|p| !valid_path(Path::new(p))) {
        return Err(io::Error::other("invalid completed download history"));
    }
    Ok(paths)
}

fn history_path(dir: &Path, key: &str) -> io::Result<PathBuf> {
    if !valid_key(key) {
        return Err(io::Error::other("invalid browser profile key"));
    }
    Ok(dir.join(format!("{key}.json")))
}

fn clear_history(dir: &Path, key: &str) -> io::Result<()> {
    let path = history_path(dir, key)?;
    ensure_private_dir(dir)?;
    let _lock = FileLock::try_lock_exclusive(&path.with_extension("lock"))?;
    write_atomic(&path, b"[]")
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Extension {
    folder: PathBuf,
    name: String,
    version: String,
}

impl Extension {
    fn inspect(folder: PathBuf) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Manifest {
            manifest_version: u32,
            name: String,
            version: String,
        }
        let folder = selected_folder(folder)?;
        let bytes = read_regular(&folder.join("manifest.json"), JSON_LIMIT)
            .map_err(|e| format!("Could not open the extension's manifest.json: {e}"))?;
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Invalid extension manifest: {e}"))?;
        if manifest.manifest_version != 3 {
            return Err("Choose an unpacked Manifest V3 extension.".into());
        }
        let extension = Self {
            folder,
            name: manifest.name,
            version: manifest.version,
        };
        if !extension.valid() {
            return Err("The extension manifest needs a valid name and version.".into());
        }
        Ok(extension)
    }

    fn valid(&self) -> bool {
        let parts: Vec<_> = self.version.split('.').collect();
        valid_path(&self.folder)
            && !self.name.trim().is_empty()
            && parts.len() <= 4
            && parts.iter().any(|p| *p != "0")
            && parts
                .iter()
                .all(|p| p.parse::<u16>().is_ok_and(|value| value.to_string() == *p))
    }
}

fn selected_folder(path: PathBuf) -> Result<PathBuf, String> {
    let path = path
        .canonicalize()
        .map_err(|e| format!("Could not open the selected folder: {e}"))?;
    if !valid_path(&path) || !path.is_dir() {
        return Err("Choose an existing folder with a supported path.".into());
    }
    Ok(path)
}

#[cfg(test)]
mod tests;
