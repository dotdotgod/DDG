use super::*;
use std::{cell::Cell, fs};

const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn upload(room_id: &str) -> RoomUpdateParams {
    RoomUpdateParams {
        room_id: room_id.into(),
        name: None,
        icon: Some(RoomIconPatch::Set {
            mime: "image/png".into(),
            data_b64: RED.into(),
        }),
    }
}

fn stage(host: &HostService, params: &RoomUpdateParams) -> Result<StagedRoomUpdate, RpcError> {
    host.stage_room_update(host.plan_room_update(&params.room_id)?, params)
}

fn install(host: &HostService, params: &RoomUpdateParams) -> RoomUpdateResult {
    host.finish_room_update(stage(host, params).unwrap(), || Ok(()))
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn replacement_at_quota_admits_one_transient_blob_but_not_a_65th_reference() {
    let mut catalog = Catalog::empty("test");
    for i in 0..=64 {
        let mut room = standard_room(format!("rm_{i:026x}"), None, None);
        room.tabs
            .push(running_tab(&format!("ses_{i:026x}"), i + 1, None));
        if i < 64 {
            room.icon = Some(RoomIconMeta {
                sha256: format!("{i:064x}"),
                mime: "image/png".into(),
                width: 1,
                height: 1,
                bytes: MAX_ROOM_ICON_BYTES as u32,
            });
        }
        catalog.rooms.push(room);
    }
    let f = Fixture::new(catalog).await;
    let dir = f.host.paths.state_dir.join("room-icons");
    fs::create_dir(&dir).unwrap();
    for i in 0..64 {
        File::create(dir.join(format!("{i:064x}.png")))
            .unwrap()
            .set_len(MAX_ROOM_ICON_BYTES as u64)
            .unwrap();
    }
    f.host.flush_catalog().unwrap();
    let new = upload(&format!("rm_{:026x}", 64));
    let old_catalog = fs::read(&f.host.paths.catalog_file).unwrap();
    let error = stage(&f.host, &new).err().unwrap();
    assert_eq!(error.data.code.as_deref(), Some("room_icon_quota_exceeded"));
    assert_eq!(fs::read(&f.host.paths.catalog_file).unwrap(), old_catalog);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 64);

    let replacement = upload(&format!("rm_{:026x}", 0));
    let leftover_tmp = dir.join(format!("{:064x}.tmp.1.{:032x}", 64, 0));
    fs::write(&leftover_tmp, b"unclean shutdown fixture").unwrap();
    let error = stage(&f.host, &replacement).err().unwrap();
    assert_eq!(error.data.code.as_deref(), Some("room_icon_quota_exceeded"));
    assert_eq!(fs::read(&f.host.paths.catalog_file).unwrap(), old_catalog);
    fs::remove_file(leftover_tmp).unwrap();

    let staged = stage(&f.host, &replacement).unwrap();
    let checks = Cell::new(0);
    let replaced = f
        .host
        .finish_room_update(staged, || {
            if checks.replace(checks.get() + 1) == 1 {
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 65);
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
    assert_eq!(replaced.catalog_seq, 1);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 64);
    assert!(!dir.join(format!("{:064x}.png", 0)).exists());
    assert_eq!(
        f.host
            .room_icon_read(replaced.room.icon.unwrap())
            .unwrap()
            .data_b64,
        RED
    );
}

#[tokio::test]
async fn denied_commit_and_stale_plan_cannot_publish() {
    let f = Fixture::new(fixture_catalog()).await;
    f.host.flush_catalog().unwrap();
    let original = fs::read(&f.host.paths.catalog_file).unwrap();
    let staged = stage(&f.host, &upload(VISIBLE)).unwrap();
    let checked = Cell::new(false);
    let result = f.host.finish_room_update(staged, || {
        if checked.replace(true) {
            Err(RpcError::permission_denied("fixture revoke"))
        } else {
            Ok(())
        }
    });
    assert_eq!(result.unwrap_err().data.kind, ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&f.host.paths.catalog_file).unwrap(), original);
    assert_eq!(
        fs::read_dir(f.host.paths.state_dir.join("room-icons"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(f.host.lock().seq, 0);
    assert_eq!(f.host.lock().catalog.rooms[0].icon, None);
    assert_eq!(
        stage(&f.host, &upload(BACKGROUND)).err().unwrap().data.kind,
        ErrorKind::InvalidParams
    );

    let staged = stage(&f.host, &upload(VISIBLE)).unwrap();
    f.host
        .room_rename(RoomRenameParams {
            room_id: VISIBLE.into(),
            name: Some("Newer alias".into()),
        })
        .unwrap();
    assert!(
        f.host
            .finish_room_update(staged, || Ok(()))
            .unwrap()
            .is_none()
    );
    let result = install(&f.host, &upload(VISIBLE));
    assert_eq!(result.room.name.as_deref(), Some("Newer alias"));
}

#[tokio::test]
async fn replacing_the_icon_directory_during_staging_cannot_publish_or_clean_the_new_target() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new(fixture_catalog()).await;
    f.host.flush_catalog().unwrap();
    let staged = stage(&f.host, &upload(VISIBLE)).unwrap();
    let dir = f.host.paths.state_dir.join("room-icons");
    let detached = dir.with_extension("detached");
    let outside = dir.with_extension("unrelated");
    fs::rename(&dir, &detached).unwrap();
    fs::create_dir(&outside).unwrap();
    // A managed-looking name in the unrelated target must never be swept.
    let marker = outside.join(format!("{:064x}.png", 11));
    fs::write(&marker, b"unrelated data").unwrap();
    symlink(&outside, &dir).unwrap();

    let error = f.host.finish_room_update(staged, || Ok(())).unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::Unavailable);
    f.host.flush_catalog().unwrap();
    assert_eq!(f.host.lock().catalog.rooms[0].icon, None);
    assert_eq!(fs::read_dir(&detached).unwrap().count(), 0);
    assert_eq!(fs::read(&marker).unwrap(), b"unrelated data");
}

#[tokio::test]
async fn save_pending_after_last_close_keeps_the_icon_only_room() {
    let mut catalog = fixture_catalog();
    let room = &mut catalog.rooms[0];
    room.layout = Some(RoomLayout::default_for_tabs(&room.tabs));
    let f = Fixture::new(catalog).await;
    let room = install(&f.host, &upload(VISIBLE)).room;
    let hash = room.icon.unwrap().sha256;
    let dir = f.host.paths.state_dir.join("room-icons");
    let blob = dir.join(format!("{hash}.png"));
    let file = &f.host.paths.catalog_file;
    let tab = room.tabs[0].clone();
    let term = f.host.term().unwrap();
    let status = PtyKillResult {
        exit_code: Some(0),
        signal: None,
    };
    f.host
        .finish_exit(&term, &tab, status.clone(), false)
        .await
        .unwrap();
    {
        let st = f.host.lock();
        let room = &st.catalog.rooms[0];
        assert_eq!(room.icon.as_ref().unwrap().sha256, hash);
        assert!(matches!(room.tabs[0].runtime, TabRuntimeState::Exited { .. }));
    }
    assert!(blob.is_file());

    let held = file.with_extension("held");
    fs::rename(file, &held).unwrap();
    fs::create_dir(file).unwrap();
    assert!(f.host.finish_exit(&term, &tab, status, true).await.is_err());
    {
        let st = f.host.lock();
        assert!(st.catalog_save_pending);
        let retained = &st.catalog.rooms[0];
        assert_eq!(retained.id, VISIBLE);
        assert_eq!(retained.name, None);
        assert!(retained.tabs.is_empty() && retained.layout.is_none());
        assert_eq!(retained.icon.as_ref().unwrap().sha256, hash);
        assert!(st.persisted_icon_refs.contains(&hash));
    }
    assert!(blob.is_file());
    fs::remove_dir(file).unwrap();
    fs::rename(&held, file).unwrap();
    let (saved, _) = load_catalog(file, "test").unwrap();
    assert_eq!(saved.rooms[0].icon.as_ref().unwrap().sha256, hash);
    assert_eq!(saved.rooms[0].tabs.len(), 1);

    f.host.flush_catalog().unwrap();
    let (saved, _) = load_catalog(file, "test").unwrap();
    let st = f.host.lock();
    assert!(!st.catalog_save_pending);
    assert!(st.persisted_icon_refs.contains(&hash));
    assert_eq!(saved.rooms[0], st.catalog.rooms[0]);
    assert!(blob.is_file());
}

#[tokio::test]
async fn shared_digest_is_kept_until_cleared_from_both_empty_rooms() {
    let mut catalog = fixture_catalog();
    let second = "rm_00000000000000000000000002";
    let mut room = standard_room(second.to_owned(), None, None);
    room.tabs
        .push(running_tab("ses_00000000000000000000000003", 12, None));
    catalog.rooms.push(room);
    let f = Fixture::new(catalog).await;
    let first = install(&f.host, &upload(VISIBLE)).room;
    let shared = install(&f.host, &upload(second)).room;
    assert_eq!(first.icon, shared.icon);
    let dir = f.host.paths.state_dir.join("room-icons");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    let term = f.host.term().unwrap();
    for room in [first, shared] {
        let result = f
            .host
            .finish_exit(
                &term,
                &room.tabs[0],
                PtyKillResult {
                    exit_code: Some(0),
                    signal: None,
                },
                true,
            )
            .await
            .unwrap();
        assert!(!result.removed_room);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }
    for (room_id, remaining) in [(VISIBLE, 1), (second, 0)] {
        let result = install(&f.host, &RoomUpdateParams {
            room_id: room_id.into(),
            name: None,
            icon: Some(RoomIconPatch::Clear),
        });
        assert_eq!(result.room.id, room_id);
        assert!(result.room.tabs.is_empty());
        assert_eq!(result.room.icon, None);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), remaining);
    }
}
