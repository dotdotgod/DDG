use super::*;
use crate::platform_clipboard::ClipboardRead;
use crate::runner_attach::{
    Ack, Approval, DeliveryEndpoint, DeliveryOutcome, Draft, Runner, RunnerAttach,
};
use ddg_agents_proto::host::{AttachmentFormat, AttachmentStageBeginParams, AttachmentStageItem};
use ddg_agents_proto::terminal::ForegroundHint;
use ddg_agents_transport::client::{AttachmentStageError, AttachmentStager};
use ddg_attachment_validate::{Error, Format, Snapshot};
use tokio::sync::oneshot;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PasteDestination {
    pub input: InputTarget,
    pub host_id: String,
    pub conn_id: u64,
    pty_id: u32,
    epoch: u64,
    room: String,
    focus_seq: u64,
    window_id: u64,
    pane_id: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    destination: PasteDestination,
    route: AttachmentRoute,
}

#[derive(Clone, PartialEq, Eq)]
enum AttachmentRoute {
    Runner(Runner, ForegroundHint),
    RemoteDrop(HostTransport, file_drop::PendingDropTarget),
}

pub(super) struct PendingAttachment {
    id: String,
    target: Target,
    stager: Arc<AttachmentStager>,
    phase: Phase,
}

enum Phase {
    Validating,
    Confirm(Vec<Snapshot>),
    Staging(oneshot::Sender<()>),
    Cancelling,
    Delivering { attempted: bool },
}

#[derive(Default)]
pub(super) struct ConfirmationKeys {
    enter: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum KeyAction {
    Pass,
    Consume,
    Attach,
    Cancel,
}

impl ConfirmationKeys {
    fn down(&mut self, key: &str, held: bool, plain: bool, pending: bool) -> KeyAction {
        if key == "enter" {
            if pending || self.enter && held {
                self.enter = true;
                return if pending && plain && !held {
                    KeyAction::Attach
                } else {
                    KeyAction::Consume
                };
            }
            self.enter = false; // A fresh down also proves release outside the window.
        }
        if pending && key == "escape" && plain {
            return if held {
                KeyAction::Consume
            } else {
                KeyAction::Cancel
            };
        }
        KeyAction::Pass
    }

    pub(super) fn up(&mut self, key: &str) {
        if key == "enter" {
            self.enter = false;
        }
    }
}

fn runner(profile: Option<&str>, fg: Option<&ForegroundHint>) -> Option<Runner> {
    let fg = fg.filter(|fg| fg.pid != 0)?;
    let comm = process_arg_name(&fg.comm, false)?;
    let name = match &fg.script_hint {
        Some(script) if is_interpreter_name(&comm) => {
            let script = process_arg_name(script, false)?;
            strip_script_extension(&script).to_owned()
        }
        Some(_) => return None,
        None => comm,
    };
    match (profile?, name.as_str()) {
        ("claude-code" | "claude", "claude") => Some(Runner::Claude),
        ("codex", "codex") => Some(Runner::Codex),
        ("pi", "pi" | "pi-coding-agent") => Some(Runner::Pi),
        ("antigravity" | "agy", "agy") => Some(Runner::Agy),
        _ => None,
    }
}

fn runner_name(runner: Runner) -> &'static str {
    match runner {
        Runner::Claude => "Claude Code",
        Runner::Codex => "Codex",
        Runner::Pi => "Pi",
        Runner::Agy => "Antigravity",
    }
}

fn route(runner: Option<Runner>, bracketed: bool) -> Result<Runner, &'static str> {
    match runner {
        Some(Runner::Pi) => Err("Pi attachment extension host channel is not provisioned yet"),
        Some(Runner::Agy) => Err("Antigravity attachment is pending verification"),
        Some(runner) if bracketed => Ok(runner),
        _ => Err("No eligible foreground runner with bracketed paste enabled"),
    }
}

const UNKNOWN: &str = "Attachment result unknown. Check the original runner input for [Image #N] before manually submitting. DDG did not submit or retry.";

fn stage_notice(error: AttachmentStageError) -> &'static str {
    match error {
        AttachmentStageError::Unsupported => {
            "Attachment blocked: Host update required. Nothing sent to the runner."
        }
        AttachmentStageError::Unknown => {
            "Attachment result unknown: host may have saved managed copies. Nothing sent to the runner; no retry."
        }
        AttachmentStageError::Cancelled => "Attachment cancelled. Nothing sent to the runner.",
        _ => "Attachment staging failed. Nothing sent to the runner; no retry.",
    }
}

impl Desktop {
    fn attachment_destination(&self, input: InputTarget, window: &Window) -> Option<PasteDestination> {
        let tab = self.room()?.focused_tab()?;
        let ConnectionState::Connected {
            host_id, conn_id, ..
        } = &self.machine(&input.host)?.conn_state
        else {
            return None;
        };
        Some(PasteDestination {
            pty_id: tab.pty_id()?,
            epoch: tab.control.epoch,
            room: self.room()?.id.clone(),
            input,
            host_id: host_id.clone(),
            conn_id: *conn_id,
            focus_seq: self.focus_ctl.focus_seq,
            window_id: window.window_handle().window_id().as_u64(),
            pane_id: tab.surface.id,
        })
    }

