//! Private staging and publication. The host state lock, when needed, precedes
//! the store lock. Neither lock is held across a terminal RPC.

use crate::term_conn::TermConn;
use ddg_agents_proto::{
    host::*,
    id::{fill_csprng, parse_session_id},
    rpc::{ErrorKind, RpcError},
    terminal::{ControlLease, PtyInfo},
};
use ddg_attachment_validate::{Format, validate_bytes};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::time::Instant;

#[path = "host_service/attachment_fs.rs"]
mod disk;
use disk::Dir;

const OS: ManagedRootOs = if cfg!(windows) {
    ManagedRootOs::Windows
} else {
    ManagedRootOs::Unix
};

pub(crate) fn denied() -> RpcError {
    RpcError::permission_denied("attachment operator or controller is not current")
}
fn storage_error(_: io::Error) -> RpcError {
    RpcError::new(
        ErrorKind::Unavailable,
        "attachment storage unavailable",
        None,
    )
}
fn new_id(prefix: &str) -> io::Result<String> {
    let mut bytes = [0; 16];
    fill_csprng(&mut bytes).map_err(io::Error::other)?;
    Ok(format!("{prefix}_{:032x}", u128::from_be_bytes(bytes)))
}

#[derive(Clone)]
pub(crate) struct UploadOwner {
    pub operator: u64,
    pub term: Arc<TermConn>, // Also binds Core namespace, boot generation, and hello.conn_id.
    pub session: String,
    pub generation: u64,
    pub pty: u32,
    pub epoch: u64,
    pub correlation: String,
}

impl UploadOwner {
    pub fn matches_pty(&self, pty: &PtyInfo) -> bool {
        self.session == pty.session_id
            && self.generation == pty.run_generation
            && self.pty == pty.pty_id
            && pty.controller
                == Some(ControlLease {
                    conn_id: self.term.hello.conn_id,
                    epoch: self.epoch,
                })
    }
}

struct Item {
    manifest: AttachmentStageItem,
    file: Option<File>,
    offset: u64,
    sha: Sha256,
}

struct Upload {
    owner: UploadOwner,
    items: Vec<Item>,
    touched: Instant,
    committing: bool,
}

impl Upload {
    fn usage(&self) -> Usage {
        Usage {
            bytes: self.items.iter().map(|i| i.manifest.byte_len).sum(),
            items: self.items.len(),
        }
    }
}

#[derive(Default)]
struct Usage {
    bytes: u64,
    items: usize,
}
impl Usage {
    fn add(&mut self, other: &Self) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.items = self.items.saturating_add(other.items);
    }
}

// ponytail: disk is the quota ledger; bounded private trees are scanned at begin,
// not tracked in a second durable store that can disagree after a crash.
pub(crate) struct Store {
    path: PathBuf,
    staging: Dir,
    live: Dir,
    uploads: HashMap<String, Upload>,
    dirty_staging: bool,
    pub revision: u64,
}

#[derive(Default)]
pub(crate) struct Attachments {
    store: Mutex<Option<Store>>,
    pub lease_changed: Arc<tokio::sync::Notify>,
}

impl Attachments {
    pub fn initialize(&self, state: &Path) {
        *self.lock() = Store::open(state).ok();
    }

    pub fn lock(&self) -> MutexGuard<'_, Option<Store>> {
        self.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn invalidate_operator(&self, operator: u64) {
        if let Some(store) = self.lock().as_mut() {
            store.remove_where(|u| u.owner.operator == operator);
        }
    }
}

fn item_name(index: usize, kind: AttachmentFormat) -> String {
    format!("{:02}.{}", index + 1, kind.extension())
}
fn generation_name(generation: u64) -> String {
    format!("g{generation}")
}
fn parse_generation(name: &str) -> Option<u64> {
    let value = name.strip_prefix('g')?.parse().ok()?;
    (generation_name(value) == name).then_some(value)
}

impl Store {
    fn open(state: &Path) -> io::Result<Self> {
        let path = disk::local_absolute(state)?.join("attachments");
        let root = Dir::root(&path)?;
        let staging = root.ensure(".staging")?;
        let live = root.ensure("live")?;
        for name in staging.names()? {
            staging.remove(&name)?;
        }
        Ok(Self {
            path,
            staging,
            live,
            uploads: HashMap::new(),
            dirty_staging: false,
            revision: 0,
        })
    }

