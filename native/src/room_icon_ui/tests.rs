use super::{CACHE_BYTES, CACHE_ENTRIES, RoomEdit, RoomIconDraft, RoomIcons, room_icon};
use crate::{
    ActiveOverlay, AppAssets, Catalog, ConnectionState, ControlMode, Desktop,
    DesktopWindow, HostBridge, HostProfile, HostsConfig, MachineView, RoomRecord, RoomView, TabView,
    UiPrefs, Vt,
    host_bridge::{BridgeMessage, RoomRpcReply, TestRoomIcons},
    tests::{room_rec, tab_rec},
};
use ddg_agents_proto::host::{RoomIconMeta, RoomIconPatch, RoomNamePatch, RoomRepoRecord};
use gpui::{
    AppContext, Entity, EntityInputHandler, KeyDownEvent, Keystroke, Modifiers, RenderImage,
    TestAppContext, VisualTestContext, px, size,
};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Weak},
};

thread_local! {
    static RELEASED_TEXTURES: RefCell<Option<Vec<Weak<RenderImage>>>> = const { RefCell::new(None) };
}

pub(super) fn record_texture_release(image: &Arc<RenderImage>) {
    RELEASED_TEXTURES.with_borrow_mut(|released| {
        if let Some(released) = released {
            released.push(Arc::downgrade(image));
        }
    });
}

type Packets = Rc<RefCell<Vec<Vec<u8>>>>;
const SVG: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/room-icons/gradient.svg"
);

fn records() -> [RoomRecord; 2] {
    let mut a = room_rec(1, vec![tab_rec(1, true)]);
    a.auto_name = "hello".into();
    let mut b = room_rec(2, vec![tab_rec(2, true)]);
    b.auto_name = "닷프로젝트".into();
    [a, b]
}

fn install(d: &mut Desktop, profile: &str, host: &str, records: &[RoomRecord], supported: bool) {
    let mut p = HostProfile::local_default();
    p.id = profile.into();
    let mut machine = MachineView::new(p);
    machine.conn_state = ConnectionState::Connected {
        host_id: host.into(),
        conn_id: 1,
        features: vec![],
    };
    machine.catalog_seq = Some(1);
    machine.connected_host_id = Some(host.into());
    machine.rooms = records
        .iter()
        .map(|record| {
            let mut tabs: Vec<_> = record
                .tabs
                .iter()
                .map(|t| TabView::from_record(t, (80, 24)))
                .collect();
            for tab in &mut tabs {
                tab.channel = Some(10);
                tab.mode = ControlMode::Control;
                tab.vt = Some(Vt::new(80, 24).unwrap());
            }
            RoomView::from_record(record, tabs)
        })
        .collect();
    if let Some(current) = d.machine_mut(profile) {
        *current = machine;
    } else {
        d.machines.push(machine);
    }
    d.bridge
        .test_room_icons
        .as_mut()
        .unwrap()
        .connections
        .insert(
            profile.into(),
            TestRoomIcons::connection(host, 1, supported),
        );
}

fn fixture(
    cx: &mut TestAppContext,
    supported: bool,
) -> (Entity<Desktop>, &mut VisualTestContext, Packets) {
    let packets = Packets::default();
    let captured = packets.clone();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let desktop = cx.new(|cx| {
            let mut d = Desktop::from_state(
                HostsConfig::default(),
                AppAssets::default(),
                (None, UiPrefs::default()),
                (Default::default(), None),
                HostBridge::new(&[]),
                window,
                cx,
            );
            let records = records();
            d.bridge.test_room_icons = Some(TestRoomIcons::default());
            install(&mut d, "local", "daemon-a", &records, supported);
            d.active_room_id = Some(records[0].id.clone());
            d.focus_ctl.window_active = true;
            d.test_input_sink = Some(Box::new(move |_, _, packet| {
                captured.borrow_mut().push(packet.to_vec())
            }));
            d.sync_terminal_interaction(Some(window), cx);
            d
        });
        DesktopWindow::new(desktop, cx)
    });
    let view = cx.update(|_, cx| root.read(cx).desktop.clone());
    cx.run_until_parked();
    (view, cx, packets)
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let center = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"))
        .center();
    cx.simulate_click(center, Modifiers::none());
    cx.run_until_parked();
}

fn key(cx: &mut VisualTestContext, key: &str) {
    cx.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse(key).unwrap(),
        is_held: false,
    });
    cx.run_until_parked();
}

fn open_inactive(cx: &mut VisualTestContext) {
    let badge = cx
        .debug_bounds("room-icon:local:rm_00000000000000000000000002")
        .unwrap();
    cx.simulate_mouse_move(badge.center(), None, Modifiers::none());
    cx.run_until_parked();
    click(cx, "room-edit:local:rm_00000000000000000000000002");
}

fn enable_room_delete(d: &mut Desktop) {
    d.bridge.test_room_icons.as_mut().unwrap().connections.get_mut("local").unwrap().delete_supported = true;
}

fn delete_reply(
    d: &mut Desktop,
    cx: &mut gpui::Context<Desktop>,
    index: usize,
    result: Result<ddg_agents_proto::host::RoomDeleteResult, ddg_agents_proto::rpc::RpcError>,
) {
    let (target, instance_id, req_id, params) = d.bridge.test_room_icons.as_ref().unwrap().deletes.borrow()[index].clone();
    d.apply_room_rpc(target, RoomRpcReply::Delete { room_id: params.room_id, instance_id, req_id, result }, cx);
}