    fn attachment_target(&self, destination: PasteDestination) -> Result<Target, &'static str> {
        let tab = self
            .terminal_tab(&destination.input.host, &destination.input.tab_id)
            .ok_or("Destination changed")?;
        let foreground = tab
            .activity
            .as_ref()
            .filter(|act| act.run_generation == destination.input.run_generation)
            .and_then(|act| act.foreground.as_ref());
        let runner = route(
            runner(tab.agent_profile.as_deref(), foreground),
            self.paste_is_bracketed(Some(&destination.input)),
        )?;
        Ok(Target {
            destination,
            route: AttachmentRoute::Runner(
                runner,
                foreground.expect("matched runner has foreground").clone(),
            ),
        })
    }

    pub(super) fn paste_clipboard(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        read: impl FnOnce() -> ClipboardRead,
    ) {
        if self.pending_attachment.is_some() {
            return;
        }
        let Some((input, vt)) = self.paste_target(window) else {
            return;
        };
        match read() {
            ClipboardRead::Text(text) => {
                let paste = terminal_interaction::prepare_paste(&input, vt, &text);
                self.apply_terminal_paste(&input, paste, cx);
            }
            ClipboardRead::Empty => {}
            ClipboardRead::Attachments(Err(error)) => self.attachment_validation_error(error, cx),
            ClipboardRead::Attachments(Ok(captured)) => {
                let Some(destination) = self.attachment_destination(input, window) else {
                    return;
                };
                if !self.attachment_supported(&destination, cx) {
                    return;
                }
                let target = match self.attachment_target(destination) {
                    Ok(target) => target,
                    Err(reason) => {
                        self.notice = Some(format!(
                            "Attachment blocked: {reason}. Nothing uploaded or sent to the runner."
                        ));
                        cx.notify();
                        return;
                    }
                };
                self.validate_attachment(target, window, cx, move || captured.finish());
            }
        }
    }

    pub(super) fn stage_remote_drop(
        &mut self,
        transport: HostTransport,
        drop: file_drop::PendingFileDropDelivery,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(destination) = self.remote_drop_destination(&drop.target, window) else {
            self.notice = Some("Dropped file was not inserted: destination changed.".into());
            cx.notify();
            return false;
        };
        if self.pending_attachment.is_some() || self.pending_paste.is_some() {
            self.notice = Some("Dropped file was not inserted: another paste or attachment is pending.".into());
            cx.notify();
            return false;
        }
        if !self.attachment_supported(&destination, cx) {
            return false;
        }
        let target = Target {
            destination,
            route: AttachmentRoute::RemoteDrop(transport, drop.target),
        };
        self.validate_attachment(target, window, cx, move || {
            let result = ddg_attachment_validate::snapshot_files(&drop.paths);
            // File promises own a temp directory; retain it until the snapshot has finished.
            std::mem::drop(drop.staged_dir);
            result
        })
    }

    fn remote_drop_destination(&self, target: &file_drop::PendingDropTarget, window: &Window) -> Option<PasteDestination> {
        use file_drop::{DropAuthority, FileDropHost};
        if !self.drop_target_is_current(target) {
            return None;
        }
        let DropAuthority::Controlled { pty, epoch, .. } = target.authority else { return None };
        let ConnectionState::Connected { host_id, .. } = &self.machine(&target.host_id)?.conn_state else { return None };
        let tab = self.terminal_tab(&target.host_id, &target.tab_id)?;
        Some(PasteDestination {
            input: target.input()?,
            host_id: host_id.clone(),
            conn_id: target.conn_id,
            pty_id: pty,
            epoch,
            room: target.room_id.clone(),
            focus_seq: 0,
            window_id: window.window_handle().window_id().as_u64(),
            pane_id: tab.surface.id,
        })
    }

    pub(super) fn cancel_attachment_on_focus_change(&mut self) {
        use file_drop::FileDropHost;
        if self.pending_attachment.as_ref().is_some_and(|pending| match &pending.target.route {
            AttachmentRoute::Runner(..) => true,
            AttachmentRoute::RemoteDrop(_, target) => !self.drop_target_is_current(target),
        }) {
            self.cancel_attachment();
        }
    }

    pub(super) fn cancel_remote_drop_attachment(&mut self) {
        if self.pending_attachment.as_ref().is_some_and(|pending| {
            matches!(pending.target.route, AttachmentRoute::RemoteDrop(..))
        }) {
            self.cancel_attachment();
        }
    }

    fn attachment_supported(&mut self, destination: &PasteDestination, cx: &mut Context<Self>) -> bool {
        if self.machine(&destination.input.host).is_some_and(|machine| {
            matches!(&machine.conn_state, ConnectionState::Connected { features, .. }
                if features.iter().any(|f| f == ddg_agents_proto::host::FEATURE_SESSION_ATTACHMENTS_V1))
        }) {
            return true;
        }
        self.notice = Some(stage_notice(AttachmentStageError::Unsupported).into());
        cx.notify();
        false
    }

    fn validate_attachment(
        &mut self,
        target: Target,
        window: &Window,
        cx: &mut Context<Self>,
        snapshot: impl FnOnce() -> Result<Vec<Snapshot>, Error> + Send + 'static,
    ) -> bool {
        let stager = match self.bridge.attachment_stager(&target.destination) {
            Ok(stager) => Arc::new(stager),
            Err(error) => {
                self.notice = Some(stage_notice(error).into());
                cx.notify();
                return false;
            }
        };
        let id = self.bridge.next_req_id("attachment");
        self.pending_paste = None;
        self.terminal_input = None;
        self.pending_attachment = Some(PendingAttachment {
            id: id.clone(),
            target,
            stager,
            phase: Phase::Validating,
        });
        let task = cx.background_executor().spawn(async move { snapshot() });
        cx.spawn_in(window, async move |desktop, cx| {
            let result = task.await;
            let _ = cx.update(|window, app| {
                desktop.update(app, |this, cx| {
                    if this.sync_attachment(window) {
                        cx.notify();
                    }
                    if !this.attachment_current(&id, window) {
                        return;
                    }
                    match result {
                        Ok(items) if !items.is_empty() => {
                            this.pending_attachment.as_mut().unwrap().phase =
                                Phase::Confirm(items)
                        }
                        Ok(_) => this.pending_attachment = None,
                        Err(error) => {
                            this.pending_attachment = None;
                            this.attachment_validation_error(error, cx);
                        }
                    }
                    cx.notify();
                })
            });
        })
        .detach();
        cx.notify();
        true
    }

    fn attachment_validation_error(&mut self, error: Error, cx: &mut Context<Self>) {
        self.notice = Some(format!(
            "Attachment failed validation: {error}. Only PNG, JPEG, and still WebP are supported. Nothing uploaded or sent to the runner."
        ));
        cx.notify();
    }

    fn attachment_observation(&self, window: &Window, route: &AttachmentRoute) -> Option<Target> {
        match route {
            AttachmentRoute::Runner(..) => {
                let (input, _) = self.paste_target(window)?;
                let destination = self.attachment_destination(input, window)?;
                self.attachment_target(destination).ok()
            }
            AttachmentRoute::RemoteDrop(expected, drop) => {
                let destination = self.remote_drop_destination(drop, window)?;
                let transport = &self.machine(&destination.input.host)?.profile.transport;
                (*transport == *expected).then(|| Target { destination, route: route.clone() })
            }
        }
    }

    fn attachment_current(&self, id: &str, window: &Window) -> bool {
        self.pending_attachment.as_ref().is_some_and(|pending| {
            pending.id == id
                && pending.stager.is_current()
                && self.attachment_observation(window, &pending.target.route).as_ref() == Some(&pending.target)
        })
    }

    pub(super) fn sync_attachment(&mut self, window: &Window) -> bool {
        if self.pending_attachment.as_ref().is_some_and(|pending| {
            !matches!(pending.phase, Phase::Cancelling)
                && !self.attachment_current(&pending.id, window)
        }) {
            self.cancel_attachment();
            return true;
        }
        false
    }

    pub(super) fn cancel_attachment(&mut self) {
        let Some(mut pending) = self.pending_attachment.take() else {
            return;
        };
        self.notice = Some(match std::mem::replace(&mut pending.phase, Phase::Cancelling) {
            Phase::Staging(cancel) => {
                let _ = cancel.send(());
                self.pending_attachment = Some(pending);
                "Cancelling attachment staging…"
            }
            Phase::Cancelling => { self.pending_attachment = Some(pending); return; }
            Phase::Delivering { attempted: true } => UNKNOWN,
            Phase::Delivering { attempted: false } => "Attachment delivery cancelled. Managed copies were staged; nothing sent to the runner.",
            _ => "Attachment cancelled. Nothing uploaded or sent to the runner.",
        }.into());
    }

    pub(super) fn attachment_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        let m = key.modifiers;
        let plain = !m.control && !m.platform && !m.shift && !m.alt && !m.function;
        let pending = self.pending_attachment.is_some();
        let action =
            self.attachment_confirmation_keys
                .down(&key.key, event.is_held, plain, pending);
        if self.sync_attachment(window) {
            cx.notify();
        }
        match action {
            KeyAction::Pass => return,
            KeyAction::Attach => self.confirm_attachment(window, cx),
            KeyAction::Cancel => {
                self.cancel_attachment();
                cx.notify();
            }
            KeyAction::Consume => {}
        }
        cx.stop_propagation();
        window.prevent_default();
    }

    fn confirm_attachment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_attachment(window);
        let Some(pending) = self.pending_attachment.as_mut() else {
            cx.notify();
            return;
        };
        if !matches!(pending.phase, Phase::Confirm(_)) {
            return;
        }
        let (cancel, rx) = oneshot::channel();
        let Phase::Confirm(items) = std::mem::replace(&mut pending.phase, Phase::Staging(cancel))
        else {
            unreachable!()
        };
        let id = pending.id.clone();
        let target = pending.target.clone();
        let stager = Arc::clone(&pending.stager);
        let approved = target.destination.manifest(id.clone(), &items);
        let task = self
            .bridge
            .stage_attachment(Arc::clone(&stager), approved.clone(), items, rx);
        cx.spawn_in(window, async move |desktop, cx| {
            let result = task.await.unwrap_or(Err(AttachmentStageError::Unknown));
            let deliver = cx.update(|window, app| desktop.update(app, |this, cx| {
                let current = this.attachment_current(&id, window);
                let Some(pending) = this.pending_attachment.as_mut().filter(|pending| pending.id == id) else { return false; };
                match &result {
                    Ok(batch) if current && matches!(pending.phase, Phase::Staging(_)) => {
                        if matches!(target.route, AttachmentRoute::RemoteDrop(..)) {
                            this.pending_attachment = None;
                            this.deliver_remote_drop(&stager, &target.destination, batch, cx);
                            return false;
                        }
                        pending.phase = Phase::Delivering { attempted: false };
                        cx.notify();
                        return true;
                    }
                    Ok(_) => this.notice = Some("Attachment delivery cancelled. Managed copies were staged; nothing sent to the runner.".into()),
                    Err(error) => this.notice = Some(stage_notice(error.clone()).into()),
                }
                this.pending_attachment = None;
                cx.notify();
                false
            })).ok().and_then(Result::ok).unwrap_or(false);
            if let Ok(batch) = result && deliver {
                let draft = target.draft();
                let mut endpoint = TerminalEndpoint { desktop, window: cx.clone(), target, id, stager };
                let outcome = RunnerAttach::default().deliver(&approved, &batch.begin, &batch.commit, &draft, None, &mut endpoint).await;
                endpoint.update(|this, _, cx| {
                    this.pending_attachment = None;
                    this.notice = Some(delivery_notice(outcome, approved.items.len()));
                    cx.notify();
                });
            }
        }).detach();
        cx.notify();
    }

    fn deliver_remote_drop(
        &mut self,
        stager: &AttachmentStager,
        destination: &PasteDestination,
        batch: &ddg_agents_transport::client::StagedAttachmentBatch,
        cx: &mut Context<Self>,
    ) {
        // AttachmentStager already validated the commit and its exact managed host paths.
        // POSIX shell quoting is not valid for Windows shells.
        let delivered = batch.commit.managed_root_os == ddg_agents_proto::host::ManagedRootOs::Unix
            && {
                let text = batch.commit.items.iter()
                    .map(|item| format!("'{}'", item.host_path.replace('\'', "'\\''")))
                    .collect::<Vec<_>>()
                    .join(" ");
                let text = if self.paste_is_bracketed(Some(&destination.input)) {
                    format!("\x1b[200~{text}\x1b[201~")
                } else {
                    text
                };
                // No await between the fresh destination check above and enqueue.
                self.bridge.attachment_input(stager, destination, destination, text.as_bytes())
            };
        self.notice = Some(if delivered {
            "Dropped image paths sent to the terminal. Nothing submitted."
        } else {
            "Dropped image delivery blocked. Managed copies were staged; nothing sent to the terminal."
        }.into());
        cx.notify();
    }

    pub(super) fn render_pending_attachment(&self, cx: &mut Context<Self>) -> Option<Div> {
        let pending = self.pending_attachment.as_ref()?;
        let banner = div()
            .absolute()
            .left_0()
            .right_0()
            .top_0()
            .occlude()
            .px_1()
            .py_0p5()
            .bg(rgb(0x2d2415));
        let status = match &pending.phase {
            Phase::Validating => "Validating images…",
            Phase::Staging(_) => "Staging managed copies on the approved host…",
            Phase::Cancelling => return Some(banner.child("Cancelling attachment staging…")),
            Phase::Delivering { .. } => {
                "Sending attachment paths to the approved runner. This does not submit your message."
            }
            Phase::Confirm(items) => {
                let target = &pending.target.destination;
                let machine = self.machine(&target.input.host)?;
                let (location, copy) = match &machine.profile.transport {
                    HostTransport::CloudMesh { .. } => ("Cloud", "The remote host receives managed copies."),
                    HostTransport::Local { .. } => {
                        ("Local", "DDG keeps managed copies on this host.")
                    }
                };
                let bytes: usize = items.iter().map(|i| i.metadata().byte_len).sum();
                let types = items
                    .iter()
                    .map(|i| i.metadata().format.extension())
                    .collect::<Vec<_>>()
                    .join(", ");
                let recipient = match pending.target.route {
                    AttachmentRoute::Runner(runner, _) => runner_name(runner),
                    AttachmentRoute::RemoteDrop(..) => "Terminal",
                };
                return Some(banner
                    .child(format!("{location} · Host {} · Session {} · {recipient}", target.host_id, target.input.tab_id))
                    .child(div().child(format!("Attach {} images? {types} · {bytes} bytes. {copy} This does not submit your message.", items.len())))
                    .child(div().flex().gap_2()
                        .child(Self::action_button(cx, "attach-confirm", "Attach (Enter)", Self::confirm_attachment))
                        .child(Self::action_button(cx, "attach-cancel", "Cancel (Esc)", |this, _, cx| { this.cancel_attachment(); cx.notify(); }))));
            }
        };
        Some(banner.child(status).child(Self::action_button(
            cx,
            "attach-cancel",
            "Cancel (Esc)",
            |this, _, cx| {
                this.cancel_attachment();
                cx.notify();
            },
        )))
    }
}

