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
            opencode: env::var_os("XDG_CONFIG_HOME")
                .filter(|p| !p.is_empty())
                .map_or_else(|| home.join(".config"), PathBuf::from)
                .join("opencode"),
            home,
            path: env::var_os("PATH").map_or_else(Vec::new, |p| env::split_paths(&p).collect()),
        })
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
        Self::with_account(Account::current())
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
