#![cfg(unix)]

mod common;

use common::{HostClient, HostSandbox, plain_rpc};
use ddg_agents_proto::frame::{CONTROL_CHANNEL, Frame};
use ddg_agents_proto::host::{
    Catalog, FEATURE_ROOM_ICONS_V1, RoomIconGetResult, RoomRecord, RoomUpdateResult,
};
use ddg_agents_proto::rpc::{ErrorKind, Notification, Request, Response};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

// Canonical one-pixel RGBA8 fixtures, independent of any source file.
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const BLUE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYPj/HwADAgH/5ncLrgAAAABJRU5ErkJggg==";

fn set(data: &str) -> Value {
    json!({"op":"set", "mime":"image/png", "data_b64":data})
}

fn update(client: &mut HostClient, room: &str, name: Value, icon: Value) -> RoomUpdateResult {
    client
        .call(
            "host.room_update",
            json!({"room_id": room, "name": name, "icon": icon}),
        )
        .unwrap()
}

fn lookup<'a>(catalog: &'a Catalog, room: &str) -> &'a RoomRecord {
    catalog.rooms.iter().find(|r| r.id == room).unwrap()
}

fn changed(client: &mut HostClient, channel: u32, seq: u64, room: &RoomRecord) {
    let frame = client.read_where(|f| {
        f.channel == channel
            && serde_json::from_slice::<Notification>(&f.payload).is_ok_and(|note| {
                note.method == "host.catalog_changed" && note.params["seq"] == seq
            })
    });
    let note: Notification = serde_json::from_slice(&frame.payload).unwrap();
    assert_eq!(note.method, "host.catalog_changed");
    assert_eq!(note.params["seq"], seq);
    assert!(
        !String::from_utf8(frame.payload)
            .unwrap()
            .contains("data_b64")
    );
    let catalog = serde_json::from_value(note.params["catalog"].clone()).unwrap();
    assert_eq!(lookup(&catalog, &room.id).icon, room.icon);
    assert_eq!(lookup(&catalog, &room.id).name, room.name);
}

fn assert_fetch(client: &mut HostClient, room: &RoomRecord, expected: &str) {
    let icon = room.icon.as_ref().unwrap();
    let found: RoomIconGetResult = client
        .call(
            "host.room_icon_get",
            json!({"room_id":room.id,"sha256":icon.sha256}),
        )
        .unwrap();
    assert_eq!(&found.icon, icon);
    assert_eq!(found.data_b64, expected);
}

