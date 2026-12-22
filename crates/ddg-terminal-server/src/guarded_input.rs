//! Private Core/Holder guarded input. Never negotiate with an older Holder.
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const FEATURE: &str = "session_write_guarded_v1";
pub const WRITE: u8 = 10;
pub const RESULT: u8 = 110;
pub const VT_REPLY: u8 = 11;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guard {
    pub pty_id: u32,
    pub foreground_pid: u32,
}

#[derive(Deserialize, Serialize)]
pub struct Write {
    pub id: u64,
    pub run_generation: u64,
    pub foreground_pid: u32,
    pub text: String,
}

#[derive(Deserialize, Serialize)]
pub struct Result {
    pub id: u64,
    pub outcome: Outcome,
}

#[derive(Deserialize, Serialize)]
pub enum Outcome {
    Written,
    Conflict,
    ForegroundChanged,
    Uncertain,
}

pub fn valid_text(text: &str) -> bool {
    let body = text.strip_suffix('\r').unwrap_or(text);
    (1..=65_536).contains(&text.len())
        && !body.trim().is_empty()
        && !body
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

pub struct PiLaunch {
    pub launcher: PathBuf,
    entry: PathBuf,
    runtime: Option<PathBuf>,
}

fn pi_name(name: &OsStr) -> bool {
    name == "pi" || name == "pi-coding-agent"
}

fn pi_package(entry: &Path) -> bool {
    entry.ends_with("node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js")
        || entry.ends_with("node_modules/@earendil-works/pi-coding-agent/dist/cli.js")
        || entry.ends_with("node_modules/@mariozechner/pi-coding-agent/dist/cli.js")
}

impl PiLaunch {
    pub fn from_spawn(
        spec: &ddg_agents_proto::holder::HolderSpawn,
        login_path: Option<&OsStr>,
    ) -> Option<Self> {
        if spec.auth_policy != ddg_agents_proto::terminal::SpawnAuthPolicy::SessionBridge {
            return None;
        }
        let program = Path::new(spec.argv.first()?);
        let name = program.file_name().filter(|name| pi_name(name))?;
        // Pin the Holder's configured installation, not a command supplied via a per-tab PATH.
        let inherited_path = std::env::var_os("PATH");
        let path = login_path.or(inherited_path.as_deref())?;
        if spec
            .env
            .get("PATH")
            .is_some_and(|value| OsStr::new(value) != path)
        {
            return None;
        }
        let launcher = trusted_program(path, name)?;
        if program.components().count() != 1
            && (!program.is_absolute() || program.canonicalize().ok().as_ref() != Some(&launcher))
        {
            return None;
        }
        let managed_entry = managed_pi_entry(&launcher);
        if pi_package(&launcher) || managed_entry.is_some() {
            if spec.env.contains_key("NODE_OPTIONS") || std::env::var_os("NODE_OPTIONS").is_some() {
                return None;
            }
            let managed_runtime = if managed_entry.is_some() {
                let home = std::env::var_os("HOME");
                let data = std::env::var_os("XDG_DATA_HOME");
                if !managed_env_matches(&spec.env, home.as_deref(), data.as_deref()) {
                    return None;
                }
                managed_node(home.as_deref(), data.as_deref())
            } else {
                None
            };
            let runtime = managed_runtime.or_else(|| trusted_program(path, OsStr::new("node")))?;
            let entry = managed_entry.unwrap_or_else(|| launcher.clone());
            return Some(Self {
                launcher,
                entry,
                runtime: Some(runtime),
            });
        }
        pi_name(launcher.file_name()?).then_some(Self {
            entry: launcher.clone(),
            launcher,
            runtime: None,
        })
    }

    pub fn matches_process(&self, pid: u32) -> bool {
        let Some(bin) = crate::proc_info::process_executable(pid) else {
            return false;
        };
        if self.runtime.is_none() {
            return bin == self.entry;
        }
        let Some((entry, has_pi_title)) = crate::proc_info::pi_process_args(pid) else {
            return false;
        };
        self.matches_node(&bin, entry.as_deref(), has_pi_title)
    }

    fn matches_node(&self, bin: &Path, entry: Option<&Path>, has_pi_title: bool) -> bool {
        // Node blanks the remaining original argv when Pi sets process.title. In that
        // case the exact pinned launcher and Node executable still identify this run.
        self.runtime.as_deref() == Some(bin)
            && match entry {
                Some(entry) => self.entry == entry,
                None => has_pi_title,
            }
    }
}

fn trusted_program(path: &OsStr, name: &OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        if !dir.is_absolute() {
            return None;
        }
        if let Some(file) = executable(&dir.join(name)) {
            return Some(file);
        }
    }
    None
}

