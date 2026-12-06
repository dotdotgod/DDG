use ddg_agents_proto::{host::TabId, terminal::ControlMode};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusTargetKind {
    Normal,
    BackgroundPeek,
    PluginOverlay,
}

pub(crate) struct FocusControlIntent {
    pub(crate) seq: u64,
    pub(crate) host_id: String,
    pub(crate) tab_id: TabId,
    pub(crate) run_generation: u64,
    pub(crate) kind: FocusTargetKind,
    pub(crate) conn_id: Option<u64>,
    pub(crate) consumed: bool,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct TabControl {
    pub(crate) conn_id: Option<u64>,
    pub(crate) epoch: u64,
    pub(crate) unowned_after_epoch: Option<u64>,
    pub(crate) observed: Option<ControlMode>,
    pub(crate) pending: Option<ScopedClaim>,
}

impl TabControl {
    pub(crate) fn record_epoch(&mut self, epoch: u64) {
        self.epoch = self.epoch.max(epoch);
        if self.unowned_after_epoch.is_some_and(|floor| epoch > floor) {
            self.unowned_after_epoch = None;
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ScopedClaim {
    pub(crate) request: u64,
    pub(crate) conn_id: u64,
    pub(crate) pty_id: u32,
    pub(crate) run_generation: u64,
    pub(crate) channel: u32,
}

pub(crate) fn peek_release_allowed(normal_tab: bool, running: bool) -> bool {
    !normal_tab && running
}

#[derive(Default)]
pub(crate) struct FocusControlState {
    pub(crate) window_active: bool,
    pub(crate) focus_seq: u64,
    pub(crate) focus_control: Option<FocusControlIntent>,
    pub(crate) startup_focus: bool,
    pub(crate) peek_releasing: HashMap<(String, TabId), u64>,
}

pub(super) struct FocusTarget {
    pub host_id: String,
    pub tab_id: TabId,
    pub run_generation: u64,
    pub kind: FocusTargetKind,
    pub conn_id: Option<u64>,
}

pub(super) enum FocusEffect {
    Claim {
        kind: FocusTargetKind,
        host: String,
        tab: TabId,
        connection: u64,
    },
}

impl FocusControlState {
    pub(crate) fn new(window_active: bool) -> Self {
        Self {
            window_active,
            startup_focus: window_active,
            ..Self::default()
        }
    }
    pub(super) fn begin_intent(&mut self) {
        self.startup_focus = false;
        self.focus_seq += 1;
    }
    pub(super) fn record_target(&mut self, target: FocusTarget) {
        self.focus_control = Some(FocusControlIntent {
            seq: self.focus_seq,
            host_id: target.host_id,
            tab_id: target.tab_id,
            run_generation: target.run_generation,
            kind: target.kind,
            conn_id: target.conn_id,
            consumed: false,
        });
    }
    pub(super) fn advance(
        &mut self,
        target: FocusTarget,
        mode: ControlMode,
    ) -> Option<FocusEffect> {
        let intent = self.focus_control.as_mut()?;
        let connection = target.conn_id?;
        if intent.consumed
            || intent.seq != self.focus_seq
            || intent.kind != target.kind
            || intent.host_id != target.host_id
            || intent.tab_id != target.tab_id
            || intent.run_generation != target.run_generation
            || intent.conn_id != Some(connection)
        {
            return None;
        }
        intent.consumed = true;
        (mode != ControlMode::Control).then_some(FocusEffect::Claim {
            kind: target.kind,
            host: target.host_id,
            tab: target.tab_id,
            connection,
        })
    }
}