#[test]
fn two_subscribers_cold_fetch_restart_and_independent_edits() {
    let mut sandbox = HostSandbox::new("ricon");
    sandbox.start_host();
    let mut a = sandbox.connect();
    let mut b = sandbox.connect();
    let room = a.visible().room;
    let other = a.visible().room;
    assert_eq!(room.auto_name, other.auto_name);
    assert!(
        a.hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!(FEATURE_ROOM_ICONS_V1))
    );
    let ca = a.catalog().channel.unwrap();
    let cb = b.catalog().channel.unwrap();

    let red = update(&mut a, &room.id, json!({"op":"keep"}), set(RED));
    assert_eq!(red.room.name, None);
    changed(&mut a, ca, red.catalog_seq, &red.room);
    changed(&mut b, cb, red.catalog_seq, &red.room);
    assert_fetch(&mut b, &red.room, RED);
    let mut cold = sandbox.connect();
    let snapshot = cold.catalog();
    assert_eq!(snapshot.seq, red.catalog_seq);
    assert_eq!(lookup(&snapshot.catalog, &room.id).icon, red.room.icon);
    assert_eq!(lookup(&snapshot.catalog, &other.id).icon, None);
    assert_fetch(&mut cold, &red.room, RED);

    let name = a
        .call::<Value>(
            "host.room_rename",
            json!({"room_id": room.id, "name":"Legacy alias"}),
        )
        .unwrap();
    assert_eq!(name["room"]["icon"], json!(red.room.icon));
    let clear_name = a
        .call::<Value>("host.room_rename", json!({"room_id": room.id}))
        .unwrap();
    assert_eq!(clear_name["room"]["icon"], json!(red.room.icon));
    assert!(clear_name["room"]["name"].is_null());

    // These requests overlap; either commit order must preserve both patches.
    let rename = json!({"room_id": room.id,"name":{"op":"set", "name":"Overlapping alias"}});
    let replace = json!({"room_id": room.id,"icon":set(BLUE)});
    std::thread::scope(|scope| {
        let c = scope.spawn(|| {
            sandbox
                .connect()
                .call::<RoomUpdateResult>("host.room_update", rename)
                .unwrap()
        });
        let d = scope.spawn(|| {
            sandbox
                .connect()
                .call::<RoomUpdateResult>("host.room_update", replace)
                .unwrap()
        });
        assert_ne!(c.join().unwrap().catalog_seq, d.join().unwrap().catalog_seq);
    });
    let final_catalog = cold.catalog();
    let blue = lookup(&final_catalog.catalog, &room.id);
    assert_eq!(blue.name.as_deref(), Some("Overlapping alias"));
    changed(&mut a, ca, final_catalog.seq, blue);
    changed(&mut b, cb, final_catalog.seq, blue);
    assert_fetch(&mut b, blue, BLUE);
    assert_fetch(&mut cold, blue, BLUE);
    let old = cold
        .call::<Value>(
            "host.room_icon_get",
            json!({"room_id":room.id, "sha256":red.room.icon.unwrap().sha256}),
        )
        .unwrap_err();
    assert_eq!(old.data.kind, ErrorKind::NotFound);
    assert_eq!(
        fs::read_dir(sandbox.state.join("room-icons"))
            .unwrap()
            .count(),
        1
    );

    drop((a, b, cold));
    sandbox.stop_host_and_terminal();
    let dir = sandbox.state.join("room-icons");
    let dead = "0".repeat(64);
    let orphan = dir.join(format!("{dead}.png"));
    let temp = dir.join(format!("{dead}.tmp.123.{:032x}", 1));
    let unknown = dir.join("keep-me");
    let link = dir.join(format!("{:064x}.png", 1));
    for path in [&orphan, &temp, &unknown] {
        fs::write(path, b"fixture data").unwrap();
    }
    symlink(&unknown, &link).unwrap();
    sandbox.start_host();
    assert!(!orphan.exists());
    assert!(!temp.exists());
    assert!(link.symlink_metadata().unwrap().is_symlink());
    assert_eq!(fs::read(&unknown).unwrap(), b"fixture data");
    let mut a = sandbox.connect();
    let mut b = sandbox.connect();
    assert!(
        a.hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!(FEATURE_ROOM_ICONS_V1))
    );
    let reloaded = a.catalog();
    assert_eq!(lookup(&reloaded.catalog, &room.id).icon, blue.icon);
    assert_fetch(&mut b, blue, BLUE);
    let cb = b.catalog().channel.unwrap();
    let cleared = update(
        &mut a,
        &room.id,
        json!({"op":"keep"}),
        json!({"op":"clear"}),
    );
    assert_eq!(cleared.room.name, blue.name);
    assert_eq!(cleared.room.icon, None);
    changed(&mut b, cb, cleared.catalog_seq, &cleared.room);
    assert_eq!(
        lookup(&sandbox.connect().catalog().catalog, &room.id).icon,
        None
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    assert!(unknown.is_file());
    assert!(link.symlink_metadata().unwrap().is_symlink());
}