impl Target {
    fn draft(&self) -> Draft {
        let AttachmentRoute::Runner(runner, _) = self.route else {
            unreachable!("only runner attachments have drafts");
        };
        let d = &self.destination;
        Draft {
            connection_id: d.conn_id,
            host_id: d.host_id.clone(),
            session_id: d.input.tab_id.clone(),
            run_generation: d.input.run_generation,
            pty_id: d.pty_id,
            control_epoch: d.epoch,
            window_id: d.window_id,
            pane_id: d.pane_id,
            draft_id: None,
            runner,
            runner_version: None,
        }
    }
}

impl PasteDestination {
    fn manifest(&self, id: String, items: &[Snapshot]) -> AttachmentStageBeginParams {
        let d = self;
        AttachmentStageBeginParams {
            client_request_id: id,
            session_id: d.input.tab_id.clone(),
            run_generation: d.input.run_generation,
            pty_id: d.pty_id,
            control_epoch: d.epoch,
            items: items
                .iter()
                .map(|snapshot| {
                    let meta = snapshot.metadata();
                    AttachmentStageItem {
                        kind: match meta.format {
                            Format::Png => AttachmentFormat::Png,
                            Format::Jpeg => AttachmentFormat::Jpeg,
                            Format::Webp => AttachmentFormat::Webp,
                        },
                        byte_len: meta.byte_len as u64,
                        sha256: meta.sha256.iter().map(|b| format!("{b:02x}")).collect(),
                    }
                })
                .collect(),
        }
    }
}

