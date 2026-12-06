//! Atomic catalog commits and preservation of incompatible catalogs.

use crate::paths::{self, write_atomic};
use ddg_agents_proto::host::{
    Catalog, ExecutorSpec, MAX_CATALOG_BYTES, ResetNotice, RoomKind, TabRuntimeState,
};
use ddg_agents_proto::id::sanitize_display_text;
use ddg_agents_proto::terminal::PtyInfo;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};

use std::path::{Path, PathBuf};

#[derive(Serialize)]
struct StoredCatalog<'a> {
    #[serde(flatten)]
    catalog: &'a Catalog,
    #[serde(skip_serializing_if = "Option::is_none")]
    v1_backup_file: Option<&'a str>,
}

pub fn save_catalog(
    path: &Path,
    catalog: &Catalog,
    notice: Option<&ResetNotice>,
) -> io::Result<()> {
    write_atomic(path, &catalog_bytes(catalog, notice)?)
}

pub(crate) fn catalog_bytes(catalog: &Catalog, notice: Option<&ResetNotice>) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec_pretty(&StoredCatalog {
        catalog,
        v1_backup_file: notice
            .filter(|_| !has_visible_room(catalog))
            .map(|notice| notice.backup_file.as_str()),
    })?;
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(io::Error::other("catalog exceeds storage limit"));
    }
    Ok(bytes)
}

fn preserve(path: &Path, bytes: &[u8], kind: &str) -> io::Result<PathBuf> {
    let base = format!("json.{kind}.{}", paths::unix_secs());
    for n in 0.. {
        let backup = path.with_extension(if n == 0 {
            base.clone()
        } else {
            format!("{base}.{n}")
        });
        let mut file = match ddg_agents_os::fs::create_private_file(&backup) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            paths::remove_if_exists(&backup);
            return Err(e);
        }
        return Ok(backup);
    }
    unreachable!()
}

fn is_v1(value: &Value) -> bool {
    value["schema_version"].as_u64() == Some(1)
        || value["rooms"].as_array().into_iter().flatten().any(|room| {
            room["id"].as_i64().is_some()
                || room["id"].as_u64().is_some()
                || room["tabs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|tab| tab["id"].as_i64().is_some() || tab["id"].as_u64().is_some())
        })
}

#[derive(Debug)]
pub(crate) struct LegacyCatalog(PathBuf);

impl std::fmt::Display for LegacyCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "legacy_migration_required: catalog v1 is no longer reset automatically. \
             The catalog at {} and its existing backups and running PTYs were left unchanged. \
             Finish your sessions, manually back up and move catalog.json aside, then start the current ddg-host.",
            self.0.display()
        )
    }
}

impl std::error::Error for LegacyCatalog {}

#[derive(Debug)]
pub(crate) struct CatalogSnapshot {
    bytes: Vec<u8>,
    raw: Option<Value>,
}

pub(crate) fn classify_for_startup(path: &Path) -> io::Result<Option<CatalogSnapshot>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let raw = serde_json::from_slice::<Value>(&bytes).ok();
    if raw.as_ref().is_some_and(is_v1) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            LegacyCatalog(path.into()),
        ));
    }
    Ok(Some(CatalogSnapshot { bytes, raw }))
}