#[test]
fn room_delete_confirmation_copy() {
    use super::room_delete_prompt;
    assert_eq!(room_delete_prompt("Exact label", 0), "Delete room \"Exact label\"? The room’s repository link will be removed; files on disk are not deleted.");
    assert_eq!(room_delete_prompt("Exact label", 1), "Delete room \"Exact label\" and close 1 session? Running processes and background children will end. Files on disk are not deleted.");
    assert_eq!(room_delete_prompt("Exact label", 2), "Delete room \"Exact label\" and close 2 sessions? Running processes and background children will end. Files on disk are not deleted.");
}

#[gpui::test]
fn room_delete_inactive_scoped_confirmation_and_catalog_before_reply(cx: &mut TestAppContext) {
    use ddg_agents_proto::host::{CascadeCloseOutcome, CascadeSkipReason, ChildCloseStatus, RoomDeleteResult, WorktreeScope};
    let (view, cx, packets) = fixture(cx, true);
    let [a, mut b] = records();
    let mut scoped = tab_rec(3, true);
    scoped.worktree_scope = Some(WorktreeScope { repo_id: "repo_0000000000000001".into(), worktree_path: "/isolated/tree".into() });
    b.tabs.insert(0, scoped);
    cx.update(|_, app| view.update(app, |d, cx| {
        enable_room_delete(d);
        d.apply_catalog("local", 1, 2, Catalog { rooms: vec![a.clone(), b.clone()], ..Catalog::empty("daemon-a") }, cx);
    }));
    cx.run_until_parked();
    open_inactive(cx);
    click(cx, "room-icon-choose");
    click(cx, "room-delete");
    assert!(cx.debug_bounds("room-delete-confirm").is_none());
    select(&view, cx, Some(PathBuf::from(SVG)));
    let (input, preview) = cx.update(|window, app| {
        let d = view.read(app);
        let input = d.rename_input.clone().unwrap();
        input.update(app, |input, cx| input.replace_text_in_range(None, "unsaved", window, cx));
        let RoomIconDraft::Replace(preview) = &edit(view.read(app)).draft else { panic!("missing draft") };
        (input, Arc::downgrade(&preview.preview))
    });
    click(cx, "room-delete");
    assert!(cx.debug_bounds("room-delete-confirm").is_some());
    assert!(cx.update(|_, app| edit(view.read(app)).delete_locked()));
    cx.update(|window, app| input.update(app, |input, cx| {
        input.replace_and_mark_text_in_range(None, "한", None, window, cx);
        input.replace_text_in_range(None, "ignored", window, cx);
        assert_eq!(input.value(), "unsaved");
        assert!(!input.has_marked());
    }));
    key(cx, "enter");
    click(cx, "rename-cancel");
    assert!(cx.update(|_, app| edit(view.read(app)).confirm_delete.is_none()));
    click(cx, "room-delete");
    key(cx, "escape");
    assert!(cx.update(|_, app| edit(view.read(app)).confirm_delete.is_none()));
    key(cx, "escape");
    assert!(cx.update(|_, app| view.read(app).active_overlay.is_none()));
    open_inactive(cx);
    click(cx, "room-delete");
    cx.update(|_, app| view.update(app, |d, cx| {
        b.tabs.push(tab_rec(4, true));
        d.apply_catalog("local", 1, 3, Catalog { rooms: vec![a.clone(), b.clone()], ..Catalog::empty("daemon-a") }, cx);
        assert!(edit(d).confirm_delete.is_none());
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("rename-error").is_some());
    click(cx, "room-delete");
    click(cx, "room-delete-confirm-action");
    click(cx, "room-delete-confirm-action");
    cx.update(|_, app| view.update(app, |d, cx| {
        let test = d.bridge.test_room_icons.as_ref().unwrap();
        assert!(test.updates.borrow().is_empty());
        assert_eq!(test.deletes.borrow().len(), 1);
        let (_, _, _, params) = test.deletes.borrow()[0].clone();
        assert_eq!(params.room_id, b.id);
        assert_eq!(params.expected_tab_ids, [b.tabs[1].id.clone(), b.tabs[0].id.clone(), b.tabs[2].id.clone()]);
        assert!(edit(d).deleting);
        assert_eq!(d.active_room_id.as_ref(), Some(&a.id));
        assert_eq!(d.machines[0].cached_rooms.len(), 2, "no optimistic removal");
        d.apply_catalog("local", 1, 4, Catalog { rooms: vec![a.clone()], ..Catalog::empty("daemon-a") }, cx);
        assert!(d.active_overlay.is_none());
        assert_eq!(d.active_room_id.as_ref(), Some(&a.id));
        assert_eq!(d.machines[0].cached_rooms[0].room_id, a.id);
        assert_eq!(d.machines[0].cached_rooms.len(), 1);
        delete_reply(d, cx, 0, Ok(RoomDeleteResult { room_id: b.id.clone(), deleted: true,
            closed_tab_ids: params.expected_tab_ids, failed_tabs: vec![],
            descendants: vec![CascadeCloseOutcome { tab_id: "background".into(), run_generation: 1,
                status: ChildCloseStatus::Skipped, skip_reason: Some(CascadeSkipReason::Busy), error: None }],
        }));
        assert!(d.notice.as_deref().unwrap().contains("1 background"));
    }));
    cx.run_until_parked();
    assert!(preview.upgrade().is_none());
    assert!(packets.borrow().is_empty());
}

#[gpui::test]
fn room_delete_disabled_partial_cancel_disconnect_and_final_room(cx: &mut TestAppContext) {
    use crate::{RenameTarget, RoomKey};
    use ddg_agents_proto::{host::{RoomDeleteResult, RoomDeleteTabFailure}, rpc::{ErrorKind, RpcError}};
    let (view, cx, _) = fixture(cx, true);
    let [a, b] = records();
    open_inactive(cx);
    assert!(cx.debug_bounds("room-delete").is_some());
    click(cx, "room-delete");
    assert!(cx.debug_bounds("room-delete-confirm").is_none(), "legacy host");
    key(cx, "escape");
    cx.update(|_, app| view.update(app, |d, _| enable_room_delete(d)));
    open_inactive(cx);
    cx.update(|window, app| view.update(app, |d, cx| {
        let Some(ActiveOverlay::RenameModal(state)) = d.active_overlay.as_mut() else { panic!() };
        state.saving = true;
        let instance = edit(d).instance_id;
        d.room_delete_click(instance, false, cx);
        assert!(edit(d).confirm_delete.is_none(), "save in flight");
        let Some(ActiveOverlay::RenameModal(state)) = d.active_overlay.as_mut() else { panic!() };
        state.saving = false;
        let conn = d.bridge.test_room_icons.as_mut().unwrap().connections.remove("local").unwrap();
        d.room_delete_click(instance, false, cx);
        assert!(edit(d).confirm_delete.is_none(), "offline");
        let mut stale = TestRoomIcons::connection("daemon-a", 9, true);
        stale.delete_supported = true;
        d.bridge.test_room_icons.as_mut().unwrap().connections.insert("local".into(), stale);
        d.room_delete_click(instance, false, cx);
        assert!(edit(d).confirm_delete.is_none(), "replacement connection");
        d.bridge.test_room_icons.as_mut().unwrap().connections.insert("local".into(), conn);
        d.finish_rename(false, window, cx);
        d.open_tab_rename(window, cx);
    }));
    cx.run_until_parked();
    cx.update(|_, app| view.update(app, |d, cx| {
        let Some(ActiveOverlay::RenameModal(state)) = &d.active_overlay else { panic!("missing tab modal") };
        assert!(matches!(state.target, RenameTarget::Tab(_)));
        let (prompt, action) = d.room_delete_controls(state, cx);
        assert!(prompt.is_none() && action.is_none());
    }));
    key(cx, "escape");
    open_inactive(cx);
    click(cx, "room-delete");
    click(cx, "room-delete-confirm-action");
    cx.update(|_, app| view.update(app, |d, cx| {
        delete_reply(d, cx, 0, Ok(RoomDeleteResult { room_id: b.id.clone(), deleted: false,
            closed_tab_ids: vec![], failed_tabs: vec![RoomDeleteTabFailure { tab_id: b.tabs[0].id.clone(), error: "reap failed".into() }], descendants: vec![] }));
        assert!(!edit(d).delete_locked());
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("rename-error").is_some());
    click(cx, "room-delete");
    click(cx, "room-delete-confirm-action");
    key(cx, "escape");
    cx.update(|_, app| view.update(app, |d, cx| {
        assert_eq!(d.notice.as_deref(), Some(super::DELETE_SENT));
        delete_reply(d, cx, 1, Err(RpcError::new(ErrorKind::Unavailable, "timeout", None)));
        assert!(d.notice.as_deref().unwrap().contains("not confirmed"));
    }));
    open_inactive(cx);
    click(cx, "room-delete");
    click(cx, "room-delete-confirm-action");
    cx.update(|window, app| view.update(app, |d, cx| {
        let conn = d.bridge.test_room_icons.as_mut().unwrap().connections.remove("local").unwrap();
        d.dismiss_unavailable_room_rename(cx);
        assert!(d.active_overlay.is_none());
        assert_eq!(d.notice.as_deref(), Some(super::DELETE_LOST));
        d.bridge.test_room_icons.as_mut().unwrap().connections.insert("local".into(), conn);
        delete_reply(d, cx, 2, Ok(RoomDeleteResult { room_id: b.id.clone(), deleted: true, closed_tab_ids: vec![], failed_tabs: vec![], descendants: vec![] }));
        assert_eq!(d.notice.as_deref(), Some(super::DELETE_LOST));
        d.apply_catalog("local", 1, 2, Catalog { rooms: vec![b.clone()], ..Catalog::empty("daemon-a") }, cx);
        assert_eq!(d.active_room_id.as_ref(), Some(&b.id));
        assert!(d.machines[0].cached_rooms.iter().all(|r| r.room_id != a.id));
        d.open_rename(RenameTarget::Room(RoomKey { host_id: "local".into(), room_id: b.id.clone() }), "".into(), window, cx);
    }));
    cx.run_until_parked();
    click(cx, "room-delete");
    click(cx, "room-delete-confirm-action");
    cx.update(|_, app| view.update(app, |d, cx| {
        delete_reply(d, cx, 3, Ok(RoomDeleteResult { room_id: b.id.clone(), deleted: true, closed_tab_ids: vec![], failed_tabs: vec![], descendants: vec![] }));
        assert!(d.active_overlay.is_none());
        d.apply_catalog("local", 1, 3, Catalog::empty("daemon-a"), cx);
        assert!(d.active_room_id.is_none());
        assert!(d.machines[0].cached_rooms.is_empty());
        assert!(d.machines[0].cached_host_id.is_none());
    }));
}

fn select(view: &Entity<Desktop>, cx: &mut VisualTestContext, path: Option<PathBuf>) {
    cx.update(|_, app| {
        view.update(app, |d, _| {
            d.room_icons.picker.take().unwrap().send(path).unwrap()
        })
    });
    cx.run_until_parked();
}

fn edit(d: &Desktop) -> &RoomEdit {
    let Some(ActiveOverlay::RenameModal(s)) = &d.active_overlay else {
        panic!("not editing");
    };
    s.room_edit.as_ref().unwrap()
}

#[gpui::test]
fn inactive_room_pencil_preview_picker_cancel_reset_save_and_ime(cx: &mut TestAppContext) {
    let (view, cx, packets) = fixture(cx, true);
    let [a, mut b] = records();
    cx.simulate_resize(size(px(500.), px(395.)));
    cx.run_until_parked();
    open_inactive(cx);
    let input = cx.update(|window, app| {
        let d = view.read(app);
        assert_eq!(d.active_room_id.as_ref(), Some(&a.id));
        assert!(d.focus.is_focused(window) && d.terminal_input.is_none());
        d.rename_input.clone().unwrap()
    });
    click(cx, "room-icon-choose");
    assert!(cx.update(|_, app| edit(view.read(app)).picking));
    key(cx, "enter");
    click(cx, "rename-save");
    cx.update(|_, app| {
        assert!(
            view.read(app)
                .bridge
                .test_room_icons
                .as_ref()
                .unwrap()
                .updates
                .borrow()
                .is_empty()
        )
    });
    select(&view, cx, Some(PathBuf::from(SVG)));
    let (preview, meta) = cx.update(|window, app| {
        let d = view.read(app);
        assert!(!edit(d).picking && d.focus.is_focused(window));
        assert_eq!(d.rename_input.as_ref(), Some(&input));
        let RoomIconDraft::Replace(icon) = &edit(d).draft else {
            panic!("missing preview");
        };
        (Arc::downgrade(&icon.preview), icon.meta.clone())
    });
    click(cx, "room-icon-choose");
    select(&view, cx, None);
    cx.update(|_, app| {
        let RoomIconDraft::Replace(icon) = &edit(view.read(app)).draft else {
            panic!("picker cancel discarded draft");
        };
        assert!(Arc::ptr_eq(&icon.preview, &preview.upgrade().unwrap()));
    });
    cx.update(|window, app| {
        input.update(app, |input, cx| {
            input.replace_and_mark_text_in_range(None, "한", None, window, cx);
        })
    });
    key(cx, "enter");
    cx.update(|window, app| {
        assert!(
            view.read(app)
                .bridge
                .test_room_icons
                .as_ref()
                .unwrap()
                .updates
                .borrow()
                .is_empty()
        );
        input.update(app, |input, cx| {
            input.replace_text_in_range(None, "", window, cx)
        });
    });
    click(cx, "rename-save");
    b.icon = Some(meta.clone());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let (target, instance_id, req_id, params) =
                d.bridge.test_room_icons.as_ref().unwrap().updates.borrow()[0].clone();
            assert_eq!(params.room_id, b.id);
            assert_eq!(params.name, Some(RoomNamePatch::Keep));
            assert!(matches!(params.icon, Some(RoomIconPatch::Set { .. })));
            assert!(
                d.machines[0].rooms[1].icon.is_none(),
                "do not claim persistence before ack"
            );
            d.apply_room_rpc(
                target,
                RoomRpcReply::Update {
                    room_id: b.id.clone(),
                    instance_id,
                    req_id,
                    result: Ok(Box::new((b.clone(), Some(2)))),
                    uploaded: Some((meta.clone(), preview.upgrade().unwrap())),
                    base_seq: Some(1),
                },
                cx,
            );
            assert!(d.active_overlay.is_none());
            assert!(
                d.room_badge_image("local", &d.machines[0].rooms[1])
                    .is_some()
            );
            cx.notify();
        })
    });
    cx.run_until_parked();
    open_inactive(cx);
    click(cx, "room-icon-reset");
    cx.update(|_, app| assert!(matches!(edit(view.read(app)).draft, RoomIconDraft::Clear)));
    click(cx, "rename-cancel");
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(d.machines[0].rooms[1].icon.as_ref(), Some(&meta));
        assert_eq!(
            d.bridge
                .test_room_icons
                .as_ref()
                .unwrap()
                .updates
                .borrow()
                .len(),
            1
        );
        assert!(d.active_overlay.is_none());
    });
    assert!(packets.borrow().is_empty());
}