fn delivery_notice(outcome: DeliveryOutcome, total: usize) -> String {
    match outcome {
        DeliveryOutcome::Blocked => {
            "Attachment delivery blocked. Managed copies were staged; nothing sent to the runner."
                .into()
        }
        DeliveryOutcome::Unknown => UNKNOWN.into(),
        DeliveryOutcome::Confirmed(count) => {
            format!("Attached {count}/{total}. Verify the draft and submit manually.")
        }
    }
}

struct TerminalEndpoint {
    desktop: WeakEntity<Desktop>,
    window: AsyncWindowContext,
    target: Target,
    id: String,
    stager: Arc<AttachmentStager>,
}

impl TerminalEndpoint {
    fn update<T>(
        &self,
        f: impl FnOnce(&mut Desktop, &mut Window, &mut Context<Desktop>) -> T,
    ) -> Option<T> {
        self.window
            .clone()
            .update(|window, app| {
                self.desktop.update(app, |this, cx| {
                    this.pending_attachment
                        .as_ref()
                        .filter(|p| p.id == self.id)?;
                    Some(f(this, window, cx))
                })
            })
            .ok()?
            .ok()?
    }
}

impl DeliveryEndpoint for TerminalEndpoint {
    fn normal_draft(&self) -> Option<Draft> {
        self.update(|this, window, cx| {
            if this.sync_attachment(window) {
                cx.notify();
                return None;
            }
            this.attachment_observation(window, &self.target.route)
                .map(|target| target.draft())
        })
        .flatten()
    }