pub(crate) fn load_snapshot(
    path: &Path,
    host_id: &str,
    snapshot: Option<CatalogSnapshot>,
) -> io::Result<(Catalog, Option<ResetNotice>)> {
    let Some(CatalogSnapshot { bytes, mut raw }) = snapshot else {
        return Ok((Catalog::empty(host_id), None));
    };
    // Ignore the entire untrusted projection, even if it has the wrong wire shape.
    let catalog = raw.as_mut().filter(|_| bytes.len() <= MAX_CATALOG_BYTES).and_then(|value| {
        if let Some(rooms) = value.get_mut("rooms").and_then(Value::as_array_mut) {
            for room in rooms {
                if let Some(tabs) = room.get_mut("tabs").and_then(Value::as_array_mut) {
                    for tab in tabs.iter_mut().filter_map(Value::as_object_mut) {
                        tab.remove("resume");
                    }
                }
            }
        }
        let catalog: Catalog = serde_json::from_value(value.clone()).ok()?;
        catalog.validate().ok()?;
        Some(catalog)
    });
    match catalog {
        Some(mut catalog) => {
            catalog.host_id = host_id.to_owned();
            for room in &mut catalog.rooms {
                room.name = display_name(room.name.take());
                room.auto_name = sanitize_display_text(&room.auto_name, 80);
                for tab in &mut room.tabs {
                    tab.name = display_name(tab.name.take());
                    tab.title = sanitize_display_text(&tab.title, 160);
                    strip_session_env(&mut tab.executor);
                }
            }
            let notice = raw
                .as_ref()
                .filter(|_| !has_visible_room(&catalog))
                .and_then(|value| value["v1_backup_file"].as_str())
                .and_then(reset_notice);
            Ok((catalog, notice))
        }
        None => {
            preserve(path, &bytes, "corrupt")?;
            fs::remove_file(path)?;
            eprintln!("ddg-host: preserved corrupt catalog");
            Ok((Catalog::empty(host_id), None))
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) fn load_catalog(path: &Path, host_id: &str) -> io::Result<(Catalog, Option<ResetNotice>)> {
    load_snapshot(path, host_id, classify_for_startup(path)?)
}

fn reset_notice(basename: &str) -> Option<ResetNotice> {
    let stamp = basename.strip_prefix("catalog.json.v1.bak.")?;
    (!stamp.is_empty()
        && stamp
            .split('.')
            .all(|part| part.parse::<u64>().is_ok() && part.bytes().all(|b| b.is_ascii_digit())))
    .then(|| ResetNotice {
        notice_id: basename.into(),
        backup_file: basename.into(),
    })
}

pub fn has_visible_room(catalog: &Catalog) -> bool {
    catalog
        .rooms
        .iter()
        .any(|room| room.kind == RoomKind::Standard)
}

pub const SESSION_ENV_KEYS: [&str; 6] = [
    "DDG_SESSION_ID",
    "DDG_ROOM_ID",
    "DDG_HOST_ID",
    "DDG_HOST_SOCK",
    "DDG_TERMINAL_SOCK",
    "DDG_SESSION_TOKEN",
];

pub fn is_reserved_env(key: &str) -> bool {
    key.as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"DDG_"))
}

pub fn strip_session_env(executor: &mut ExecutorSpec) {
    if let ExecutorSpec::Command { env, .. } = executor {
        env.retain(|key, _| !is_reserved_env(key));
    }
}

pub fn reconcile_with_live_ptys(catalog: &mut Catalog, live_ptys: &[PtyInfo]) {
    let live: HashMap<_, _> = live_ptys
        .iter()
        .map(|p| ((p.session_id.as_str(), p.run_generation), p))
        .collect();
    for room in &mut catalog.rooms {
        room.tabs.retain_mut(|tab| {
            if let Some(info) = live.get(&(tab.id.as_str(), tab.run_generation)) {
                tab.pty_id = Some(info.pty_id);
                tab.runtime = TabRuntimeState::Running {
                    pty_id: info.pty_id,
                    pid: info.pid,
                };
                if info.cwd.is_some() {
                    tab.last_cwd.clone_from(&info.cwd);
                }
                if !info.title.is_empty() {
                    tab.title = sanitize_display_text(&info.title, 160);
                }
                return true;
            }
            tab.pty_id = None;
            if !matches!(tab.runtime, TabRuntimeState::Exited { .. }) {
                tab.runtime = TabRuntimeState::StoppedAfterReboot;
            }
            room.kind != RoomKind::Background
        });
    }
}

pub fn display_name(name: Option<String>) -> Option<String> {
    name.map(|name| sanitize_display_text(&name, 80).trim().to_owned())
        .filter(|name| !name.is_empty())
}

pub fn folder_basename(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let name = Path::new(&path).file_name()?.to_str()?;
    if name.len() == 2 && name.as_bytes()[0].is_ascii_alphabetic() && name.ends_with(':') {
        return None;
    }
    display_name(Some(name.to_owned()))
}