#[gpui::test]
fn upload_ack_releases_only_duplicate_preview_once(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, true);
    for (index, (cache_hit, cancel_before_ack)) in [(false, false), (true, false), (true, true)]
        .into_iter()
        .enumerate()
    {
        open_inactive(cx);
        click(cx, "room-icon-choose");
        select(&view, cx, Some(PathBuf::from(SVG)));
        let (meta, preview) = cx.update(|_, app| {
            let RoomIconDraft::Replace(icon) = &edit(view.read(app)).draft else {
                panic!("missing preview");
            };
            (icon.meta.clone(), icon.preview.clone())
        });
        let expected_cache_image = if cache_hit {
            cx.update(|_, app| view.read(app).room_icons.get("daemon-a", &meta).unwrap())
        } else {
            preview.clone()
        };
        assert_eq!(Arc::ptr_eq(&preview, &expected_cache_image), !cache_hit);
        RELEASED_TEXTURES.with_borrow_mut(|released| *released = Some(Vec::new()));
        click(cx, "rename-save");
        if cancel_before_ack {
            click(cx, "rename-cancel");
        }
        let mut record = records()[1].clone();
        record.icon = Some(meta.clone());
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                let (target, instance_id, req_id, _) =
                    d.bridge.test_room_icons.as_ref().unwrap().updates.borrow()[index].clone();
                d.apply_room_rpc(
                    target,
                    RoomRpcReply::Update {
                        room_id: record.id.clone(),
                        instance_id,
                        req_id,
                        result: Ok(Box::new((record, Some(index as u64 + 2)))),
                        uploaded: Some((meta.clone(), preview.clone())),
                        base_seq: Some(1),
                    },
                    cx,
                );
                assert!(d.active_overlay.is_none());
                assert!(Arc::ptr_eq(
                    &expected_cache_image,
                    &d.room_icons.get("daemon-a", &meta).unwrap()
                ));
                cx.notify();
            })
        });
        cx.run_until_parked();
        let released = RELEASED_TEXTURES.with_borrow_mut(|released| released.take().unwrap());
        if cache_hit {
            assert_eq!(released.len(), 1);
            assert!(released[0].ptr_eq(&Arc::downgrade(&preview)));
        } else {
            assert!(
                released.is_empty(),
                "dismissal must not release the promoted texture"
            );
        }
    }
}

