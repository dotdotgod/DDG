//! Room-specific editing and icon fetching; tab rename stays in the shared modal.
use std::{
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ddg_agents_proto::host::{RoomIconMeta, RoomIconPatch, RoomNamePatch, RoomUpdateParams};
use gpui::{ImageSource, ObjectFit, PathPromptOptions};

use crate::{
    host_bridge::{RoomConnection, RoomRpcReply, RoomRpcTarget},
    room_icon::{self, PreparedRoomIcon},
    *,
};

const CACHE_ENTRIES: usize = 128;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const HOST_IN_FLIGHT: usize = 4;
const HOST_WAITING: usize = 32;
const FAILURES: usize = 256;
const ALREADY_SENT: &str =
    "Room update was already sent to the host; waiting for host confirmation.";

const DELETE_SENT: &str = "Room delete was already sent to the host; waiting for host confirmation.";
const DELETE_LOST: &str = "Connection lost while deleting room. Check the room after reconnecting.";
const MEMBERSHIP_CHANGED: &str = "Room sessions changed. Click Delete again to confirm.";

#[derive(Default)]
pub(crate) enum RoomIconDraft {
    #[default]
    Keep,
    Clear,
    Replace(PreparedRoomIcon),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum RoomEditField {
    #[default]
    Name,
    RepoPath,
}

pub(crate) struct RoomEdit {
    pub instance_id: u64,
    pub initial_name: Option<String>,
    pub connection: Option<RoomConnection>,
    pub draft: RoomIconDraft,
    pub picking: bool,
    pub pick_seq: u64,
    pub confirm_delete: Option<Vec<TabId>>,
    pub deleting: bool,
    pub pending_delete_req_id: Option<u64>,
    pub field: RoomEditField,
    pub repo_input: Entity<ModalTextInput>,
    pub repo_picking: bool,
    pub repo_pick_seq: u64,
    pub repo_pending: Option<WorktreeTicket>,
    pub repo_error: Option<String>,
    pub repo_notice: Option<String>,
}

impl RoomEdit {
    pub fn new(
        instance_id: u64,
        initial_name: Option<String>,
        connection: Option<RoomConnection>,
        repo_input: Entity<ModalTextInput>,
    ) -> Self {
        Self {
            instance_id,
            initial_name,
            connection,
            draft: RoomIconDraft::Keep,
            picking: false,
            pick_seq: 0,
            confirm_delete: None,
            deleting: false,
            pending_delete_req_id: None,
            field: RoomEditField::default(),
            repo_input,
            repo_picking: false,
            repo_pick_seq: 0,
            repo_pending: None,
            repo_error: None,
            repo_notice: None,
        }
    }

    pub(crate) fn delete_supported(&self) -> bool {
        self.connection.as_ref().is_some_and(|c| c.delete_supported)
    }

    pub(crate) fn delete_locked(&self) -> bool {
        self.deleting || self.confirm_delete.is_some()
    }

    pub(super) fn repo_busy(&self) -> bool {
        self.repo_picking || self.repo_pending.is_some()
    }

    fn supported(&self) -> bool {
        self.connection.as_ref().is_some_and(|c| c.supported)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Fetch {
    target: RoomRpcTarget,
    room_id: RoomId,
    icon: RoomIconMeta,
}

#[derive(Default)]
pub(crate) struct RoomIcons {
    // The display cache never owns source/encoded bytes or registers with AppAssets.
    cache: HashMap<(String, String), CacheEntry>,
    used: usize,
    clock: Cell<u64>,
    flights: HashMap<u64, Fetch>,
    failures: VecDeque<Fetch>,
    wanted: HashSet<(String, String)>,
    sent_notice: Option<(String, u64)>,
    pending_deletes: HashMap<u64, (RoomRpcTarget, RoomId, u64)>,
    delete_sent_notice: Option<u64>,
    #[cfg(test)]
    picker: Option<tokio::sync::oneshot::Sender<Option<PathBuf>>>,
}

struct CacheEntry {
    image: Arc<RenderImage>,
    meta: RoomIconMeta,
    touched: Cell<u64>,
}

fn room_delete_prompt(label: &str, count: usize) -> String {
    if count == 0 {
        format!("Delete room \"{label}\"? Attached repository links will be removed; files on disk are not deleted.")
    } else {
        let sessions = if count == 1 { "session" } else { "sessions" };
        format!("Delete room \"{label}\" and close {count} {sessions}? Running processes and background children will end. Files on disk are not deleted.")
    }
}

fn decoded_bytes(meta: &RoomIconMeta) -> usize {
    usize::from(meta.width) * usize::from(meta.height) * 4
}

fn release(image: Arc<RenderImage>, cx: &mut App) {
    // A bridge drain or click may be inside a window update; defer until it's back in App.
    cx.defer(move |cx| {
        #[cfg(test)]
        tests::record_texture_release(&image);
        cx.drop_image(image, None);
    });
}

impl RoomIcons {
    fn tick(&self) -> u64 {
        let next = self.clock.get() + 1;
        self.clock.set(next);
        next
    }

    fn get(&self, host: &str, meta: &RoomIconMeta) -> Option<Arc<RenderImage>> {
        let entry = self.cache.get(&(host.to_owned(), meta.sha256.clone()))?;
        if entry.meta != *meta {
            return None;
        }
        entry.touched.set(self.tick());
        Some(entry.image.clone())
    }

    fn insert(
        &mut self,
        host: &str,
        meta: &RoomIconMeta,
        image: Arc<RenderImage>,
        cx: &mut App,
    ) -> bool {
        let key = (host.to_owned(), meta.sha256.clone());
        let bytes = decoded_bytes(meta);
        if let Some(entry) = self.cache.get(&key) {
            entry.touched.set(self.tick());
            return false;
        }
        while self.cache.len() >= CACHE_ENTRIES || self.used + bytes > CACHE_BYTES {
            let key = self
                .cache
                .iter()
                .min_by_key(|(key, entry)| (self.wanted.contains(*key), entry.touched.get()))
                .unwrap()
                .0
                .clone();
            let entry = self.cache.remove(&key).unwrap();
            self.used -= decoded_bytes(&entry.meta);
            release(entry.image, cx);
        }
        self.cache.insert(
            key,
            CacheEntry {
                image,
                meta: meta.clone(),
                touched: Cell::new(self.tick()),
            },
        );
        self.used += bytes;
        true
    }

    fn fail(&mut self, fetch: Fetch) {
        if self.failures.len() == FAILURES {
            self.failures.pop_front();
        }
        self.failures.push_back(fetch);
    }

    pub fn forget_profile(&mut self, profile: &str) {
        self.flights
            .retain(|_, fetch| fetch.target.profile != profile);
        self.failures
            .retain(|fetch| fetch.target.profile != profile);
    }
}

pub(crate) fn release_preview(draft: RoomIconDraft, cx: &mut App) {
    if let RoomIconDraft::Replace(prepared) = draft {
        release(prepared.preview, cx);
    }
}

impl Desktop {
    pub(crate) fn note_room_update_sent(&mut self, host: String, req_id: u64) {
        self.room_icons.sent_notice = Some((host, req_id));
        self.notice = Some(ALREADY_SENT.into());
    }

    pub(crate) fn forget_room_icon_connection(&mut self, profile: &str) {
        self.room_icons.forget_profile(profile);
        let lost: Vec<_> = self.room_icons.pending_deletes.extract_if(|_, (target, _, _)| target.profile == profile)
            .map(|(req, _)| req).collect();
        for req in lost {
            self.room_delete_connection_lost(req);
        }
        if self
            .room_icons
            .sent_notice
            .as_ref()
            .is_some_and(|(host, _)| host == profile)
        {
            self.room_icons.sent_notice = None;
            if self.notice.as_deref() == Some(ALREADY_SENT) {
                self.notice =
                    Some("Connection lost while saving. Check the room after reconnecting.".into());
            }
        }
    }

    fn room_icon_room(&self, key: &RoomKey) -> Option<&RoomView> {
        self.machine(&key.host_id)?
            .rooms
            .iter()
            .find(|room| room.id == key.room_id && room.is_selectable())
    }

    pub(crate) fn room_connection(&self, profile: &str) -> Option<RoomConnection> {
        let machine = self.machine(profile)?;
        let connection = self.bridge.room_connection(profile)?;
        (machine.has_live_catalog() && matches!(&machine.conn_state,
            super::ConnectionState::Connected { host_id, conn_id, .. }
                if host_id == connection.host_id() && *conn_id == connection.conn_id()))
        .then_some(connection)
    }

    pub(crate) fn room_badge_image(
        &self,
        profile: &str,
        room: &RoomView,
    ) -> Option<Arc<RenderImage>> {
        let connection = self.room_connection(profile)?;
        if !connection.supported {
            return None;
        }
        self.room_icons
            .get(connection.host_id(), room.icon.as_ref()?)
    }

    pub(crate) fn schedule_room_icons(&mut self) {
        self.room_icons.flights.retain(|_, fetch| {
            self.bridge.room_connection(&fetch.target.profile).as_ref()
                == Some(&fetch.target.connection)
        });
        let mut wanted = HashSet::new();
        let mut wanted_bytes = 0;
        let mut candidates = Vec::new();
        for machine in self
            .machines
            .iter()
            .filter(|m| m.profile.id == self.active_host_id)
            .chain(
                self.machines
                    .iter()
                    .filter(|m| m.profile.id != self.active_host_id),
            )
        {
            if machine.collapsed && self.show_machine_sections() {
                continue;
            }
            let Some(connection) = self
                .room_connection(&machine.profile.id)
                .filter(|c| c.supported)
            else {
                continue;
            };
            let active = self
                .room_icons
                .flights
                .values()
                .filter(|f| f.target.profile == machine.profile.id)
                .count();
            let mut queued = Vec::new();
            let mut queued_hashes = HashSet::new();
            for room in machine
                .rooms
                .iter()
                .filter(|room| room.is_selectable())
            {
                let Some(icon) = room.icon.as_ref() else {
                    continue;
                };
                let key = (
                    machine.connected_host_id.as_deref().unwrap(),
                    icon.sha256.as_str(),
                );
                if !wanted.contains(&key) {
                    let bytes = decoded_bytes(icon);
                    if wanted.len() >= CACHE_ENTRIES || wanted_bytes + bytes > CACHE_BYTES {
                        continue;
                    }
                    wanted.insert(key);
                    wanted_bytes += bytes;
                }
                if self
                    .room_icons
                    .cache
                    .contains_key(&(key.0.to_owned(), key.1.to_owned()))
                    || self
                        .room_icons
                        .flights
                        .values()
                        .any(|f| f.target.connection.host_id() == key.0 && f.icon.sha256 == key.1)
                    || queued_hashes.contains(&key.1)
                {
                    continue;
                }
                let fetch = Fetch {
                    target: RoomRpcTarget {
                        profile: machine.profile.id.clone(),
                        connection: connection.clone(),
                    },
                    room_id: room.id.clone(),
                    icon: icon.clone(),
                };
                let failed = self.room_icons.failures.iter().any(|failure| {
                    failure.target == fetch.target
                        && failure.icon == fetch.icon
                        && machine.rooms.iter().any(|room| {
                            room.id == failure.room_id
                                && room.icon.as_ref() == Some(icon)
                                && room.is_selectable()
                        })
                });
                if queued.len() < HOST_IN_FLIGHT + HOST_WAITING && !failed {
                    queued_hashes.insert(key.1);
                    queued.push(fetch);
                }
            }
            // Recompute the bounded wait list from the current catalog instead of retaining stale entries.
            candidates.extend(
                queued
                    .into_iter()
                    .take(HOST_IN_FLIGHT.saturating_sub(active)),
            );
        }
        self.room_icons.wanted = wanted
            .into_iter()
            .map(|(host, hash)| (host.to_owned(), hash.to_owned()))
            .collect();
        for fetch in candidates {
            let same_host = self
                .room_icons
                .flights
                .values()
                .filter(|f| f.target.connection.host_id() == fetch.target.connection.host_id());
            if same_host.clone().count() >= HOST_IN_FLIGHT
                || same_host
                    .clone()
                    .any(|f| f.icon.sha256 == fetch.icon.sha256)
            {
                continue;
            }
            if let Some(req_id) = self.bridge.get_room_icon(
                fetch.target.clone(),
                fetch.room_id.clone(),
                fetch.icon.clone(),
            ) {
                self.room_icons.flights.insert(req_id, fetch);
            }
        }
    }

    pub(crate) fn apply_room_rpc(
        &mut self,
        target: RoomRpcTarget,
        reply: RoomRpcReply,
        cx: &mut Context<Self>,
    ) {
        match reply {
            RoomRpcReply::Icon { req_id, pixels } => {
                if !self
                    .room_icons
                    .flights
                    .get(&req_id)
                    .is_some_and(|fetch| fetch.target == target)
                {
                    return;
                }
                let fetch = self.room_icons.flights.remove(&req_id).unwrap();
                let current = self.room_icons.wanted.contains(&(
                    target.connection.host_id().to_owned(),
                    fetch.icon.sha256.clone(),
                )) && self.room_connection(&target.profile).as_ref()
                    == Some(&target.connection)
                    && self
                        .room_icon_room(&RoomKey {
                            host_id: target.profile.clone(),
                            room_id: fetch.room_id.clone(),
                        })
                        .and_then(|room| room.icon.as_ref())
                        == Some(&fetch.icon);
                if current {
                    match pixels {
                        Ok(pixels) => {
                            self.room_icons.insert(
                                target.connection.host_id(),
                                &fetch.icon,
                                room_icon::downloaded(pixels),
                                cx,
                            );
                        }
                        Err(()) => self.room_icons.fail(fetch),
                    }
                }
            }
            RoomRpcReply::Delete { room_id, instance_id, req_id, result } => {
                self.apply_room_delete_reply(target, room_id, instance_id, req_id, result, cx);
            }
            RoomRpcReply::Update {
                room_id,
                instance_id,
                req_id,
                result,
                uploaded,
                base_seq,
            } => {
                if self.room_connection(&target.profile).as_ref() != Some(&target.connection) {
                    return;
                }
                let result = result.map(|reply| *reply);
                if self
                    .room_icons
                    .sent_notice
                    .as_ref()
                    .is_some_and(|(host, req)| host == &target.profile && *req == req_id)
                {
                    self.room_icons.sent_notice = None;
                    if self.notice.as_deref() == Some(ALREADY_SENT) {
                        self.notice = match &result {
                            Ok((record, _)) if record.id == room_id => None,
                            Ok(_) => Some("Unexpected room update response.".into()),
                            Err(message) => Some((*message).into()),
                        };
                    }
                }
                let matches = matches!(&self.active_overlay, Some(ActiveOverlay::RenameModal(state))
                    if state.pending_req_id == Some(req_id)
                    && matches!(&state.target, RenameTarget::Room(key) if key.host_id == target.profile && key.room_id == room_id)
                    && state.room_edit.as_ref().is_some_and(|edit| edit.instance_id == instance_id && edit.connection.as_ref() == Some(&target.connection)));
                match result {
                    Ok((record, seq)) if record.id == room_id => {
                        if let Some(machine) = self.machine_mut(&target.profile)
                            && seq.map_or(machine.catalog_seq == base_seq, |seq| {
                                seq >= machine.catalog_seq.unwrap_or(0)
                            })
                            && let Some(room) =
                                machine.rooms.iter_mut().find(|room| room.id == record.id)
                            && seq.unwrap_or(0) >= room.icon_ack_seq
                        {
                            room.name = record.name;
                            room.auto_name = record.auto_name;
                            if let Some(seq) = seq {
                                room.icon = record.icon.filter(room_icon::valid_meta);
                                room.icon_ack_seq = seq;
                            }
                            let seed =
                                uploaded.filter(|(meta, _)| Some(meta) == room.icon.as_ref());
                            if let Some((meta, image)) = seed
                                && self.room_icons.insert(
                                    target.connection.host_id(),
                                    &meta,
                                    image.clone(),
                                    cx,
                                )
                                && matches
                                && let Some(ActiveOverlay::RenameModal(state)) =
                                    &mut self.active_overlay
                                && let Some(edit) = &mut state.room_edit
                                && matches!(&edit.draft, RoomIconDraft::Replace(icon) if Arc::ptr_eq(&icon.preview, &image))
                            {
                                // Cache now owns the preview; dismissal must not drop its texture.
                                edit.draft = RoomIconDraft::Keep;
                            }
                            // On a cache hit, dismissal releases the duplicate preview. If the
                            // modal already closed, that release was already scheduled.
                        }
                        self.sync_cached_rooms_for(&target.profile);
                        if matches {
                            self.dismiss_rename(false, cx);
                        }
                    }
                    other if matches => {
                        if let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay {
                            state.saving = false;
                            state.pending_req_id = None;
                            state.error = Some(
                                other
                                    .err()
                                    .unwrap_or("Unexpected room update response.")
                                    .into(),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        self.schedule_room_icons();
    }

    pub(crate) fn dismiss_unavailable_room_rename(&mut self, cx: &mut Context<Self>) {
        self.reconcile_room_delete_connections();
        self.reconcile_room_repo_connections(cx);
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else {
            return;
        };
        let (RenameTarget::Room(key), Some(edit)) = (&state.target, &state.room_edit) else {
            return;
        };
        let same_connection = self.room_connection(&key.host_id) == edit.connection;
        if !same_connection || self.room_icon_room(key).is_none() {
            self.dismiss_rename(true, cx);
        } else if edit.confirm_delete.is_some() && !edit.deleting
            && self.room_delete_members(key) != edit.confirm_delete
        {
            self.invalidate_room_delete(cx);
        }
    }

    fn room_delete_members(&self, key: &RoomKey) -> Option<Vec<TabId>> {
        let room = self.room_icon_room(key)?;
        let mut ids: Vec<_> = room.tabs.iter().map(|tab| tab.id.clone()).collect();
        ids.sort_unstable();
        Some(ids)
    }

    fn room_delete_enabled(&self, state: &RenameModalState, key: &RoomKey) -> bool {
        state.room_edit.as_ref().is_some_and(|edit| {
            !edit.picking && !edit.repo_busy() && !edit.deleting
                && (!state.saving || edit.confirm_delete.is_some())
                && edit.delete_supported() && self.room_connection(&key.host_id) == edit.connection
                && self.room_icon_room(key).is_some()
                && !self.room_icons.pending_deletes.values().any(|(target, room, _)| {
                    target.profile == key.host_id && room == &key.room_id
                        && edit.connection.as_ref() == Some(&target.connection)
                })
        })
    }

    fn invalidate_room_delete(&mut self, cx: &mut Context<Self>) {
        if let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay
            && let Some(edit) = &mut state.room_edit
        {
            edit.confirm_delete = None;
            state.saving = false;
            state.error = Some(MEMBERSHIP_CHANGED.into());
            cx.notify();
        }
    }

    fn room_delete_click(&mut self, instance: u64, confirm: bool, cx: &mut Context<Self>) {
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else { return };
        let (RenameTarget::Room(key), Some(edit)) = (&state.target, &state.room_edit) else { return };
        if edit.instance_id != instance || edit.confirm_delete.is_some() != confirm
            || !self.room_delete_enabled(state, key)
            || self.rename_has_marked(state, cx)
        {
            return;
        }
        let members = self.room_delete_members(key).unwrap();
        if confirm && edit.confirm_delete.as_ref() != Some(&members) {
            self.invalidate_room_delete(cx);
            return;
        }
        let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay else { return };
        let edit = state.room_edit.as_mut().unwrap();
        state.error = None;
        if let RenameTarget::Room(key) = &state.target {
            if confirm {
                let target = RoomRpcTarget { profile: key.host_id.clone(), connection: edit.connection.clone().unwrap() };
                let req_id = self.bridge.delete_room(target.clone(), instance, key.room_id.clone(), members);
                if let Some(req_id) = req_id {
                    edit.deleting = true;
                    edit.pending_delete_req_id = Some(req_id);
                    self.room_icons.pending_deletes.insert(req_id, (target, key.room_id.clone(), instance));
                } else {
                    edit.confirm_delete = None;
                    state.saving = false;
                    state.error = Some("Room delete was not sent to the host.".into());
                }
            } else {
                edit.confirm_delete = Some(members);
                // ModalTextInput uses this lock even for an IME callback from an earlier render.
                state.saving = true;
            }
        }
        cx.notify();
    }

    pub(crate) fn cancel_room_delete(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay else { return false };
        let Some(edit) = &mut state.room_edit else { return false };
        if edit.deleting {
            self.room_icons.delete_sent_notice = edit.pending_delete_req_id;
            self.notice = Some(DELETE_SENT.into());
        } else if edit.confirm_delete.take().is_some() {
            state.saving = false;
            cx.notify();
            return true;
        }
        false
    }

    fn room_delete_connection_lost(&mut self, req_id: u64) {
        if self.room_icons.delete_sent_notice == Some(req_id) {
            self.room_icons.delete_sent_notice = None;
        }
        self.notice = Some(DELETE_LOST.into());
    }

    fn reconcile_room_delete_connections(&mut self) {
        let lost: Vec<_> = self.room_icons.pending_deletes.iter()
            .filter(|(_, (target, _, _))| self.room_connection(&target.profile).as_ref() != Some(&target.connection))
            .map(|(&req, _)| req).collect();
        for req in lost {
            self.room_icons.pending_deletes.remove(&req);
            self.room_delete_connection_lost(req);
        }
    }

    fn apply_room_delete_reply(
        &mut self,
        target: RoomRpcTarget,
        room_id: RoomId,
        instance_id: u64,
        req_id: u64,
        result: Result<ddg_agents_proto::host::RoomDeleteResult, ddg_agents_proto::rpc::RpcError>,
        cx: &mut Context<Self>,
    ) {
        if self.room_connection(&target.profile).as_ref() != Some(&target.connection)
            || self.room_icons.pending_deletes.get(&req_id) != Some(&(target.clone(), room_id.clone(), instance_id))
        {
            return;
        }
        self.room_icons.pending_deletes.remove(&req_id);
        let sent_notice_matches = self.room_icons.delete_sent_notice == Some(req_id);
        if sent_notice_matches {
            self.room_icons.delete_sent_notice = None;
        }
        let matching = matches!(&self.active_overlay, Some(ActiveOverlay::RenameModal(state))
            if matches!(&state.target, RenameTarget::Room(key) if key.host_id == target.profile && key.room_id == room_id)
            && state.room_edit.as_ref().is_some_and(|edit| edit.instance_id == instance_id
                && edit.pending_delete_req_id == Some(req_id) && edit.connection.as_ref() == Some(&target.connection)));
        let error = match result {
            Ok(result) if result.room_id == room_id && result.deleted => {
                let remaining = result.descendants.iter().filter(|tab| {
                    use ddg_agents_proto::host::{CascadeSkipReason, ChildCloseStatus};
                    tab.status != ChildCloseStatus::Ended && tab.skip_reason != Some(CascadeSkipReason::AlreadyEnded)
                }).count();
                if matching { self.dismiss_rename(false, cx); }
                if remaining > 0 {
                    self.notice = Some(format!("Room deleted; {remaining} background session(s) could not be closed."));
                } else if sent_notice_matches && self.notice.as_deref() == Some(DELETE_SENT) {
                    self.notice = None;
                }
                cx.notify();
                return;
            }
            Ok(result) if result.room_id == room_id => format!(
                "Room was not deleted. Closed {} sessions; {} failed to close.",
                result.closed_tab_ids.len(), result.failed_tabs.len(),
            ),
            Ok(_) => "Unexpected room delete response. Check the room state before trying again.".into(),
            Err(error) if error.data.code.as_deref() == Some("room_membership_changed") => MEMBERSHIP_CHANGED.into(),
            Err(error) => format!("Room deletion was not confirmed: {}. Check the room state before trying again.", error.message),
        };
        if matching && let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay {
            let edit = state.room_edit.as_mut().unwrap();
            edit.confirm_delete = None;
            edit.deleting = false;
            edit.pending_delete_req_id = None;
            state.saving = false;
            state.error = Some(error);
        } else {
            self.notice = Some(error);
        }
        cx.notify();
    }

    pub(crate) fn room_delete_controls(
        &self,
        state: &RenameModalState,
        cx: &mut Context<Self>,
    ) -> (Option<gpui::Stateful<Div>>, Option<gpui::Stateful<Div>>) {
        let (RenameTarget::Room(key), Some(edit)) = (&state.target, &state.room_edit) else { return (None, None) };
        let Some(room) = self.room_icon_room(key) else { return (None, None) };
        let confirm = edit.confirm_delete.as_ref();
        let prompt = confirm.map(|ids| {
            div().id("room-delete-confirm").debug_selector(|| "room-delete-confirm".into())
                .p_2().rounded_sm().bg(rgb(0x452727)).text_color(rgb(0xffd1cd))
                .child(room_delete_prompt(&room.label(), ids.len()))
        });
        let enabled = self.room_delete_enabled(state, key);
        let id = if confirm.is_some() { "room-delete-confirm-action" } else { "room-delete" };
        let instance = edit.instance_id;
        let confirming = confirm.is_some();
        let action = div().id(id).debug_selector(move || id.into()).px_1p5().py_0p5().rounded_sm()
            .text_color(rgb(if enabled { 0xffcfca } else { 0x969696 }))
            .when(confirming, |button| button.bg(rgb(if enabled { 0xa52d35 } else { 0x633239 })))
            .when(enabled, |button| {
                button.cursor_pointer().hover(move |style| style.bg(rgb(if confirming { 0xbe3740 } else { 0x453033 })))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.room_delete_click(instance, confirming, cx);
                    }))
            })
            .child(if edit.deleting { "Deleting..." } else if confirming { "Confirm Delete" } else { "Delete" });
        (prompt, Some(action))
    }

    pub(crate) fn save_room_edit(
        &mut self,
        key: RoomKey,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let connection = self.room_connection(&key.host_id);
        let base_seq = self.machine(&key.host_id).and_then(|m| m.catalog_seq);
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else {
            return false;
        };
        let Some(edit) = &state.room_edit else {
            return false;
        };
        if state.saving || edit.picking || edit.delete_locked() || edit.repo_busy()
            || self.rename_has_marked(state, cx)
        {
            return true;
        }
        let name = if name == edit.initial_name {
            RoomNamePatch::Keep
        } else {
            RoomNamePatch::Set { name }
        };
        if matches!(name, RoomNamePatch::Keep) && matches!(edit.draft, RoomIconDraft::Keep) {
            return false;
        }
        let Some(connection) = connection.filter(|c| edit.connection.as_ref() == Some(c)) else {
            if let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay {
                state.error = Some("Cannot save while the host is disconnected.".into());
            }
            cx.notify();
            return true;
        };
        let (icon, uploaded) = match &edit.draft {
            RoomIconDraft::Keep => (RoomIconPatch::Keep, None),
            RoomIconDraft::Clear => (RoomIconPatch::Clear, None),
            RoomIconDraft::Replace(icon) => (
                RoomIconPatch::Set {
                    mime: icon.meta.mime.clone(),
                    data_b64: STANDARD.encode(&icon.png),
                },
                Some((icon.meta.clone(), icon.preview.clone())),
            ),
        };
        if !connection.supported && !matches!(icon, RoomIconPatch::Keep) {
            return true;
        }
        let target = RoomRpcTarget {
            profile: key.host_id,
            connection,
        };
        let req_id = self.bridge.update_room(
            target,
            edit.instance_id,
            RoomUpdateParams {
                room_id: key.room_id,
                name: Some(name),
                icon: Some(icon),
            },
            uploaded,
            base_seq,
        );
        let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay else { return true };
        state.pending_req_id = req_id;
        state.saving = req_id.is_some();
        state.error = req_id
            .is_none()
            .then(|| "Cannot save while the host is disconnected.".into());
        cx.notify();
        true
    }

    pub(crate) fn room_icon_controls(
        &self,
        state: &RenameModalState,
        key: &RoomKey,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let edit = state.room_edit.as_ref()?;
        let room = self.room_icon_room(key)?;
        let image = match &edit.draft {
            RoomIconDraft::Keep => self.room_badge_image(&key.host_id, room),
            RoomIconDraft::Clear => None,
            RoomIconDraft::Replace(icon) => Some(icon.preview.clone()),
        };
        let has_custom = match edit.draft {
            RoomIconDraft::Keep => room.icon.is_some(),
            RoomIconDraft::Clear => false,
            RoomIconDraft::Replace(_) => true,
        };
        let connected =
            self.room_connection(&key.host_id) == edit.connection && edit.connection.is_some();
        let instance = edit.instance_id;
        let enabled = self.room_icon_editable(state, key, instance, cx);
        let text = if text.trim().is_empty() {
            &room.auto_name
        } else {
            text
        };
        let hint = if !connected {
            "Host is disconnected."
        } else if !edit.supported() {
            "This host daemon does not support room icons yet. You can still rename the room."
        } else {
            "PNG, JPEG, WebP, SVG, or ICO · Synced on host"
        };
        Some(
            div()
                .flex()
                .gap_2()
                .items_center()
                .child(
                    room_badge(self.ui_scale, room.id.as_str(), text, image, true)
                        .debug_selector(|| "room-icon-preview".into()),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    Self::primary_action(
                                        div()
                                            .id("room-icon-choose")
                                            .debug_selector(|| "room-icon-choose".into())
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm(),
                                        enabled,
                                    )
                                    .when(enabled, |button| {
                                        button.on_click(cx.listener(move |this, _, window, cx| {
                                            this.choose_room_icon(instance, window, cx)
                                        }))
                                    })
                                    .child(if edit.picking {
                                        "Choosing image…"
                                    } else {
                                        "Choose Image…"
                                    }),
                                )
                                .child(
                                    Self::primary_action(
                                        div()
                                            .id("room-icon-reset")
                                            .debug_selector(|| "room-icon-reset".into())
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm(),
                                        enabled && has_custom,
                                    )
                                    .when(enabled && has_custom, |button| {
                                        button.on_click(
                                            cx.listener(move |this, _, _, cx| this.reset_room_icon(instance, cx)),
                                        )
                                    })
                                    .child("Reset to Initial"),
                                ),
                        )
                        .child(div().text_xs().text_color(rgb(0xbcbcbc)).child(hint)),
                ),
        )
    }

    pub(super) fn room_repo_status(&self, edit: &RoomEdit, key: &RoomKey) -> Option<&'static str> {
        if edit.connection.is_none() || self.room_connection(&key.host_id) != edit.connection {
            Some("offline")
        } else {
            self.worktree_status(&key.host_id)
        }
    }

    pub(super) fn room_repo_editable(&self, state: &RenameModalState, key: &RoomKey) -> bool {
        state.room_edit.as_ref().is_some_and(|edit| {
            !state.saving && !edit.picking && !edit.delete_locked() && !edit.repo_busy()
                && self.room_repo_status(edit, key).is_none() && self.room_icon_room(key).is_some()
        })
    }

    fn room_repo_local(&self, key: &RoomKey) -> bool {
        self.machine(&key.host_id).is_some_and(|host| matches!(host.profile.transport, HostTransport::Local { .. }))
    }

    pub(super) fn room_repo_controls(
        &self,
        state: &RenameModalState,
        key: &RoomKey,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let edit = state.room_edit.as_ref()?;
        let room = self.room_icon_room(key)?;
        let instance = edit.instance_id;
        let status = self.room_repo_status(edit, key);
        let editable = self.room_repo_editable(state, key);
        let enabled = editable && !self.rename_has_marked(state, cx);
        let button = |id: &'static str, label| {
            Self::primary_action(div().id(id).debug_selector(move || id.into())
                .px_1p5().py_0p5().rounded_sm(), enabled).child(label)
        };
        Some(div().id("room-edit-repositories").debug_selector(|| "room-edit-repositories".into())
            .flex_none().min_w_0().flex().flex_col().gap_1()
            .border_t_1().border_color(rgb(0x3a3a3a)).pt_2()
            .child("Repositories")
            .child(div().text_xs().text_color(rgb(0xbcbcbc)).child("Link a Git repository without changing its files. Changing the first tab can replace or clear the attached repositories. Attaching applies immediately; Cancel does not undo it."))
            .when(room.repos.is_empty(), |d| d.child(div().text_xs().child("No repositories attached.")))
            .children(room.repos.iter().map(|repo| {
                div().debug_selector(|| format!("room-edit-repo:{}", repo.id))
                    .min_w_0().flex().gap_2().text_xs()
                    .child(div().min_w_0().truncate().child(sanitize_display_text(&repo.label, 40)))
                    .child(div().flex_1().min_w_0().truncate().text_color(rgb(0xbcbcbc))
                        .child(sanitize_display_text(&repo.common_dir, 120)))
            }))
            .when_some(status, |d, status| d.child(Self::worktree_badge(status)).child(div().text_xs().child(
                if status == "offline" { "Connect to this room’s host to attach a repository." }
                else { "Update this host daemon to attach repositories." }
            )))
            .when(status.is_none(), |d| d.child(div().text_xs().child("Repository absolute path"))
                .child(self.rename_field_view(&edit.repo_input, RoomEditField::RepoPath,
                    Some((instance, edit.field, editable)), cx))
                .child(div().flex().flex_wrap().gap_1()
                    .when(self.room_repo_local(key), |buttons| buttons.child(
                        button("room-repo-choose", if edit.repo_picking { "Choosing folder…" } else { "Choose Folder…" })
                            .when(enabled, |b| b.on_click(cx.listener(move |this, _, window, cx| {
                                this.choose_room_repo_folder(instance, window, cx);
                            })))
                    ))
                    .child(button("room-repo-attach", if edit.repo_pending.is_some() { "Attaching…" } else { "Attach Repo" })
                        .when(enabled, |b| b.on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_room_repo_attach(instance, cx);
                        }))))))
            .children(edit.repo_error.as_ref().map(|error| div().id("room-repo-error")
                .debug_selector(|| "room-repo-error".into()).text_color(rgb(0xe5a074)).child(error.clone())))
            .children(edit.repo_notice.as_ref().map(|notice| div().id("room-repo-notice")
                .debug_selector(|| "room-repo-notice".into()).text_color(rgb(0xe5c07b)).child(notice.clone()))))
    }

    fn choose_room_repo_folder(&mut self, instance: u64, window: &Window, cx: &mut Context<Self>) {
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else { return };
        let (RenameTarget::Room(key), Some(edit)) = (&state.target, &state.room_edit) else { return };
        if edit.instance_id != instance || !self.room_repo_editable(state, key)
            || !self.room_repo_local(key) || self.rename_has_marked(state, cx)
        {
            return;
        }
        let key = key.clone();
        let Some(connection) = self.bridge.worktree_connection(&key.host_id) else { return };
        let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay else { return };
        let edit = state.room_edit.as_mut().unwrap();
        edit.repo_picking = true;
        edit.repo_pick_seq += 1;
        let seq = edit.repo_pick_seq;
        cx.notify();
        #[cfg(test)]
        let test = self.bridge.test_worktrees.is_some().then(|| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.worktrees.repo_picker = Some(tx);
            rx
        });
        #[cfg(not(test))]
        let test: Option<tokio::sync::oneshot::Receiver<Option<PathBuf>>> = None;
        let picked = test.is_none().then(|| cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Attach Git Repository".into()),
        }));
        cx.spawn_in(window, async move |desktop, cx| {
            let result = if let Some(test) = test {
                test.await.map_err(|_| "Could not open the folder picker.".to_owned())
            } else {
                match picked.unwrap().await {
                    Ok(Ok(paths)) => Ok(paths.and_then(|paths| paths.into_iter().next())),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(_) => Err("Could not open the folder picker.".into()),
                }
            };
            let _ = cx.update(|window, app| desktop.update(app, |this, cx| {
                let Some(ActiveOverlay::RenameModal(state)) = &this.active_overlay else { return };
                let Some(edit) = state.room_edit.as_ref() else { return };
                if !matches!(&state.target, RenameTarget::Room(target) if *target == key)
                    || edit.instance_id != instance || edit.repo_pick_seq != seq || !edit.repo_picking
                {
                    return;
                }
                let live = !state.saving && !edit.picking && !edit.delete_locked() && edit.repo_pending.is_none()
                    && this.room_repo_status(edit, &key).is_none() && this.room_icon_room(&key).is_some()
                    && this.room_repo_local(&key)
                    && this.bridge.worktree_connection(&key.host_id).as_ref() == Some(&connection);
                let Some(ActiveOverlay::RenameModal(state)) = &mut this.active_overlay else { return };
                let edit = state.room_edit.as_mut().unwrap();
                edit.repo_picking = false;
                if live {
                    this.focus.focus(window);
                    match result {
                        Ok(Some(path)) => match path.to_str() {
                            Some(path) => {
                                edit.repo_input.update(cx, |input, _| input.set_worktree_value(path));
                                edit.field = RoomEditField::RepoPath;
                                edit.repo_error = None;
                            }
                            None => edit.repo_error = Some("The selected path is not valid UTF-8.".into()),
                        },
                        Ok(None) => {}
                        Err(error) => edit.repo_error = Some(error),
                    }
                }
                cx.notify();
            }));
        }).detach();
    }

    fn room_icon_editable(&self, state: &RenameModalState, key: &RoomKey, instance: u64, cx: &App) -> bool {
        state.room_edit.as_ref().is_some_and(|edit| {
            edit.instance_id == instance && edit.supported() && !edit.picking && !state.saving
                && !edit.delete_locked() && !edit.repo_busy() && !self.rename_has_marked(state, cx)
                && self.room_connection(&key.host_id) == edit.connection && self.room_icon_room(key).is_some()
        })
    }

    fn reset_room_icon(&mut self, instance: u64, cx: &mut Context<Self>) {
        if !matches!(&self.active_overlay, Some(ActiveOverlay::RenameModal(state))
            if matches!(&state.target, RenameTarget::Room(key) if self.room_icon_editable(state, key, instance, cx)))
        {
            return;
        }
        let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay else { return };
        let edit = state.room_edit.as_mut().unwrap();
        release_preview(std::mem::replace(&mut edit.draft, RoomIconDraft::Clear), cx);
        state.error = None;
        cx.notify();
    }

    fn live_room_pick(&self, instance: u64, seq: u64) -> bool {
        matches!(&self.active_overlay, Some(ActiveOverlay::RenameModal(state))
            if matches!(&state.target, RenameTarget::Room(key) if self.room_icon_room(key).is_some()
                && state.room_edit.as_ref().is_some_and(|edit| edit.instance_id == instance && edit.picking && edit.pick_seq == seq
                    && !state.saving && !edit.delete_locked() && !edit.repo_busy()
                    && self.room_connection(&key.host_id) == edit.connection)))
    }

    fn finish_room_pick(
        &mut self,
        instance: u64,
        seq: u64,
        result: Result<Option<PreparedRoomIcon>, &'static str>,
        cx: &mut Context<Self>,
    ) {
        if !self.live_room_pick(instance, seq) {
            return;
        }
        if let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay
            && let Some(edit) = &mut state.room_edit
        {
            edit.picking = false;
            match result {
                Ok(Some(icon)) => {
                    release_preview(
                        std::mem::replace(&mut edit.draft, RoomIconDraft::Replace(icon)),
                        cx,
                    );
                    state.error = None;
                }
                Ok(None) => {}
                Err(error) => state.error = Some(error.into()),
            }
            cx.notify();
        }
    }

    fn choose_room_icon(&mut self, instance: u64, window: &Window, cx: &mut Context<Self>) {
        if !matches!(&self.active_overlay, Some(ActiveOverlay::RenameModal(state))
            if matches!(&state.target, RenameTarget::Room(key) if self.room_icon_editable(state, key, instance, cx)))
        {
            return;
        }
        let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay else {
            return;
        };
        let edit = state.room_edit.as_mut().unwrap();
        edit.picking = true;
        edit.pick_seq += 1;
        let token = (edit.instance_id, edit.pick_seq);
        cx.notify();
        #[cfg(test)]
        if self.bridge.test_room_icons.is_some() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.room_icons.picker = Some(tx);
            Self::run_room_picker(
                token,
                async move { rx.await.map_err(|_| "Could not open the file picker.") },
                window,
                cx,
            );
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a room image".into()),
        });
        Self::run_room_picker(
            token,
            async move {
                picked
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .ok_or("Could not open the file picker.")
                    .map(|paths| paths.and_then(|paths| paths.into_iter().next()))
            },
            window,
            cx,
        );
    }

    fn run_room_picker(
        (instance, seq): (u64, u64),
        picked: impl std::future::Future<Output = Result<Option<PathBuf>, &'static str>> + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |desktop, cx| {
            let selected = picked.await;
            let live = cx
                .update(|window, app| {
                    desktop.update(app, |this, _| {
                        let live = this.live_room_pick(instance, seq);
                        if live {
                            this.focus.focus(window);
                        }
                        live
                    })
                })
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            if !live {
                return;
            }
            let result = match selected {
                Ok(Some(path)) => {
                    cx.background_executor()
                        .spawn(async move { room_icon::read(&path).map(Some) })
                        .await
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            let _ = cx.update(|_, app| {
                desktop.update(app, |this, cx| {
                    this.finish_room_pick(instance, seq, result, cx)
                })
            });
        })
        .detach();
    }
}

pub(crate) fn room_badge(
    scale: UiScale,
    id: &str,
    label: &str,
    image: Option<Arc<RenderImage>>,
    preview: bool,
) -> Div {
    let size = px(scale.px(if preview { 44. } else { 18. }));
    let badge = div()
        .flex_none()
        .size(size)
        .rounded(px(scale.px(if preview { 10. } else { 4.5 })))
        .overflow_hidden();
    if let Some(image) = image {
        badge.bg(rgba(0xffffff12)).child(
            img(ImageSource::Render(image))
                .size_full()
                .object_fit(ObjectFit::Contain),
        )
    } else {
        badge
            .bg(rgb(room_icon::color(id)))
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(0xffffff))
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(scale.px(if preview { 22. } else { 10.5 })))
            .line_height(size)
            .child(room_icon::initial(label))
    }
}

#[cfg(test)]
mod tests;