    fn generation_dir(&self, session: &str, generation: u64) -> PathBuf {
        self.path
            .join("live")
            .join(session)
            .join(generation_name(generation))
    }

    pub fn owner(&self, id: &str, operator: u64) -> Result<UploadOwner, RpcError> {
        let upload = self.uploads.get(id).ok_or_else(denied)?;
        if upload.owner.operator != operator || upload.committing || expired(upload) {
            return Err(denied());
        }
        Ok(upload.owner.clone())
    }

    fn reserve(
        &self,
        owner: &UploadOwner,
        manifest: &[AttachmentStageItem],
    ) -> Result<(), RpcError> {
        let conflict = || {
            RpcError::new(
                ErrorKind::Conflict,
                "attachment storage quota exceeded",
                None,
            )
        };
        if self.uploads.len() >= MAX_ATTACHMENT_UPLOADS_PER_HOST
            || self
                .uploads
                .values()
                .filter(|u| u.owner.session == owner.session)
                .count()
                >= MAX_ATTACHMENT_UPLOADS_PER_SESSION
        {
            return Err(conflict());
        }
        self.reserve_live(
            &owner.session,
            owner.generation,
            Usage {
                bytes: manifest.iter().map(|i| i.byte_len).sum(),
                items: manifest.len(),
            },
        )
    }

    fn reserve_live(
        &self,
        session_id: &str,
        run_generation: u64,
        mut generation: Usage,
    ) -> Result<(), RpcError> {
        if self.dirty_staging {
            return Err(storage_error(io::ErrorKind::Other.into()));
        }
        let mut global = generation.bytes;
        for upload in self.uploads.values() {
            let usage = upload.usage();
            global = global.saturating_add(usage.bytes);
            if upload.owner.session == session_id && upload.owner.generation == run_generation {
                generation.add(&usage);
            }
        }
        for session in self.live.names().map_err(storage_error)? {
            let dir = self.live.child(&session).map_err(storage_error)?;
            for name in dir.names().map_err(storage_error)? {
                let g = dir.child(&name).map_err(storage_error)?;
                let mut usage = Usage::default();
                for batch in g.names().map_err(storage_error)? {
                    let dir = g.child(&batch).map_err(storage_error)?;
                    for item in dir.names().map_err(storage_error)? {
                        usage.add(&Usage {
                            bytes: dir.file_len(&item).map_err(storage_error)?,
                            items: 1,
                        });
                    }
                }
                global = global.saturating_add(usage.bytes);
                if session == session_id && name == generation_name(run_generation) {
                    generation.add(&usage);
                }
            }
        }
        if global > MAX_ATTACHMENT_HOST_BYTES
            || generation.bytes > MAX_ATTACHMENT_GENERATION_BYTES
            || generation.items > MAX_ATTACHMENT_GENERATION_ITEMS
        {
            return Err(RpcError::new(
                ErrorKind::Conflict,
                "attachment storage quota exceeded",
                None,
            ));
        }
        Ok(())
    }

    pub fn begin(
        &mut self,
        owner: UploadOwner,
        manifest: Vec<AttachmentStageItem>,
    ) -> Result<AttachmentStageBeginResult, RpcError> {
        self.expire();
        self.reserve(&owner, &manifest)?;
        let upload_id = new_id("upl").map_err(storage_error)?;
        let prefix = self
            .generation_dir(&owner.session, owner.generation)
            .join("");
        let dir = self.staging.create(&upload_id).map_err(storage_error)?;
        let items = manifest
            .into_iter()
            .enumerate()
            .map(|(index, manifest)| {
                let file = dir.create_file(&item_name(index, manifest.kind))?;
                Ok(Item {
                    manifest,
                    file: Some(file),
                    offset: 0,
                    sha: Sha256::new(),
                })
            })
            .collect::<io::Result<Vec<_>>>();
        drop(dir);
        match items {
            Ok(items) => {
                self.uploads.insert(
                    upload_id.clone(),
                    Upload {
                        owner,
                        items,
                        touched: Instant::now(),
                        committing: false,
                    },
                );
            }
            Err(e) => {
                self.remove(&upload_id);
                return Err(storage_error(e));
            }
        }
        Ok(AttachmentStageBeginResult {
            upload_id,
            chunk_max_bytes: ATTACHMENT_CHUNK_MAX_BYTES,
            managed_root_os: OS,
            managed_live_prefix: prefix.to_str().expect("root was checked").to_owned(),
        })
    }