#[gpui::test]
fn old_daemon_waits_for_rename_ack_and_old_events_cannot_retarget(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, false);
    let [a, mut b] = records();
    open_inactive(cx);
    click(cx, "room-icon-choose");
    cx.update(|_, app| assert!(!edit(view.read(app)).picking));
    cx.simulate_keystrokes("a");
    click(cx, "rename-save");
    let (target, instance_id, req_id, params) = cx.update(|_, app| {
        let d = view.read(app);
        assert!(
            matches!(&d.active_overlay, Some(ActiveOverlay::RenameModal(state)) if state.saving)
        );
        assert!(d.machines[0].rooms[1].name.is_none());
        d.bridge.test_room_icons.as_ref().unwrap().updates.borrow()[0].clone()
    });
    assert!(!target.connection.supported);
    assert_eq!(
        params.name,
        Some(RoomNamePatch::Set {
            name: Some("a".into())
        })
    );
    assert_eq!(params.icon, Some(RoomIconPatch::Keep));
    key(cx, "escape");
    cx.update(|_, app| {
        assert!(
            view.read(app)
                .notice
                .as_ref()
                .unwrap()
                .contains("already sent")
        )
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            b.name = Some("newer catalog".into());
            d.apply_catalog(
                "local",
                1,
                3,
                Catalog {
                    rooms: vec![a, b.clone()],
                    ..Catalog::empty("daemon-a")
                },
                cx,
            );
            cx.notify();
        })
    });
    cx.run_until_parked();
    open_inactive(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            assert_ne!(edit(d).instance_id, instance_id);
            let mut old = b.clone();
            old.name = Some("obsolete".into());
            d.apply_room_rpc(
                target.clone(),
                RoomRpcReply::Update {
                    room_id: b.id.clone(),
                    instance_id,
                    req_id,
                    result: Ok(Box::new((old.clone(), Some(2)))),
                    uploaded: None,
                    base_seq: Some(1),
                },
                cx,
            );
            d.apply_room_rpc(
                target,
                RoomRpcReply::Update {
                    room_id: b.id.clone(),
                    instance_id,
                    req_id,
                    result: Ok(Box::new((old, None))),
                    uploaded: None,
                    base_seq: Some(1),
                },
                cx,
            );
            assert_eq!(d.machines[0].rooms[1].name, b.name);
            assert!(d.active_overlay.is_some());
            let input = d.rename_input.clone().unwrap();
            input.update(cx, |input, _| input.paste(" edited"));
            d.bridge
                .test_room_icons
                .as_mut()
                .unwrap()
                .connections
                .insert(
                    "local".into(),
                    TestRoomIcons::connection("daemon-a", 2, false),
                );
            d.finish_rename(true, window, cx);
            assert_eq!(
                d.bridge
                    .test_room_icons
                    .as_ref()
                    .unwrap()
                    .updates
                    .borrow()
                    .len(),
                1,
                "do not dispatch an edit on the replacement connection"
            );
            d.dismiss_unavailable_room_rename(cx);
            assert!(d.active_overlay.is_none());
            cx.notify();
        })
    });
    cx.run_until_parked();
    open_inactive(cx);
    cx.simulate_keystrokes("a");
    click(cx, "rename-save");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let (target, instance_id, req_id, _) =
                d.bridge.test_room_icons.as_ref().unwrap().updates.borrow()[1].clone();
            b.name = Some("newer cataloga".into());
            d.apply_room_rpc(
                target,
                RoomRpcReply::Update {
                    room_id: b.id.clone(),
                    instance_id,
                    req_id,
                    result: Ok(Box::new((b.clone(), None))),
                    uploaded: None,
                    base_seq: Some(3),
                },
                cx,
            );
            assert_eq!(d.machines[0].rooms[1].name, b.name);
            assert!(d.active_overlay.is_none());
        })
    });
}

