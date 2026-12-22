use crate::{Action, Args, Error, Output, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MANIFEST: &str = ".ddg-skill.json";
const HUB: &str = include_str!("SKILL.md");
macro_rules! references {
    ($($topic:literal),*) => {
        &[$(($topic, include_str!(concat!("references/", $topic, ".md")))),*]
    };
}
const REFERENCES: &[(&str, &str)] = references!(
    "terminal",
    "agent",
    "orchestration",
    "browser",
    "annotation",
    "device",
    "cloud",
    "worktree",
    "plugin",
    "troubleshooting"
);

pub(super) fn manual(topic: Option<&str>) -> Result<String> {
    match topic {
        None => Ok(HUB.into()),
        Some("all") => Ok(std::iter::once(HUB)
            .chain(REFERENCES.iter().map(|&(_, body)| body))
            .collect::<Vec<_>>()
            .join("\n")),
        Some(name) => REFERENCES
            .iter()
            .find_map(|&(topic, body)| (topic == name).then(|| body.to_owned()))
            .ok_or_else(|| Error::usage("unknown skill topic; see ddg --skill")),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: String,
    files: BTreeMap<String, String>,
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

enum Status {
    Missing,
    Current,
    Outdated,
    Modified(PathBuf),
}

fn inspect(dir: &Path, bundled: &Manifest) -> Result<Status> {
    let refs = dir.join("references");
    for path in [dir, &refs] {
        if metadata(path)?.is_some_and(|m| !m.is_dir()) {
            return Ok(Status::Modified(path.into()));
        }
    }
    let path = dir.join(MANIFEST);
    let installed = match metadata(&path)? {
        None => None,
        Some(m) if m.is_file() => {
            let Ok(manifest) = serde_json::from_slice::<Manifest>(&fs::read(&path)?) else {
                return Ok(Status::Modified(path));
            };
            if !manifest.files.contains_key("SKILL.md")
                || manifest
                    .files
                    .keys()
                    .any(|k| !bundled.files.contains_key(k))
            {
                return Ok(Status::Modified(path));
            }
            Some(manifest)
        }
        Some(_) => return Ok(Status::Modified(path)),
    };
    let mut missing = installed.is_none();
    // Only embedded paths can be read or written, never paths supplied by the manifest.
    for name in bundled.files.keys() {
        let path = dir.join(name);
        let Some(meta) = metadata(&path)? else {
            missing = true;
            continue;
        };
        let recorded = installed.as_ref().and_then(|m| m.files.get(name));
        if !meta.is_file() || recorded.is_none() || recorded != Some(&digest(&fs::read(&path)?)) {
            return Ok(Status::Modified(path));
        }
    }
    Ok(if missing {
        Status::Missing
    } else if installed.is_some_and(|m| m.files == bundled.files) {
        Status::Current
    } else {
        Status::Outdated
    })
}

fn publish(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

pub fn run(args: &Args<'_>, out: Output) -> Result {
    if args.action == Action::Skill {
        let skill = manual(args.pos.first().copied())?;
        return out.show(&json!({"skill": skill, "version": VERSION}), || skill);
    }
    let dir = match args.value("dir") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(
            std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .ok_or_else(|| Error::usage("set HOME or pass --dir"))?,
        )
        .join(".agents/skills/ddg"),
    };
    let files = std::iter::once((String::from("SKILL.md"), HUB))
        .chain(
            REFERENCES
                .iter()
                .map(|&(topic, body)| (format!("references/{topic}.md"), body)),
        )
        .collect::<Vec<_>>();
    let manifest = Manifest {
        version: VERSION.into(),
        files: files
            .iter()
            .map(|(name, body)| (name.clone(), digest(body.as_bytes())))
            .collect(),
    };
    let status = inspect(&dir, &manifest)?;
    let path = dir.join("SKILL.md");
    let (state, label) = match (args.action, status) {
        (Action::SkillStatus, Status::Missing) => ("missing", "missing"),
        (Action::SkillStatus, Status::Current) => ("current", "current"),
        (Action::SkillStatus, Status::Outdated) => ("outdated", "outdated"),
        (_, Status::Modified(file)) => {
            let message = format!(
                "modified or unmanaged: {}; back up and move the modified file or install into an empty directory with --dir",
                file.display()
            );
            if args.action == Action::SkillStatus {
                return out.show(&json!({"path": path, "version": VERSION, "status": "modified", "message": message}), || format!("modified: {message}\n"));
            }
            return Err(Error::new("skill_modified", message));
        }
        (_, state) => {
            if !matches!(state, Status::Current) {
                fs::create_dir_all(dir.join("references"))?;
                for (name, body) in files {
                    publish(&dir.join(name), body.as_bytes())?;
                }
                publish(&dir.join(MANIFEST), &serde_json::to_vec_pretty(&manifest)?)?;
            }
            (
                "current",
                if args.action == Action::SkillInstall {
                    "installed"
                } else {
                    "updated"
                },
            )
        }
    };
    out.show(
        &json!({"path": path, "bytes": HUB.len(), "version": VERSION, "status": state}),
        || format!("{label} {}\n", path.display()),
    )
}