    pub fn append(
        &mut self,
        params: AttachmentStageChunkParams,
        operator: u64,
    ) -> Result<AttachmentStageChunkResult, RpcError> {
        self.owner(&params.upload_id, operator)?;
        let bytes = params.decode_chunk()?;
        let upload = self.uploads.get_mut(&params.upload_id).ok_or_else(denied)?;
        let index = upload
            .items
            .iter()
            .position(|i| i.offset < i.manifest.byte_len);
        if index != Some(params.item_index) {
            return Err(RpcError::invalid_params(
                "attachment items must arrive in manifest order",
            ));
        }
        let item = &mut upload.items[params.item_index];
        let next_offset = item.offset + bytes.len() as u64;
        if params.offset != item.offset || next_offset > item.manifest.byte_len {
            return Err(RpcError::invalid_params(
                "invalid attachment chunk offset or length",
            ));
        }
        if let Err(e) = item
            .file
            .as_mut()
            .expect("unsealed upload")
            .write_all(&bytes)
        {
            self.remove(&params.upload_id);
            return Err(storage_error(e));
        }
        item.offset = next_offset;
        item.sha.update(bytes);
        upload.touched = Instant::now();
        Ok(AttachmentStageChunkResult { next_offset })
    }

    pub fn seal(&mut self, id: &str, operator: u64) -> Result<Vec<SealedItem>, RpcError> {
        self.owner(id, operator)?;
        let invalid = || RpcError::invalid_params("attachment image, length or digest mismatch");
        let upload = self.uploads.get_mut(id).ok_or_else(denied)?;
        let dir = self.staging.child(id).map_err(storage_error)?;
        let mut items = Vec::with_capacity(upload.items.len());
        for (index, item) in upload.items.iter().enumerate() {
            let m = &item.manifest;
            if item.offset != m.byte_len || format!("{:x}", item.sha.clone().finalize()) != m.sha256
            {
                return Err(invalid());
            }
            items.push(SealedItem {
                file: dir
                    .open_file(&item_name(index, m.kind))
                    .map_err(storage_error)?,
                manifest: m.clone(),
            });
        }
        for item in &mut upload.items {
            drop(item.file.take());
        }
        upload.committing = true;
        Ok(items)
    }

    /// Caller has received explicit approval from the current Core, and holds
    /// the lifecycle lock. No ID or live path is created before this point.
    pub fn publish(&mut self, id: &str) -> Result<AttachmentStageCommitResult, RpcError> {
        let upload = self
            .uploads
            .get(id)
            .filter(|u| u.committing)
            .ok_or_else(denied)?;
        let owner = &upload.owner;
        let staged_batch_id = new_id("bat").map_err(storage_error)?;
        let g = self
            .live
            .ensure(&owner.session)
            .and_then(|dir| dir.ensure(&generation_name(owner.generation)))
            .map_err(storage_error)?;
        let path = self
            .generation_dir(&owner.session, owner.generation)
            .join(&staged_batch_id);
        let result = AttachmentStageCommitResult {
            client_request_id: owner.correlation.clone(),
            staged_batch_id,
            session_id: owner.session.clone(),
            run_generation: owner.generation,
            pty_id: owner.pty,
            control_epoch: owner.epoch,
            managed_root_os: OS,
            items: upload
                .items
                .iter()
                .enumerate()
                .map(|(index, item)| AttachmentStagedItem {
                    index,
                    kind: item.manifest.kind,
                    byte_len: item.manifest.byte_len,
                    sha256: item.manifest.sha256.clone(),
                    host_path: path
                        .join(item_name(index, item.manifest.kind))
                        .to_str()
                        .expect("root was checked")
                        .to_owned(),
                })
                .collect(),
        };
        self.staging
            .move_child(id, &g, &result.staged_batch_id)
            .map_err(storage_error)?;
        self.uploads.remove(id);
        self.revision = self.revision.wrapping_add(1);
        Ok(result)
    }