#[gpui::test]
fn reopened_editor_rejects_old_picker_and_failed_pick_keeps_preview(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, true);
    open_inactive(cx);
    click(cx, "room-icon-choose");
    let (old, seq) = cx.update(|_, app| {
        let e = edit(view.read(app));
        (e.instance_id, e.pick_seq)
    });
    key(cx, "escape");
    open_inactive(cx);
    select(&view, cx, Some(PathBuf::from(SVG)));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let replacement = room_icon::read(PathBuf::from(SVG).as_path()).unwrap();
            d.finish_room_pick(old, seq, Ok(Some(replacement)), cx);
            assert!(matches!(edit(d).draft, RoomIconDraft::Keep));
        })
    });
    click(cx, "room-icon-choose");
    select(&view, cx, Some(PathBuf::from(SVG)));
    let bad = tempfile::NamedTempFile::new().unwrap();
    click(cx, "room-icon-choose");
    select(&view, cx, Some(bad.path().to_owned()));
    assert!(cx.debug_bounds("rename-error").is_some());
    let preview = cx.update(|_, app| {
        let RoomIconDraft::Replace(icon) = &edit(view.read(app)).draft else {
            panic!("failed pick changed the preview");
        };
        Arc::downgrade(&icon.preview)
    });
    click(cx, "room-icon-reset");
    cx.update(|_, app| assert!(matches!(edit(view.read(app)).draft, RoomIconDraft::Clear)));
    assert!(
        preview.upgrade().is_none(),
        "reset releases the prior preview"
    );
}

