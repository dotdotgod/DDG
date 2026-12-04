//! Built-ins authorize allowlisted resume commands after local preflight.
//! Preflight cannot pin checked files through CLI open, verify an authenticated
//! provider account, or prove idle-open or session lifecycle behavior. OpenCode
//! does not preflight conversation records: its selector can create on missing IDs.
mod antigravity;
mod claude;
mod codex;
mod opencode;
mod pi;

use crate::resume_store::{Binding, ResumeAdapter, ResumeAdapterRegistry, canonical_dir};
use ddg_agents_proto::host::{AgentLaunchMode, TabRecord};
use serde_json::Value;
use std::{
    env, fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) const PROVIDERS: &[(&str, &str)] = &[
    ("pi", "pi"),
    ("antigravity", "agy"),
    ("claude-code", "claude"),
    ("codex", "codex"),
    ("opencode", "opencode"),
];

#[derive(Clone)]
pub(crate) struct Account {
    pub home: PathBuf,
    pub pi: PathBuf,
    pub claude: PathBuf,
    pub codex: PathBuf,
    #[cfg(unix)]
    pub opencode: PathBuf,
    pub path: Vec<PathBuf>,
}

impl Account {
    pub fn current() -> Option<Self> {
        let home = PathBuf::from(env::var_os("HOME")?);
        home.is_absolute().then(|| Self {
            pi: env::var_os("PI_CODING_AGENT_DIR")
                .map_or_else(|| home.join(".pi/agent"), PathBuf::from),
            claude: env::var_os("CLAUDE_CONFIG_DIR")
                .map_or_else(|| home.join(".claude"), PathBuf::from),
            codex: env::var_os("CODEX_HOME").map_or_else(|| home.join(".codex"), PathBuf::from),
            #[cfg(unix)]
            opencode: env::var_os("XDG_CONFIG_HOME")
                .filter(|p| !p.is_empty())
                .map_or_else(|| home.join(".config"), PathBuf::from)
                .join("opencode"),
            home,
            path: env::var_os("PATH").map_or_else(Vec::new, |p| env::split_paths(&p).collect()),
        })
    }

    fn current_for_resume() -> Option<Self> {
        // Hook discovery and version probes use Account::current() with inherited PATH.
        let mut account = Self::current()?;
        if let Some(path) = ddg_agents_os::shell::cached_login_path() {
            account.path = env::split_paths(path).collect();
        }
        Some(account)
    }

    pub fn executable(&self, name: &str) -> Option<PathBuf> {
        self.path
            .iter()
            .filter(|p| p.is_absolute())
            .map(|p| p.join(name))
            .find(|p| executable(p))
    }
}

pub(crate) fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            && std::ffi::CString::new(path.as_os_str().as_bytes())
                .is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) == 0 })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

pub(crate) fn full_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || matches!(b, b'a'..=b'f')
            }
        })
}

// Non-canonical roots (including links) do not attest to the account's store.
fn local_dir(path: &Path) -> bool {
    path.to_str().is_some_and(canonical_dir) && owned(path)
}

fn owned(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.symlink_metadata()
            .is_ok_and(|m| m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn store<'a>(binding: &Binding, root: &'a Path) -> Option<&'a Path> {
    // store_scope is an assertion, not authority to choose a store.
    (local_dir(root)
        && binding
            .store_scope
            .as_deref()
            .is_none_or(|scope| Some(scope) == root.to_str()))
    .then_some(root)
}

fn header(path: &Path) -> Option<Value> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    if !owned(path) {
        return None;
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return None;
        }
    }
    let mut bytes = Vec::new();
    const MAX: usize = 64 * 1024;
    BufReader::new(file)
        .take(MAX as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .ok()?;
    (bytes.len() <= MAX)
        .then(|| serde_json::from_slice(&bytes).ok())
        .flatten()
}

fn unique_file(root: &Path, depth: usize, matches_name: impl Fn(&str) -> bool) -> Option<PathBuf> {
    fn visit(
        root: &Path,
        depth: usize,
        budget: &mut usize,
        found: &mut Option<PathBuf>,
        predicate: &impl Fn(&str) -> bool,
    ) -> Option<()> {
        for entry in fs::read_dir(root).ok()? {
            *budget = budget.checked_sub(1)?;
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if let Some(name) = entry.file_name().to_str()
                && predicate(name)
            {
                if !kind.is_file() || found.replace(entry.path()).is_some() {
                    return None;
                }
            } else if depth > 0 && kind.is_dir() && local_dir(&entry.path()) {
                visit(&entry.path(), depth - 1, budget, found, predicate)?;
            }
        }
        Some(())
    }
    let mut found = None;
    visit(root, depth, &mut 50_000, &mut found, &matches_name)?;
    found
}

fn argv(account: &Account, bin: &str, flag: &str, id: &str) -> Option<Vec<String>> {
    Some(vec![
        account.executable(bin)?.to_str()?.to_owned(),
        flag.to_owned(),
        id.to_owned(),
    ])
}

