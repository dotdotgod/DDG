use super::platform::StagedDropDir;
use ddg_agents_proto::host::{RoomId, TabId};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) const FILE_DROP_DELIVERY_TIMEOUT: Duration = Duration::from_millis(2000);

pub(crate) struct PendingDropTarget {
    pub(crate) host_id: String,
    pub(crate) room_id: RoomId,
    pub(crate) tab_id: TabId,
    pub(crate) run_generation: u64,
    pub(crate) conn_id: Option<u64>,
}

pub(crate) struct PendingFileDropDelivery {
    pub(crate) id: u64,
    pub(crate) target: PendingDropTarget,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) staged_dir: StagedDropDir,
    pub(crate) activated: bool,
    pub(crate) deadline: Instant,
}
pub(crate) fn format_dropped_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| escape_shell_path(&p.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn escape_shell_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(
            ch,
            ' ' | '\t'
                | '\''
                | '"'
                | '\\'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '&'
                | ';'
                | '|'
                | '<'
                | '>'
                | '$'
                | '`'
                | '*'
                | '?'
                | '!'
                | '#'
                | '~'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(crate) fn is_safe_file_drop_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|s| !s.chars().any(char::is_control))
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum DeliveryStep {
    Expire,
    WaitForActivation,
    Cancel,
    Focus,
    Deliver,
}

impl PendingFileDropDelivery {
    pub(super) fn next_step(&self, now: Instant, active: bool, eligible: bool) -> DeliveryStep {
        if now >= self.deadline {
            DeliveryStep::Expire
        } else if !active && !self.activated {
            DeliveryStep::WaitForActivation
        } else if !active || !eligible {
            DeliveryStep::Cancel
        } else if !self.activated {
            DeliveryStep::Focus
        } else {
            DeliveryStep::Deliver
        }
    }
}

pub(crate) struct DropTargetStatus {
    pub running: bool,
    pub closing: bool,
    pub visible: bool,
    pub run_generation: u64,
    pub attached_or_attaching: bool,
    pub attachment_conn_id: Option<u64>,
    pub waiting_for_control: bool,
}

impl DropTargetStatus {
    pub(super) fn eligible(&self, target: &PendingDropTarget, active: bool) -> bool {
        let attachment_ok = if self.attached_or_attaching {
            self.attachment_conn_id == target.conn_id
                || cfg!(test) && self.attachment_conn_id.is_none()
        } else {
            !active
        };
        self.running
            && !self.closing
            && self.visible
            && self.run_generation == target.run_generation
            && attachment_ok
    }
}