#[gpui::test]
fn name_and_clear_save_independently_and_failure_preserves_both(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, true);
    let [a, mut b] = records();
    let icon = meta(42, 1);
    b.name = Some("X".into());
    b.icon = Some(icon.clone());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            install(d, "local", "daemon-a", &[a.clone(), b.clone()], true);
            d.room_icons
                .insert("daemon-a", &icon, room_icon::downloaded(pixels(1)), cx);
            cx.notify();
        })
    });
    cx.run_until_parked();
    open_inactive(cx);
    key(cx, "backspace");
    click(cx, "rename-save");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let (target, instance_id, req_id, params) =
                d.bridge.test_room_icons.as_ref().unwrap().updates.borrow()[0].clone();
            assert_eq!(params.name, Some(RoomNamePatch::Set { name: None }));
            assert_eq!(params.icon, Some(RoomIconPatch::Keep));
            d.apply_room_rpc(
                target,
                RoomRpcReply::Update {
                    room_id: b.id.clone(),
                    instance_id,
                    req_id,
                    result: Err("The host did not save the room update."),
                    uploaded: None,
                    base_seq: Some(1),
                },
                cx,
            );
            assert_eq!(d.machines[0].rooms[1].name, b.name);
            assert_eq!(d.machines[0].rooms[1].icon, b.icon);
            assert!(matches!(edit(d).draft, RoomIconDraft::Keep));
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rename-error").is_some());
    click(cx, "rename-cancel");
    open_inactive(cx);
    click(cx, "room-icon-reset");
    click(cx, "rename-save");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let (target, instance_id, req_id, params) =
                d.bridge.test_room_icons.as_ref().unwrap().updates.borrow()[1].clone();
            assert_eq!(params.name, Some(RoomNamePatch::Keep));
            assert_eq!(params.icon, Some(RoomIconPatch::Clear));
            let mut saved = b.clone();
            saved.icon = None;
            d.apply_room_rpc(
                target,
                RoomRpcReply::Update {
                    room_id: b.id.clone(),
                    instance_id,
                    req_id,
                    result: Ok(Box::new((saved, Some(3)))),
                    uploaded: None,
                    base_seq: Some(1),
                },
                cx,
            );
            // An intervening catalog older than the Save ack must not reinstate the icon.
            d.apply_catalog(
                "local",
                1,
                2,
                Catalog {
                    rooms: vec![a, b.clone()],
                    ..Catalog::empty("daemon-a")
                },
                cx,
            );
            assert_eq!(d.machines[0].rooms[1].name, b.name);
            assert!(d.machines[0].rooms[1].icon.is_none());
            assert!(d.active_overlay.is_none());
        })
    });
}

fn repo(index: usize) -> RoomRepoRecord {
    RoomRepoRecord {
        id: format!("repo_{index:016x}"),
        label: format!("repo {index}"),
        common_dir: format!("/projects/{index}/{}/.git", "long path é/".repeat(24)),
    }
}