    fn active_pi(&self) -> Option<Approval> {
        None
    }

    fn frame_gap(&self, duration: Duration) -> impl Future<Output = ()> {
        self.window.background_executor().timer(duration)
    }

    async fn write_frame(&mut self, expected: &Draft, bytes: &[u8]) -> bool {
        self.update(|this, window, cx| {
            if this.sync_attachment(window) {
                cx.notify();
                return false;
            }
            let Some(observed) = this.attachment_observation(window, &self.target.route) else {
                return false;
            };
            if &observed.draft() != expected {
                return false;
            }
            let Some(PendingAttachment {
                phase: Phase::Delivering { attempted },
                ..
            }) = this.pending_attachment.as_mut()
            else {
                return false;
            };
            *attempted = true;
            this.bridge.attachment_input(
                &self.stager,
                &self.target.destination,
                &observed.destination,
                bytes,
            )
        })
        .unwrap_or(false)
    }

    async fn register_pi(
        &mut self,
        _: &Draft,
        _: &Approval,
        _: &AttachmentStageBeginParams,
        _: &str,
    ) -> Option<Ack> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfirmationKeys, KeyAction, Runner, runner};
    use crate::platform_clipboard::{CapturedAttachments, ClipboardRead};
    use crate::tests::headless::{connected_terminals, desktop};
    use gpui::TestAppContext;

    #[gpui::test]
    fn clipboard_gate_and_blocked_routes_never_forward_input(cx: &mut TestAppContext) {
        use crate::{ConnectionState, ControlMode, TabActivity};
        use ddg_agents_proto::host::FEATURE_SESSION_ATTACHMENTS_V1;
        use ddg_agents_proto::terminal::ForegroundHint;
        let (view, cx) = desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                connected_terminals(d);
                d.focus_ctl.window_active = true;
                d.focus.focus(window);
                let forbidden = || panic!("ungated clipboard read");
                d.paste_clipboard(window, cx, forbidden);
                let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                tab.mode = ControlMode::Control;
                tab.control.conn_id = Some(1);
                d.paste_clipboard(window, cx, forbidden); // No epoch.
                d.room_mut()
                    .unwrap()
                    .focused_tab_mut()
                    .unwrap()
                    .control
                    .epoch = 1;
                d.focus_ctl.window_active = false;
                d.paste_clipboard(window, cx, forbidden);
                d.focus_ctl.window_active = true;
                assert!(d.open_find(window, cx));
                d.paste_clipboard(window, cx, forbidden);
                d.close_find(window);
                d.open_launcher();
                d.paste_clipboard(window, cx, forbidden);
                d.open_launcher();
                let other = cx.focus_handle();
                other.focus(window);
                d.paste_clipboard(window, cx, forbidden);
                d.focus.focus(window);
                let fixture =
                    || ClipboardRead::Attachments(Ok(CapturedAttachments::fixture(Vec::new())));
                d.test_input_sink = Some(Box::new(|_, _, _| panic!("attachment sent PTY bytes")));
                d.paste_clipboard(window, cx, fixture);
                assert!(
                    d.notice
                        .as_deref()
                        .unwrap()
                        .contains("Host update required")
                );
                let ConnectionState::Connected { features, .. } = &mut d.machines[0].conn_state
                else {
                    unreachable!()
                };
                features.push(FEATURE_SESSION_ATTACHMENTS_V1.into());
                for (profile, comm, offset, reason) in [
                    (
                        "pi",
                        "pi",
                        0,
                        "Pi attachment extension host channel is not provisioned yet",
                    ),
                    (
                        "antigravity",
                        "agy",
                        0,
                        "Antigravity attachment is pending verification",
                    ),
                    ("codex", "bash", 0, "No eligible foreground runner"),
                    ("codex", "codex", 1, "No eligible foreground runner"),
                    ("codex", "codex", 0, "No eligible foreground runner"), // VT not bracketed.
                ] {
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.agent_profile = Some(profile.into());
                    tab.activity = Some(TabActivity {
                        tab_id: tab.id.clone(),
                        run_generation: tab.run_generation + offset,
                        foreground: Some(ForegroundHint {
                            pid: 3,
                            comm: comm.into(),
                            script_hint: None,
                        }),
                        agent_status: None,
                        activity_seq: 1,
                        seen_seq: 0,
                    });
                    d.paste_clipboard(window, cx, fixture);
                    assert!(d.notice.as_deref().unwrap().contains(reason));
                    assert!(d.pending_attachment.is_none() && d.pending_paste.is_none());
                }
                d.paste_clipboard(window, cx, || {
                    ClipboardRead::Attachments(Err(ddg_attachment_validate::Error::InvalidImage))
                });
                assert!(d.notice.as_deref().unwrap().contains("failed validation"));
            })
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn consent_cancel_and_delivery_use_the_pinned_connection(cx: &mut TestAppContext) {
        use crate::{
            ConnectionState, ControlMode, HostBridge, HostProfile, HostTransport, TabActivity,
        };
        use ddg_agents_proto::{
            frame::{FrameKind, HEADER_LEN, decode_header, encode_frame},
            host::FEATURE_SESSION_ATTACHMENTS_V1,
            rpc::{Request, Response},
            terminal::{ForegroundHint, PROTOCOL_VERSION},
        };
        use serde_json::{Value, json};
        use std::{
            io::{BufRead, BufReader, Read, Write},
            time::{Duration, Instant},
        };

        let executor = cx.executor();
        let (view, cx) = desktop(cx);
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("h");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let profile = HostProfile {
            transport: HostTransport::Local {
                sock_path: Some(socket.to_str().unwrap().into()),
            },
            ..HostProfile::local_default()
        };
        let (mut bridge, session) = cx.update(|_, app| {
            (
                HostBridge::new(&[profile]),
                view.read(app)
                    .room()
                    .unwrap()
                    .focused_tab()
                    .unwrap()
                    .id
                    .clone(),
            )
        });
        // Keep this inbox separate from headless catalog fixtures; the real bridge registers the tab stream.
        let mut inbox = bridge.take_inbox();
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut peer = BufReader::new(peer);
        let mut line = String::new();
        peer.read_line(&mut line).unwrap();
        let hello: Request = serde_json::from_str(&line).unwrap();
        writeln!(
            peer.get_mut(),
            "{}",
            serde_json::to_string(&Response::ok(
                hello.id,
                json!({
                    "protocol_version": PROTOCOL_VERSION, "host_id": "fixture", "conn_id": 7,
                    "boot_generation": 1, "features": [FEATURE_SESSION_ATTACHMENTS_V1]
                })
            ))
            .unwrap()
        )
        .unwrap();
        fn packet(
            peer: &mut BufReader<std::os::unix::net::UnixStream>,
        ) -> (u32, FrameKind, Vec<u8>) {
            let mut header = [0; HEADER_LEN];
            peer.read_exact(&mut header).unwrap();
            let (channel, kind, len) = decode_header(&header).unwrap();
            let mut data = vec![0; len];
            peer.read_exact(&mut data).unwrap();
            (channel, kind, data)
        }
        fn req(peer: &mut BufReader<std::os::unix::net::UnixStream>, method: &str) -> Request {
            let (channel, kind, data) = packet(peer);
            assert_eq!((channel, kind), (0, FrameKind::Data));
            let request: Request = serde_json::from_slice(&data).unwrap();
            assert_eq!(request.method, method);
            request
        }
        fn reply(peer: &mut BufReader<std::os::unix::net::UnixStream>, req: Request, value: Value) {
            let value = serde_json::to_vec(&Response::ok(req.id, value)).unwrap();
            peer.get_mut()
                .write_all(&encode_frame(0, FrameKind::Data, &value).unwrap())
                .unwrap();
        }
        let subscribe = req(&mut peer, "host.catalog_subscribe");
        reply(
            &mut peer,
            subscribe,
            json!({"seq": 1, "catalog": ddg_agents_proto::host::Catalog::empty("fixture"), "channel": 2}),
        );
        bridge.attach_tab(
            "local",
            Some(7),
            "fixture-room".into(),
            session.clone(),
            1,
            (80, 24),
            true,
            false,
        );
        let attach = req(&mut peer, "host.tab_attach");
        reply(
            &mut peer,
            attach,
            json!({"channel": 11, "run_generation": 1, "mode": "control", "control_epoch": 4,
            "cols": 80, "rows": 24, "runtime": crate::TabRuntimeState::Running { pty_id: 9, pid: 7 }}),
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(Instant::now() < deadline, "mock tab attach not registered");
            if let Some(queued) = inbox.try_recv() {
                if let crate::BridgeMessage::Host(_, _, crate::BridgeEvent::TabAttached { .. }) =
                    queued.message
                {
                    break;
                }
            } else {
                std::thread::yield_now();
            }
        }
        cx.update(|window, app| {
            view.update(app, |d, _| {
                connected_terminals(d);
                d.bridge = bridge;
                d.focus_ctl.window_active = true;
                d.focus.focus(window);
                d.focus_ctl.startup_focus = false;
                d.machines[0].conn_state = ConnectionState::Connected {
                    host_id: "fixture".into(),
                    conn_id: 7,
                    features: vec![FEATURE_SESSION_ATTACHMENTS_V1.into()],
                };
                let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                tab.mode = ControlMode::Control;
                tab.control.conn_id = Some(7);
                tab.control.epoch = 4;
                tab.runtime = crate::TabRuntimeState::Running { pty_id: 9, pid: 7 };
                tab.agent_profile = Some("claude-code".into());
                tab.activity = Some(TabActivity {
                    tab_id: session.clone(),
                    run_generation: tab.run_generation,
                    agent_status: None,
                    foreground: Some(ForegroundHint {
                        pid: 7,
                        comm: "claude".into(),
                        script_hint: None,
                    }),
                    activity_seq: 1,
                    seen_seq: 0,
                });
                tab.vt.as_mut().unwrap().write(b"\x1b[?2004h");
            })
        });
        let mut data = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut data, image::ImageFormat::Png)
            .unwrap();
        let data = data.into_inner();
        let paste = |d: &mut crate::Desktop,
                     window: &gpui::Window,
                     cx: &mut gpui::Context<crate::Desktop>| {
            d.paste_clipboard(window, cx, || {
                ClipboardRead::Attachments(Ok(CapturedAttachments::fixture(data.clone())))
            });
        };
        let quiet = |peer: &mut BufReader<std::os::unix::net::UnixStream>| {
            peer.get_ref().set_nonblocking(true).unwrap();
            loop {
                match peer.fill_buf() {
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Ok(bytes) if !bytes.is_empty() => assert_eq!(packet(peer).1, FrameKind::Resize),
                    other => panic!("unexpected socket result: {other:?}"),
                }
            }
            peer.get_ref().set_nonblocking(false).unwrap();
        };
        cx.update(|window, app| view.update(app, |d, cx| paste(d, window, cx)));
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert!(matches!(
                d.pending_attachment.as_ref().unwrap().phase,
                super::Phase::Confirm(_)
            ));
            assert!(d.pending_paste.is_none());
        });
        cx.update(|window, app| view.update(app, |d, cx| {
            assert!(!d.handle_file_drop(&session, &["/tmp/other.png".into()], window, cx));
            assert!(matches!(d.pending_attachment.as_ref().unwrap().phase, super::Phase::Confirm(_)));
        }));
        quiet(&mut peer);
        // Move off the tab, then immediately return before any async handler can run.
        cx.update(|window, app| {
            view.update(app, |d, _| {
                let alternate = d
                    .room()
                    .unwrap()
                    .tabs
                    .iter()
                    .find(|tab| tab.id != session)
                    .unwrap()
                    .id
                    .clone();
                assert!(d.focus_pane(&alternate, window));
                assert!(d.focus_pane(&session, window));
                assert!(d.pending_attachment.is_none());
            })
        });
        quiet(&mut peer);
        cx.update(|window, app| view.update(app, |d, cx| paste(d, window, cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        let begin = req(&mut peer, "host.attachment_stage_begin");
        let approved: ddg_agents_proto::host::AttachmentStageBeginParams =
            serde_json::from_value(begin.params.clone()).unwrap();
        assert_eq!(
            (approved.session_id.as_str(), approved.control_epoch),
            (session.as_str(), 4)
        );
        let upload_id = format!("upl_{}", "0".repeat(32));
        let prefix = format!("/tmp/fixtures/live/{session}/g{}/", approved.run_generation);
        let accepted = json!({"upload_id": upload_id, "chunk_max_bytes": 262144, "managed_root_os": "unix", "managed_live_prefix": prefix});
        // Cancel while begin is in flight. The owner waits for the upload ID, then aborts.
        cx.simulate_keystrokes("escape");
        reply(&mut peer, begin, accepted.clone());
        let abort = req(&mut peer, "host.attachment_stage_abort");
        assert_eq!(abort.params["upload_id"], upload_id);
        reply(&mut peer, abort, json!({"aborted": true}));
        fn until(mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !ready() {
                assert!(Instant::now() < deadline, "attachment callback stalled");
                std::thread::yield_now();
            }
        }
        until(|| {
            cx.run_until_parked();
            cx.update(|_, app| view.read(app).pending_attachment.is_none())
        });
        quiet(&mut peer);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let dropped = temp.path().canonicalize().unwrap().join("local image.png");
        std::fs::write(&dropped, &data).unwrap();
        for (runner, count, outcome) in [
            ("claude", 1, "delivered"),
            ("codex", 2, "lose foreground between frames"),
            ("codex", 1, "cancel at commit"),
            ("bash", 1, "delivered"),
            ("bash", 1, "invalid commit"),
            ("bash", 1, "cancel at commit"),
        ] {
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.agent_profile = Some(
                        if runner == "claude" {
                            "claude-code"
                        } else {
                            runner
                        }
                        .into(),
                    );
                    tab.activity
                        .as_mut()
                        .unwrap()
                        .foreground
                        .as_mut()
                        .unwrap()
                        .comm = runner.into();
                    if runner == "bash" {
                        tab.agent_profile = None;
                        tab.vt.as_mut().unwrap().write(b"\x1b[?2004l");
                        // The mock socket stands in for an already connected remote host.
                        d.machines[0].profile.transport = HostTransport::CloudMesh {
                            cloud_origin: "https://fixture.invalid".into(),
                            organization_id: "fixture-org".into(),
                            machine_id: "fixture-machine".into(),
                        };
                        d.paste_clipboard(window, cx, || {
                            ClipboardRead::Attachments(Ok(CapturedAttachments::fixture(data.clone())))
                        });
                        assert!(d.pending_attachment.is_none());
                        assert!(d.notice.as_deref().unwrap().contains("No eligible foreground runner"));
                        assert!(d.handle_file_drop(&session, std::slice::from_ref(&dropped), window, cx));
                    } else {
                        d.paste_clipboard(window, cx, || {
                            ClipboardRead::Attachments(Ok(if count == 2 {
                                CapturedAttachments::file_fixture(&temp, &data)
                            } else {
                                CapturedAttachments::fixture(data.clone())
                            }))
                        });
                    }
                })
            });
            cx.run_until_parked();
            assert!(cx.update(|_, app| matches!(
                view.read(app).pending_attachment.as_ref().map(|p| &p.phase),
                Some(super::Phase::Confirm(_))
            )));
            quiet(&mut peer);
            cx.simulate_keystrokes("enter");
            let begin = req(&mut peer, "host.attachment_stage_begin");
            let approved: ddg_agents_proto::host::AttachmentStageBeginParams =
                serde_json::from_value(begin.params.clone()).unwrap();
            assert_eq!(approved.items.len(), count);
            let prefix = if runner == "bash" {
                format!("/tmp/has 'quotes' and spaces/live/{session}/g1/")
            } else {
                prefix.clone()
            };
            let mut begin_result = accepted.clone();
            begin_result["managed_live_prefix"] = json!(prefix);
            reply(&mut peer, begin, begin_result);
            for i in 0..count {
                let chunk = req(&mut peer, "host.attachment_stage_chunk");
                assert_eq!(chunk.params["item_index"], i);
                reply(&mut peer, chunk, json!({"next_offset": data.len()}));
            }
            let commit = req(&mut peer, "host.attachment_stage_commit");
            let batch = format!("bat_{}", "1".repeat(32));
            let path = |i| format!("{prefix}{batch}/{:02}.png", i + 1);
            let mut committed = json!({ "client_request_id": approved.client_request_id, "staged_batch_id": batch,
                "session_id": session, "run_generation": approved.run_generation, "pty_id": 9, "control_epoch": 4,
                "managed_root_os": "unix", "items": (0..count).map(|i| json!({"index": i, "kind": "png",
                    "byte_len": data.len(), "sha256": approved.items[i].sha256, "host_path": path(i)})).collect::<Vec<_>>()});
            if outcome == "cancel at commit" {
                cx.simulate_keystrokes("escape");
                until(|| {
                    cx.run_until_parked();
                    cx.update(|_, app| view.read(app).pending_attachment.is_none())
                });
                reply(&mut peer, commit, committed);
                assert!(cx.update(|_, app| {
                    view.read(app)
                        .notice
                        .as_deref()
                        .unwrap()
                        .contains("may have saved")
                }));
            } else if outcome == "invalid commit" {
                committed["items"][0]["host_path"] = json!(dropped);
                reply(&mut peer, commit, committed);
                until(|| {
                    cx.run_until_parked();
                    cx.update(|_, app| view.read(app).pending_attachment.is_none())
                });
                assert!(cx.update(|_, app| view.read(app).notice.as_deref().unwrap().contains("may have saved")));
            } else {
                reply(&mut peer, commit, committed);
                until(|| {
                    cx.run_until_parked();
                    !cx.update(|_, app| {
                        view.read(app)
                            .pending_attachment
                            .as_ref()
                            .is_some_and(|p| matches!(p.phase, super::Phase::Staging(_)))
                    })
                });
                let expected = if runner == "bash" {
                    format!("'/tmp/has '\\''quotes'\\'' and spaces/live/{session}/g1/{batch}/01.png'")
                } else {
                    format!("\x1b[200~{}\x1b[201~", path(0))
                };
                // Drop focus may enqueue a harmless resize before the single data frame.
                loop {
                    let frame = packet(&mut peer);
                    if frame.1 != FrameKind::Resize {
                        assert_eq!(frame, (11, FrameKind::Data, expected.into_bytes()));
                        break;
                    }
                }
                if count == 2 {
                    cx.update(|window, app| {
                        view.update(app, |d, cx| {
                            let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                            tab.activity
                                .as_mut()
                                .unwrap()
                                .foreground
                                .as_mut()
                                .unwrap()
                                .comm = "bash".into();
                            assert!(d.sync_attachment(window));
                            d.room_mut()
                                .unwrap()
                                .focused_tab_mut()
                                .unwrap()
                                .activity
                                .as_mut()
                                .unwrap()
                                .foreground
                                .as_mut()
                                .unwrap()
                                .comm = runner.into();
                            cx.notify();
                        })
                    });
                    executor.advance_clock(Duration::from_millis(201));
                    cx.run_until_parked();
                }
                assert!(cx.update(|_, app| {
                    view.read(app)
                        .notice
                        .as_deref()
                        .unwrap()
                        .contains(if runner == "bash" { "Nothing submitted" } else { "[Image #N]" })
                }));
            }
            quiet(&mut peer);
        }
        let unsupported = dropped.with_extension("txt");
        std::fs::write(&unsupported, &data).unwrap();
        cx.update(|window, app| view.update(app, |d, cx| {
            assert!(d.handle_file_drop(&session, &[unsupported], window, cx));
        }));
        cx.run_until_parked();
        assert!(cx.update(|_, app| {
            let d = view.read(app);
            d.pending_attachment.is_none() && d.notice.as_deref().unwrap().contains("failed validation")
        }));
        quiet(&mut peer);
    }

    #[test]
    fn outcome_copy_never_claims_pty_success() {
        use super::{AttachmentStageError, DeliveryOutcome, delivery_notice, stage_notice};
        let unknown = delivery_notice(DeliveryOutcome::Unknown, 3);
        assert!(
            unknown.contains("unknown")
                && unknown.contains("[Image #N]")
                && unknown.contains("manually")
        );
        assert!(delivery_notice(DeliveryOutcome::Blocked, 3).contains("nothing sent"));
        assert!(stage_notice(AttachmentStageError::Unknown).contains("may have saved"));
        assert!(stage_notice(AttachmentStageError::Cancelled).contains("cancelled"));
    }

    #[test]
    fn held_enter_is_never_an_approval_or_replayed_after_cancel() {
        let mut guard = ConfirmationKeys::default();
        assert_eq!(guard.down("enter", true, true, true), KeyAction::Consume);
        assert_eq!(guard.down("enter", true, true, false), KeyAction::Consume);
        guard.up("enter");
        assert_eq!(guard.down("enter", false, false, false), KeyAction::Pass);
        assert_eq!(guard.down("enter", false, true, true), KeyAction::Attach);
        assert_eq!(guard.down("escape", false, true, true), KeyAction::Cancel);
        assert_eq!(guard.down("enter", true, true, false), KeyAction::Consume);
    }

    #[test]
    fn foreground_must_agree_with_the_profile() {
        let mut fg = ddg_agents_proto::terminal::ForegroundHint {
            pid: 7,
            comm: "codex".into(),
            script_hint: None,
        };
        assert_eq!(runner(Some("codex"), Some(&fg)), Some(Runner::Codex));
        assert_eq!(runner(Some("claude"), Some(&fg)), None);
        assert_eq!(runner(Some("codex"), None), None);
        fg.comm = "bash".into();
        fg.script_hint = Some("codex".into());
        assert_eq!(runner(Some("codex"), Some(&fg)), None);
    }
}