#[cfg(unix)]
fn executable(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = path.metadata().ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .then(|| path.canonicalize().ok())
        .flatten()
}

#[cfg(not(unix))]
fn executable(_: &Path) -> Option<PathBuf> {
    None
}

fn managed_env_matches(
    env: &std::collections::BTreeMap<String, String>,
    home: Option<&OsStr>,
    data: Option<&OsStr>,
) -> bool {
    [("HOME", home), ("XDG_DATA_HOME", data)]
        .into_iter()
        .all(|(key, trusted)| {
            env.get(key)
                .is_none_or(|value| Some(OsStr::new(value)) == trusted)
        })
}

fn managed_node(home: Option<&OsStr>, data: Option<&OsStr>) -> Option<PathBuf> {
    let data = data
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|s| PathBuf::from(s).join(".local/share")))?;
    if !data.is_absolute() {
        return None;
    }
    executable(&data.join("pi-node/current/bin/node"))
}

fn managed_pi_entry(launcher: &Path) -> Option<PathBuf> {
    let bin = launcher.parent()?;
    if !bin.ends_with(".pi/agent/bin") {
        return None;
    }
    let install = bin.parent()?.join("install");
    let mut version = String::new();
    std::fs::File::open(install.join("current-version"))
        .ok()?
        .take(128)
        .read_to_string(&mut version)
        .ok()?;
    let version = version.strip_suffix('\n')?;
    if matches!(version, "" | "." | "..")
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    {
        return None;
    }
    let release = install.join("releases").join(version).canonicalize().ok()?;
    let entry = release.join("node_modules/.bin/pi").canonicalize().ok()?;
    (entry.starts_with(release) && pi_package(&entry)).then_some(entry)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use ddg_agents_proto::holder::HolderSpawn;
    use ddg_agents_proto::terminal::SpawnAuthPolicy;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn managed_node_never_uses_a_tab_environment_override() {
        let holder_home = Some(OsStr::new("/holder"));
        let holder_data = Some(OsStr::new("/holder/data"));
        for key in ["HOME", "XDG_DATA_HOME"] {
            assert!(!managed_env_matches(
                &[(key.into(), "/untrusted".into())].into(),
                holder_home,
                holder_data
            ));
        }
        assert!(managed_env_matches(
            &Default::default(),
            holder_home,
            holder_data
        ));
        assert!(managed_env_matches(
            &[
                ("HOME".into(), "/holder".into()),
                ("XDG_DATA_HOME".into(), "/holder/data".into())
            ]
            .into(),
            holder_home,
            holder_data,
        ));
    }

    #[test]
    fn direct_pi_pins_launcher_and_node_even_after_process_title_replaces_argv() {
        let root =
            std::env::temp_dir().join(format!("ddg-pi-identity-{}", crate::paths::random_hex()));
        std::fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let bin = root.join("bin");
        let entry = root.join("node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js");
        let node = bin.join("node");
        for file in [&entry, &node] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"fixture").unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        symlink(&entry, bin.join("pi")).unwrap();
        let mut spec = HolderSpawn {
            session_id: "fixture".into(),
            run_generation: 1,
            argv: vec!["pi".into()],
            env: Default::default(),
            cwd: root.display().to_string(),
            cols: 80,
            rows: 24,
            auth_policy: SpawnAuthPolicy::SessionBridge,
        };
        let launch = PiLaunch::from_spawn(&spec, Some(bin.as_os_str())).unwrap();
        let node = node.canonicalize().unwrap();
        let entry = entry.canonicalize().unwrap();
        assert_eq!(launch.launcher, entry);
        assert!(launch.matches_node(&node, Some(&entry), false));
        let (_, title) = crate::proc_info::pi_args([&b"pi"[..], b"", b""].into_iter()).unwrap();
        assert!(launch.matches_node(&node, None, title));
        assert!(!launch.matches_node(Path::new("/another/install/node"), None, title));
        assert!(!launch.matches_node(&node, Some(Path::new("/another/project/pi.js")), true));
        let (_, title) =
            crate::proc_info::pi_args([&b"pi"[..], b"", b"other"].into_iter()).unwrap();
        assert!(!launch.matches_node(&node, None, title));
        spec.argv = vec!["node".into(), "/another/project/pi.js".into()];
        assert!(PiLaunch::from_spawn(&spec, Some(bin.as_os_str())).is_none());
    }
}