#[test]
fn room_icon_hint_copy_and_precedence() {
    use super::room_icon_hint;

    assert_eq!(room_icon_hint(true, true), None);
    assert_eq!(
        room_icon_hint(true, false),
        Some("This host daemon does not support room icons yet. You can still rename the room.")
    );
    for supported in [true, false] {
        assert_eq!(room_icon_hint(false, supported), Some("Host is disconnected."));
    }
}

#[gpui::test]
fn edit_room_renders_icon_hint_only_for_warnings(cx: &mut TestAppContext) {
    for supported in [true, false] {
        let (view, cx, _) = fixture(cx, supported);
        open_inactive(cx);
        assert!(cx.debug_bounds("room-icon-preview").is_some());
        assert_eq!(cx.debug_bounds("room-icon-hint").is_some(), !supported);
        if supported {
            cx.update(|_, app| view.update(app, |d, cx| {
                d.bridge.test_room_icons.as_mut().unwrap().connections.remove("local");
                cx.notify();
            }));
            cx.run_until_parked();
            assert!(cx.debug_bounds("room-icon-hint").is_some(), "disconnected");
        }
    }
}

#[gpui::test]
fn edit_room_stays_single_input_and_preserves_drafts_on_auto_repo_update(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, true);
    let [a, mut b] = records();
    open_inactive(cx);
    cx.simulate_keystrokes("d r a f t");
    click(cx, "room-icon-choose");
    select(&view, cx, Some(PathBuf::from(SVG)));
    let name = cx.update(|_, app| view.read(app).rename_input.as_ref().unwrap().read(app).value().to_owned());
    assert!(name.ends_with("draft"));
    for index in 0..2 {
        b.repo = Some(repo(index));
        cx.update(|_, app| view.update(app, |d, cx| {
            d.apply_catalog("local", 1, 2 + index as u64,
                Catalog { rooms: vec![a.clone(), b.clone()], ..Catalog::empty("daemon-a") }, cx);
            assert_eq!(d.machines[0].rooms[1].repo, b.repo);
            assert_eq!(d.rename_input.as_ref().unwrap().read(cx).value(), name);
            assert!(matches!(edit(d).draft, RoomIconDraft::Replace(_)));
            cx.notify();
        }));
        cx.run_until_parked();
    }
    let expected = cx.update(|_, app| px(view.read(app).scale.current.px(340.)));
    assert!((f32::from(cx.debug_bounds("rename-modal-panel").unwrap().size.width - expected)).abs() <= 1.);
    for selector in ["room-edit-repositories", "room-repo-path-input", "room-repo-choose", "room-repo-attach"] {
        assert!(cx.debug_bounds(selector).is_none(), "{selector}");
    }
    click(cx, "rename-save");
    cx.update(|_, app| {
        let d = view.read(app);
        let updates = d.bridge.test_room_icons.as_ref().unwrap().updates.borrow();
        let [(_, _, _, params)] = updates.as_slice() else { panic!("expected a single room update") };
        assert_eq!(params.room_id, b.id);
        assert_eq!(params.name, Some(RoomNamePatch::Set { name: Some(name) }));
        assert!(matches!(params.icon, Some(RoomIconPatch::Set { .. })));
    });
}

#[gpui::test]
fn rename_tab_retains_306_pixel_panel_and_single_input(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, true);
    cx.update(|window, app| view.update(app, |d, cx| d.open_tab_rename(window, cx)));
    cx.run_until_parked();
    let expected = cx.update(|_, app| px(view.read(app).scale.current.px(306.)));
    assert!((f32::from(cx.debug_bounds("rename-modal-panel").unwrap().size.width - expected)).abs() <= 1.);
    cx.simulate_keystrokes("t a b");
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.rename_input.as_ref().unwrap().read(app).value().ends_with("tab"));
    });
}

fn meta(index: usize, dimension: u16) -> RoomIconMeta {
    RoomIconMeta {
        sha256: format!("{index:064x}"),
        mime: "image/png".into(),
        width: dimension,
        height: dimension,
        bytes: 68,
    }
}

fn pixels(dimension: u32) -> image::RgbaImage {
    image::RgbaImage::from_pixel(dimension, dimension, image::Rgba([40, 60, 100, 255]))
}

#[gpui::test]
fn cache_enforces_count_bytes_and_host_isolation(cx: &mut TestAppContext) {
    cx.update(|app| {
        let mut icons = RoomIcons::default();
        let image = room_icon::downloaded(pixels(1));
        for i in 0..CACHE_ENTRIES {
            icons.insert("a", &meta(i, 1), image.clone(), app);
        }
        assert!(icons.get("a", &meta(0, 1)).is_some()); // touch ahead of entry 1
        icons.insert("b", &meta(0, 1), image, app);
        assert_eq!(icons.cache.len(), CACHE_ENTRIES);
        assert!(icons.get("a", &meta(0, 1)).is_some());
        assert!(icons.get("b", &meta(0, 1)).is_some());
        assert!(icons.get("a", &meta(1, 1)).is_none());
        assert!(icons.get("c", &meta(0, 1)).is_none());
        let large = room_icon::downloaded(pixels(256));
        for i in 0..70 {
            icons.insert("b", &meta(i + 1000, 256), large.clone(), app);
        }
        assert_eq!(icons.used, CACHE_BYTES);
        assert_eq!(icons.cache.len(), CACHE_BYTES / (256 * 256 * 4));
    });
}