type Candidate = fn(&Account, &Binding) -> Option<Vec<String>>;

struct Builtin {
    provider: &'static str,
    binary: &'static str,
    candidate: Candidate,
    account: Option<Arc<Account>>,
}

impl ResumeAdapter for Builtin {
    fn supports(&self, _: AgentLaunchMode) -> bool {
        true
    }
    fn strict_open_argv(&self, binding: &Binding, tab: &TabRecord) -> Option<Vec<String>> {
        if self.provider != binding.provider
            || tab.run_generation != binding.generation
            || tab.worktree_scope.as_ref().is_some_and(|scope| {
                !canonical_dir(&scope.worktree_path)
                    || !Path::new(&binding.canonical_cwd).starts_with(&scope.worktree_path)
            })
        {
            return None;
        }
        let account = self.account.as_deref()?;
        // Reject a missing executable before scanning session stores during projection.
        account.executable(self.binary)?;
        (self.candidate)(account, binding)
    }
}

impl ResumeAdapterRegistry {
    pub(crate) fn with_builtin_adapters() -> Self {
        Self::with_account(Account::current_for_resume())
    }

    fn with_account(account: Option<Account>) -> Self {
        let account = account.map(Arc::new);
        let candidates: [Candidate; 5] = [
            pi::candidate,
            antigravity::candidate,
            claude::candidate,
            codex::candidate,
            opencode::candidate,
        ];
        Self(
            PROVIDERS
                .iter()
                .zip(candidates)
                .map(|(&(provider, binary), candidate)| {
                    let adapter = Builtin {
                        provider,
                        binary,
                        candidate,
                        account: account.clone(),
                    };
                    (provider, Box::new(adapter) as Box<dyn ResumeAdapter>)
                })
                .collect(),
        )
    }
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
#[test]
fn strict_resume_finds_provider_on_login_path_only() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::process::Command;

    const FIXTURE: &str = "DDG_TEST_RESUME_LOGIN_PATH";
    const ID: &str = "11111111-1111-4111-8111-111111111111";
    if let Some(root) = env::var_os(FIXTURE).map(PathBuf::from) {
        let bin = root.join("login tools/pi");
        let cwd = root.join("work");
        let tab: TabRecord = serde_json::from_value(serde_json::json!({
            "id": "ses_fixture", "run_generation": 1, "runtime": {"state": "stopped_after_reboot"}
        }))
        .unwrap();
        let binding = Binding {
            provider: "pi".into(),
            conversation_id: ID.into(),
            canonical_cwd: cwd.to_str().unwrap().into(),
            store_scope: None,
            launch_mode: AgentLaunchMode::Direct,
            invocation_nonce: "synthetic".into(),
            generation: 1,
            rev: 1,
        };
        let registry = ResumeAdapterRegistry::with_builtin_adapters();
        assert_eq!(
            registry.0["pi"].strict_open_argv(&binding, &tab),
            Some(vec![
                bin.to_str().unwrap().into(),
                "--session".into(),
                ID.into()
            ])
        );
        // Hook discovery and its --version subprocess still use inherited PATH.
        let inherited = root.join("inherited");
        let account = Account::current().unwrap();
        assert!(account.executable("pi").is_none());
        assert_eq!(account.path, vec![inherited.clone()]);
        assert_eq!(env::var_os("PATH").as_deref(), Some(inherited.as_os_str()));
        return;
    }

    let root = env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(crate::paths::random_hex());
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let cwd = root.join("work");
    let inherited = root.join("inherited");
    let login = root.join("login tools");
    for dir in [&cwd, &inherited, &login] {
        fs::create_dir(dir).unwrap();
    }
    let cwd = cwd.to_str().unwrap();
    let project = root.join(".pi/agent/sessions").join(format!(
        "--{}--",
        cwd.trim_start_matches('/').replace(['/', '\\', ':'], "-")
    ));
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join(format!("fixture_{ID}.jsonl")),
        format!(
            "{}\n",
            serde_json::json!({"type":"session","version":3,"id":ID,"cwd":cwd})
        ),
    )
    .unwrap();
    let shell = root.join("sh");
    for (path, script) in [
        (
            &shell,
            "#!/bin/sh\nprintf '%s%s%s' \"$DDG_PATH_START\" \"$HOME/login tools\" \"$DDG_PATH_END\"\n",
        ),
        (&login.join("pi"), "#!/bin/sh\nexit 99\n"),
    ] {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let output = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "resume_adapters::strict_resume_finds_provider_on_login_path_only",
            "--nocapture",
        ])
        .env_clear()
        .env(FIXTURE, &root)
        .env("HOME", &root)
        .env("ZDOTDIR", &root)
        .env("SHELL", &shell)
        .env("PATH", &inherited)
        .env("DDG_DISABLE_LOGIN_PATH_IMPORT", "0")
        .output();
    fs::remove_dir_all(root).unwrap();
    let output = output.unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