#[cfg(test)]
#[test]
fn folder_basename_accepts_both_separators() {
    assert_eq!(folder_basename(r"C:\work/project\"), Some("project".into()));
    assert_eq!(folder_basename("/work/project/"), Some("project".into()));
    assert_eq!(folder_basename(r"C:\"), None);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ddg_agents_proto::host::{ExecutorSpec, RoomRecord, TabRecord};

    #[test]
    fn rejects_v1_version_and_signed_or_unsigned_integer_ids() {
        let dir = std::env::temp_dir().join(format!("ddg-cat-v1-{}", paths::random_hex()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("catalog.json");
        for bytes in [
            br#"{"schema_version":1}"#.as_slice(),
            br#"{"rooms":[{"id":-1}]} "#,
            br#"{"schema_version":2,"rooms":[{"id":"room","tabs":[{"id":18446744073709551615}]}]}"#,
        ] {
            fs::write(&path, bytes).unwrap();
            let err = load_catalog(&path, "host-a").unwrap_err();
            assert!(err.get_ref().unwrap().is::<LegacyCatalog>());
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loads_classified_v2_snapshot_without_rereading_catalog() {
        let dir = std::env::temp_dir().join(format!("ddg-cat-snapshot-{}", paths::random_hex()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("catalog.json");
        let backup = "catalog.json.v1.bak.42";
        let catalog = Catalog::empty("host-a");
        let notice = reset_notice(backup).unwrap();
        save_catalog(&path, &catalog, Some(&notice)).unwrap();
        let snapshot = classify_for_startup(&path).unwrap();
        let replacement = br#"{"schema_version":1}"#;
        fs::write(&path, replacement).unwrap();
        assert_eq!(
            load_snapshot(&path, "host-a", snapshot).unwrap(),
            (catalog, Some(notice))
        );
        assert_eq!(fs::read(&path).unwrap(), replacement);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_catalog_is_preserved_and_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("ddg-cat-corrupt-{}", paths::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.json");
        std::fs::write(&path, b"{ broken json").unwrap();

        let (cat, notice) = load_catalog(&path, "host-a").unwrap();
        assert!(notice.is_none());
        assert!(cat.rooms.is_empty());
        assert!(!path.exists());
        let backups: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt."))
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), b"{ broken json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_marks_missing_ptys_stopped_after_reboot() {
        let mut cat = Catalog::empty("host-a");
        cat.rooms.push(RoomRecord {
            repo: None,
            id: ddg_agents_proto::id::generate_room_id().unwrap(),
            kind: RoomKind::Standard,
            visibility: ddg_agents_proto::host::RoomVisibility::Visible,
            name: None,
            auto_name: "룸 1".into(),
            layout: None,
            icon: None,
            tabs: vec![
                TabRecord {
                    resume: None,
                    worktree_scope: None,
                    id: ddg_agents_proto::id::generate_session_id().unwrap(),
                    run_generation: 1,
                    parent_session_id: None,
                    space_cwd: None,
                    last_cwd: None,
                    name: None,
                    title: String::new(),
                    executor: ExecutorSpec::DefaultShell,
                    pty_id: Some(10),
                    runtime: TabRuntimeState::Running {
                        pty_id: 10,
                        pid: 100,
                    },
                    agent_profile: None,
                    parent_host_id: None,
                    plugin_origin: None,
                },
                TabRecord {
                    resume: None,
                    worktree_scope: None,
                    agent_profile: None,
                    parent_host_id: None,
                    plugin_origin: None,
                    id: ddg_agents_proto::id::generate_session_id().unwrap(),
                    run_generation: 1,
                    parent_session_id: None,
                    space_cwd: None,
                    last_cwd: None,
                    name: None,
                    title: String::new(),
                    executor: ExecutorSpec::DefaultShell,
                    pty_id: Some(11),
                    runtime: TabRuntimeState::Running {
                        pty_id: 11,
                        pid: 101,
                    },
                },
            ],
        });
        let mut background = cat.rooms[0].clone();
        background.kind = RoomKind::Background;
        background.visibility = ddg_agents_proto::host::RoomVisibility::Hidden;
        background.id = "rm_bg_hosta".into();
        background.tabs.remove(0);
        background.tabs[0].id = ddg_agents_proto::id::generate_session_id().unwrap();
        cat.rooms.push(background);
        let live = vec![PtyInfo {
            awaiting_initial_fit: false,
            session_id: cat.rooms[0].tabs[0].id.clone(),
            run_generation: 1,
            pty_id: 10,
            pid: 100,
            cols: 80,
            rows: 24,
            cwd: Some("/tmp/proj".into()),
            title: "zsh".into(),
            controller: None,
            agent_status: None,
            foreground: None,
        }];
        reconcile_with_live_ptys(&mut cat, &live);
        assert_eq!(
            cat.rooms[0].tabs[0].runtime,
            TabRuntimeState::Running {
                pty_id: 10,
                pid: 100
            }
        );
        assert_eq!(cat.rooms[0].tabs[0].last_cwd.as_deref(), Some("/tmp/proj"));
        assert_eq!(cat.rooms[0].tabs[1].pty_id, None);
        assert!(cat.rooms[1].tabs.is_empty());
        assert_eq!(
            cat.rooms[0].tabs[1].runtime,
            TabRuntimeState::StoppedAfterReboot
        );
    }
}
