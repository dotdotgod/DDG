use super::platform::StagedDropDir;
use ddg_agents_proto::host::{RoomId, TabId};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) const FILE_DROP_DELIVERY_TIMEOUT: Duration = Duration::from_millis(2000);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PendingDropTarget {
    pub(crate) host_id: String,
    pub(crate) room_id: RoomId,
    pub(crate) tab_id: TabId,
    pub(crate) run_generation: u64,
    pub(crate) conn_id: u64,
    pub(crate) authority: DropAuthority,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DropAuthority {
    Attaching { request: u64, pty: u32 },
    Claiming { request: u64, channel: u32, pty: u32 },
    Controlled { channel: u32, pty: u32, epoch: u64 },
}

pub(crate) struct PendingFileDropDelivery {
    pub(crate) id: u64,
    pub(crate) target: PendingDropTarget,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) staged_dir: StagedDropDir,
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

impl PendingDropTarget {
    pub(crate) fn input(&self) -> Option<crate::terminal_interaction::InputTarget> {
        let DropAuthority::Controlled { channel, .. } = self.authority else { return None };
        Some(crate::terminal_interaction::InputTarget {
            host: self.host_id.clone(),
            tab_id: self.tab_id.clone(),
            run_generation: self.run_generation,
            channel,
        })
    }
}