    pub fn abort_if_present(&mut self, id: &str) {
        if self.uploads.contains_key(id) {
            self.remove(id);
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.uploads.remove(id);
        self.dirty_staging |= self.staging.remove(id).is_err();
    }

    fn remove_where(&mut self, mut predicate: impl FnMut(&Upload) -> bool) {
        let ids: Vec<_> = self
            .uploads
            .iter()
            .filter(|(_, u)| predicate(u))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.remove(&id);
        }
    }

    pub fn expire(&mut self) {
        self.remove_where(|u| expired(u) || !u.owner.term.is_alive());
    }

    pub fn active(&self) -> Vec<(String, UploadOwner)> {
        self.uploads
            .iter()
            .filter(|(_, u)| !u.committing)
            .map(|(id, u)| (id.clone(), u.owner.clone()))
            .collect()
    }

    pub fn invalidate_epoch(
        &mut self,
        server: &TermConn,
        session: &str,
        generation: u64,
        pty: u32,
        epoch: u64,
    ) {
        self.remove_where(|u| {
            let owner = &u.owner;
            !u.committing
                && owner.session == session
                && owner.generation == generation
                && owner.pty == pty
                && owner.term.hello.server_id == server.hello.server_id
                && owner.term.hello.boot_generation == server.hello.boot_generation
                && owner.epoch < epoch
        });
    }

    pub fn invalidate_listed(&mut self, id: &str) {
        if self.uploads.get(id).is_some_and(|u| !u.committing) {
            self.remove(id);
        }
    }

    pub fn reap(&mut self, session: &str, generation: u64) {
        self.remove_where(|u| u.owner.session == session && u.owner.generation == generation);
        if parse_session_id(session).is_ok()
            && let Ok(dir) = self.live.child(session)
        {
            let _ = dir.remove(&generation_name(generation));
        }
    }

    pub fn gc(&mut self, preserve: impl Fn(&str, u64) -> bool) -> io::Result<()> {
        for name in self.staging.names()? {
            if !self.uploads.contains_key(&name) {
                self.staging.remove(&name)?;
            }
        }
        self.dirty_staging = false;
        for session in self.live.names()? {
            if parse_session_id(&session).is_err() {
                continue;
            }
            let dir = self.live.child(&session)?;
            for name in dir.names()? {
                if let Some(generation) = parse_generation(&name)
                    && !preserve(&session, generation)
                    && !self
                        .uploads
                        .values()
                        .any(|u| u.owner.session == session && u.owner.generation == generation)
                {
                    dir.remove(&name)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct SealedItem {
    file: File,
    manifest: AttachmentStageItem,
}

impl SealedItem {
    pub fn validate(self) -> Result<(), RpcError> {
        let m = self.manifest;
        let invalid = || RpcError::invalid_params("attachment image, length or digest mismatch");
        let mut bytes = Vec::with_capacity(m.byte_len as usize);
        self.file
            .take(m.byte_len + 1)
            .read_to_end(&mut bytes)
            .map_err(storage_error)?;
        if bytes.len() as u64 != m.byte_len {
            return Err(invalid());
        }
        let format = match m.kind {
            AttachmentFormat::Png => Format::Png,
            AttachmentFormat::Jpeg => Format::Jpeg,
            AttachmentFormat::Webp => Format::Webp,
        };
        let meta = validate_bytes(format, &bytes).map_err(|_| invalid())?;
        if format!("{:x}", sha2::digest::Output::<Sha256>::from(meta.sha256)) != m.sha256 {
            return Err(invalid());
        }
        Ok(())
    }
}

fn expired(upload: &Upload) -> bool {
    !upload.committing
        && upload.touched.elapsed() >= Duration::from_secs(ATTACHMENT_UPLOAD_IDLE_SECS)
}