#[gpui::test]
fn fetch_budget_prioritizes_active_daemon_and_respects_section_collapse(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, true);
    cx.update(|_, app| {
        view.update(app, |d, _| {
            let rooms = |start| {
                (start..start + 130)
                    .map(|i| {
                        let mut room = room_rec(i, vec![tab_rec(i + 1000, true)]);
                        room.icon = Some(meta(i as usize, 1));
                        room
                    })
                    .collect::<Vec<_>>()
            };
            let local = rooms(1);
            let remote = rooms(201);
            install(d, "local", "daemon-a", &local, true);
            install(d, "remote", "daemon-b", &remote, true);
            d.active_host_id = "remote".into();
            d.active_room_id = Some(remote[0].id.clone());
            d.scale.ui_prefs.collapsed_sections.insert("section:rooms".into()); // Legacy heading preference is inert.
            for machine in &mut d.machines {
                machine.collapsed = true;
            }
            d.schedule_room_icons();
            assert!(d.room_icons.flights.is_empty());
            for machine in &mut d.machines {
                machine.collapsed = false;
            }
            d.schedule_room_icons();
            d.schedule_room_icons();
            assert_eq!(d.room_icons.wanted.len(), CACHE_ENTRIES);
            assert!(
                d.room_icons
                    .wanted
                    .iter()
                    .all(|(host, _)| host == "daemon-b")
            );
            assert_eq!(d.room_icons.flights.len(), super::HOST_IN_FLIGHT);
            assert_eq!(
                d.bridge
                    .test_room_icons
                    .as_ref()
                    .unwrap()
                    .gets
                    .borrow()
                    .len(),
                super::HOST_IN_FLIGHT
            );
        })
    });
}

#[gpui::test]
fn shared_hash_fetch_retries_survivor_and_does_not_cross_daemons(cx: &mut TestAppContext) {
    let (view, cx, _) = fixture(cx, true);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let [mut a, mut b] = records();
            let icon = meta(1, 1);
            a.icon = Some(icon.clone());
            b.icon = Some(icon.clone());
            install(d, "local", "daemon-a", &[a.clone(), b.clone()], true);
            install(d, "remote", "daemon-b", &[a.clone(), b.clone()], true);
            d.machine_mut("remote").unwrap().collapsed = true;
            d.schedule_room_icons();
            let (local, req_id, get) =
                d.bridge.test_room_icons.as_ref().unwrap().gets.borrow()[0].clone();
            assert_eq!(get.room_id, a.id);
            assert_eq!(
                d.room_icons.flights.len(),
                1,
                "deduplicate on one host, skip collapsed remote"
            );
            d.apply_room_rpc(
                local,
                RoomRpcReply::Icon {
                    req_id,
                    pixels: Err(()),
                },
                cx,
            );
            assert_eq!(
                d.bridge
                    .test_room_icons
                    .as_ref()
                    .unwrap()
                    .gets
                    .borrow()
                    .len(),
                1
            );
            d.apply_catalog(
                "local",
                1,
                2,
                Catalog {
                    rooms: vec![b.clone()],
                    ..Catalog::empty("daemon-a")
                },
                cx,
            );
            let (target, req_id, get) =
                d.bridge.test_room_icons.as_ref().unwrap().gets.borrow()[1].clone();
            assert_eq!(get.room_id, b.id);
            assert_eq!(target.connection.host_id(), "daemon-a");
            d.apply_room_rpc(
                target,
                RoomRpcReply::Icon {
                    req_id,
                    pixels: Ok(pixels(1)),
                },
                cx,
            );
            assert!(
                d.room_badge_image("local", &d.machines[0].rooms[0])
                    .is_some()
            );
            assert!(
                d.room_badge_image("remote", &d.machines[1].rooms[0])
                    .is_none()
            );
            d.machine_mut("remote").unwrap().collapsed = false;
            d.schedule_room_icons();
            let (target, req_id, _) =
                d.bridge.test_room_icons.as_ref().unwrap().gets.borrow()[2].clone();
            assert_eq!(target.connection.host_id(), "daemon-b");
            d.bridge
                .test_room_icons
                .as_mut()
                .unwrap()
                .connections
                .insert(
                    "remote".into(),
                    TestRoomIcons::connection("daemon-b", 2, true),
                );
            assert!(
                d.bridge
                    .get_room_icon(target.clone(), b.id.clone(), icon.clone())
                    .is_none(),
                "do not dispatch a queued get on another epoch"
            );
            assert!(!d.bridge.is_current(&BridgeMessage::RoomIcon(
                target.clone(),
                RoomRpcReply::Icon {
                    req_id,
                    pixels: Ok(pixels(1))
                }
            )));
            d.apply_room_rpc(
                target,
                RoomRpcReply::Icon {
                    req_id,
                    pixels: Ok(pixels(1)),
                },
                cx,
            );
            assert!(
                d.room_badge_image("remote", &d.machines[1].rooms[0])
                    .is_none()
            );
        })
    });
}
