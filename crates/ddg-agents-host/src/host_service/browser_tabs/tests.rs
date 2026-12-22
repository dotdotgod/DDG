use super::*;
use crate::host_service::tests::{BACKGROUND, Fixture, VISIBLE, fixture_catalog};
use std::os::unix::fs::PermissionsExt;

fn tab(id: &str, location: BrowserTabLocation) -> BrowserTab {
    BrowserTab {
        id: id.into(),
        location,
        profile: "default".into(),
        history: vec![
            "https://example.org/".into(),
            "http://[::1]:8080/next".into(),
        ],
        index: 1,
    }
}

fn params(revision: u64, tabs: Vec<BrowserTab>) -> BrowserTabsSaveParams {
    BrowserTabsSaveParams {
        room_id: VISIBLE.to_owned(),
        revision,
        tabs,
    }
}

#[test]
fn browser_tabs_round_trip_reopen_and_stale() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("browser-tabs").join("visible.json");
    assert_eq!(read(&path).unwrap(), BrowserTabsState::default());
    let saved = save(
        &path,
        params(
            0,
            vec![
                tab("two", BrowserTabLocation::Host),
                tab("one", BrowserTabLocation::ThisDevice),
            ],
        ),
        || Ok(()),
    )
    .unwrap();
    assert_eq!(saved.revision, 1);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Every read reopens the file; there is no in-memory state to survive restart.
    assert_eq!(read(&path).unwrap(), saved);
    let err = save(&path, params(0, vec![]), || Ok(())).unwrap_err();
    assert_eq!(err.data.kind, ErrorKind::Conflict);
    assert_eq!(read(&path).unwrap(), saved);
    let closed = save(&path, params(1, vec![]), || Ok(())).unwrap();
    assert_eq!(
        closed,
        BrowserTabsState {
            revision: 2,
            tabs: vec![]
        }
    );
    assert_eq!(read(&path).unwrap(), closed);
}

#[test]
fn browser_tabs_rejects_non_private_state_and_special_files() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("browser-tabs");
    let path = dir.join("visible.json");
    symlink(root.path(), &dir).unwrap();
    assert!(read(&path).is_err());
    fs::remove_file(&dir).unwrap();
    ddg_agents_os::fs::ensure_private_dir(&dir).unwrap();
    let target = root.path().join("private.json");
    paths::write_atomic(&target, br#"{"revision":1,"tabs":[]}"#).unwrap();
    symlink(&target, &path).unwrap();
    assert!(read(&path).is_err());
    fs::remove_file(&path).unwrap();
    let fifo = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(read(&path).is_err());
    fs::remove_file(&path).unwrap();
    fs::rename(target, &path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read(&path).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(read(&path).is_err());
}

#[tokio::test]
async fn browser_tabs_room_delete_removes_saved_metadata() {
    use ddg_agents_proto::host::RoomDeleteParams;
    let mut catalog = fixture_catalog();
    catalog.rooms[0].tabs.clear();
    let fixture = Fixture::new(catalog).await;
    let host = &fixture.host;
    host.browser_tabs_save(
        params(0, vec![tab("one", BrowserTabLocation::Host)]),
        || Ok(()),
    )
    .unwrap();
    let path = host.browser_tabs_path(VISIBLE);
    assert!(path.exists());
    let result = host
        .room_delete(RoomDeleteParams {
            host_id: host.host_id.clone(),
            room_id: VISIBLE.into(),
            expected_tab_ids: vec![],
            request_id: "browser-tabs-delete".into(),
        })
        .await
        .unwrap();
    assert!(result.deleted);
    assert!(!path.exists());
}

#[tokio::test]
async fn browser_tabs_validate_room_and_input_before_write() {
    let fixture = Fixture::new(fixture_catalog()).await;
    let host = &fixture.host;
    let valid = tab("first", BrowserTabLocation::ThisDevice);
    for room_id in ["../catalog", BACKGROUND, "rm_00000000000000000000000009"] {
        let mut p = params(0, vec![valid.clone()]);
        p.room_id = room_id.into();
        assert!(host.browser_tabs_save(p, || Ok(())).is_err());
    }
    for url in [
        "file:///secret",
        "https://user:pass@example.org/",
        "https://@example.org/",
        "http:///path",
        "https://a\\@b/",
        "https://[bad]",
        "http://example.org:65536",
        "https://example.org/a\n",
    ] {
        let mut bad = valid.clone();
        bad.history = vec![url.into()];
        bad.index = 0;
        assert_eq!(
            host.browser_tabs_save(params(0, vec![bad]), || Ok(()))
                .unwrap_err()
                .data
                .kind,
            ErrorKind::InvalidParams,
            "{url:?}"
        );
    }
    let mut too_many_urls = valid.clone();
    too_many_urls.history = vec!["https://example.org/".into(); MAX_BROWSER_HISTORY + 1];
    let mut huge_snapshot = valid.clone();
    huge_snapshot.history =
        vec![format!("https://example.org/{}", "a".repeat(4000)); MAX_BROWSER_HISTORY];
    let mut second = huge_snapshot.clone();
    second.id = "other".into();
    for invalid in [
        vec![valid.clone(); MAX_BROWSER_TABS + 1],
        vec![valid.clone(), valid.clone()],
        vec![BrowserTab {
            index: 2,
            ..valid.clone()
        }],
        vec![BrowserTab {
            history: vec![],
            ..valid.clone()
        }],
        vec![BrowserTab {
            profile: "".into(),
            ..valid.clone()
        }],
        vec![BrowserTab {
            history: vec![format!(
                "https://example.org/{}",
                "a".repeat(MAX_BROWSER_URL_BYTES)
            )],
            index: 0,
            ..valid.clone()
        }],
        vec![too_many_urls],
        vec![huge_snapshot, second],
    ] {
        assert_eq!(
            host.browser_tabs_save(params(0, invalid), || Ok(()))
                .unwrap_err()
                .data
                .kind,
            ErrorKind::InvalidParams
        );
    }
    assert!(!host.browser_tabs_path(VISIBLE).exists());
    for profile in ["../private", "C:\\private", ".", "custom/other"] {
        let bad = BrowserTab {
            profile: profile.into(),
            ..valid.clone()
        };
        assert_eq!(
            host.browser_tabs_save(params(0, vec![bad]), || Ok(()))
                .unwrap_err()
                .data
                .kind,
            ErrorKind::InvalidParams
        );
    }
    let blank = BrowserTab {
        history: vec![],
        index: 0,
        ..valid
    };
    let result = host
        .browser_tabs_save(params(0, vec![blank]), || Ok(()))
        .unwrap();
    assert_eq!(
        host.browser_tabs_list(
            BrowserTabsListParams {
                room_id: VISIBLE.into()
            },
            || Ok(())
        )
        .unwrap(),
        result
    );
}