#[test]
fn invalid_requests_and_disk_failures_leave_the_old_catalog_and_blob() {
    let mut sandbox = HostSandbox::new("ridisk");
    sandbox.start_host();
    let mut client = sandbox.connect();
    let room = client.visible().room;
    let set_red = json!({"room_id": room.id,"icon":set(RED)});
    for method in ["host.room_update", "host.room_icon_get"] {
        let response = plain_rpc(&sandbox.run.join("host.sock"), method, set_red.clone());
        assert_eq!(response.error.unwrap().data.kind, ErrorKind::InvalidParams);
    }
    let mut token_client = sandbox.connect();
    for method in ["host.room_update", "host.room_icon_get"] {
        let error = token_client
            .call::<Value>(method, json!({"room_id":room.id,"session_token":"fixture"}))
            .unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::PermissionDenied);
        let error = token_client
            .call::<Value>(method, set_red.clone())
            .unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::PermissionDenied);
    }
    let mut relay_client = sandbox.connect();
    relay_client
        .call::<Value>("host.relay_attach", json!({}))
        .unwrap();
    for method in ["host.room_update", "host.room_icon_get"] {
        let error = relay_client
            .call::<Value>(method, set_red.clone())
            .unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::PermissionDenied);
    }

    let red = update(
        &mut client,
        &room.id,
        json!({"op":"set", "name":"Original"}),
        set(RED),
    );
    let dir = sandbox.state.join("room-icons");
    let hash = &red.room.icon.as_ref().unwrap().sha256;
    let blob = dir.join(format!("{hash}.png"));
    assert_eq!(blob.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    let original = fs::read(&blob).unwrap();
    let alias = json!({"op":"set", "name":"Must not apply"});
    let invalid = "not valid PNG or base64 /do/not/echo";
    let error = client
        .call::<Value>(
            "host.room_update",
            json!({"room_id":room.id,"name":alias,"icon":set(invalid)}),
        )
        .unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::InvalidParams);
    assert!(!error.message.contains(invalid));
    assert_eq!(
        lookup(&client.catalog().catalog, &room.id).name,
        red.room.name
    );

    let catalog_file = sandbox.state.join("catalog.json");
    let old_catalog = sandbox.state.join("catalog.held");
    fs::rename(&catalog_file, &old_catalog).unwrap();
    fs::create_dir(&catalog_file).unwrap();
    let failed = client
        .call::<Value>(
            "host.room_update",
            json!({"room_id":room.id,"name":alias,"icon":set(BLUE)}),
        )
        .unwrap_err();
    assert_eq!(failed.data.kind, ErrorKind::Unavailable);
    assert!(!failed.message.contains(sandbox.state.to_str().unwrap()));
    fs::remove_dir(&catalog_file).unwrap();
    fs::rename(&old_catalog, &catalog_file).unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    assert_eq!(fs::read(&blob).unwrap(), original);
    assert_eq!(
        lookup(&client.catalog().catalog, &room.id).name,
        red.room.name
    );

    let kept = sandbox.state.join("kept");
    fs::rename(&dir, &kept).unwrap();
    symlink(&kept, &dir).unwrap();
    let denied = client
        .call::<Value>("host.room_update", set_red.clone())
        .unwrap_err();
    assert_eq!(denied.data.kind, ErrorKind::Unavailable);
    let miss = client
        .call::<Value>(
            "host.room_icon_get",
            json!({"room_id":room.id,"sha256":hash}),
        )
        .unwrap_err();
    assert_eq!(miss.data.kind, ErrorKind::NotFound);
    fs::remove_file(&dir).unwrap();
    fs::rename(&kept, &dir).unwrap();

    let outside = sandbox.space.join("unrelated.png");
    fs::write(&outside, &original).unwrap();
    fs::remove_file(&blob).unwrap();
    symlink(&outside, &blob).unwrap();
    assert!(
        client
            .call::<Value>("host.room_update", set_red.clone())
            .is_err()
    );
    assert!(
        client
            .call::<Value>(
                "host.room_icon_get",
                json!({"room_id":room.id,"sha256":hash})
            )
            .is_err()
    );
    assert_eq!(fs::read(&outside).unwrap(), original);
    assert!(blob.symlink_metadata().unwrap().is_symlink());
    fs::remove_file(&blob).unwrap();
    assert_fetch(&mut client, &client_update(&sandbox, set_red.clone()), RED);
    fs::write(&blob, b"broken on disk").unwrap();
    let miss = client
        .call::<Value>(
            "host.room_icon_get",
            json!({"room_id":room.id,"sha256":hash}),
        )
        .unwrap_err();
    assert_eq!(miss.data.kind, ErrorKind::NotFound);
    let repaired = client_update(&sandbox, set_red);
    assert_fetch(&mut client, &repaired, RED);
}

fn client_update(sandbox: &HostSandbox, params: Value) -> RoomRecord {
    sandbox
        .connect()
        .call::<RoomUpdateResult>("host.room_update", params)
        .unwrap()
        .room
}

#[test]
fn operator_status_is_rechecked_before_framed_work() {
    let mut sandbox = HostSandbox::new("rirevoke");
    sandbox.start_host();
    let mut client = sandbox.connect();
    let room = client.visible().room;
    let params = json!({"room_id":room.id,"icon":set(RED)});
    let update = Frame::data(
        CONTROL_CHANNEL,
        serde_json::to_vec(&Request::new(44, "host.room_update", params)).unwrap(),
    );
    let identify = Frame::data(
        CONTROL_CHANNEL,
        serde_json::to_vec(&Request::new(
            45,
            "ping",
            json!({"session_token":"fixture"}),
        ))
        .unwrap(),
    );
    // Record the ordinary token-bearing RPC before the update on this connection.
    client.send(identify);
    client.send(update);
    let response = client.read_where(|f| common::control_note(f).is_some_and(|v| v["id"] == 44));
    let response: Response = serde_json::from_slice(&response.payload).unwrap();
    assert_eq!(
        response.error.unwrap().data.kind,
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        lookup(&sandbox.connect().catalog().catalog, &room.id).icon,
        None
    );
}
