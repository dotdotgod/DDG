//! Delivery after host commit. No transport is enabled by this module alone.

use std::{collections::HashSet, future::Future, time::Duration};

use ddg_agents_proto::host::{
    AttachmentStageBeginParams, AttachmentStageBeginResult, AttachmentStageCommitResult,
    ManagedRootOs, is_attachment_staged_batch_id,
};
use serde::Deserialize;

const FRAME_GAP: Duration = Duration::from_millis(200);
// Same reply budget as the host RPC client. Timeout is never permission to retry.
const ACK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Runner {
    Claude,
    Codex,
    Pi,
    Agy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Approval {
    pub provenance: String,
    pub sha256: String,
    pub host_id: String,
    pub runner_id: String,
    pub runner_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Draft {
    pub connection_id: u64,
    pub host_id: String,
    pub session_id: String,
    pub run_generation: u64,
    pub pty_id: u32,
    pub control_epoch: u64,
    pub window_id: u64,
    pub pane_id: u64,
    /// Authority-provided prompt identity; changes on submit, runner or mode replacement.
    pub draft_id: Option<String>,
    pub runner: Runner,
    pub runner_version: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeliveryOutcome {
    Blocked,
    Unknown,
    Confirmed(usize),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ack {
    pub session_id: String,
    pub run_generation: u64,
    pub pty_id: u32,
    pub staged_batch_id: String,
    pub client_request_id: String,
    pub expected_runner_id: String,
    pub confirmed_count: usize,
}

/// Integration edge. Never infer draft ID, version, or an ACK from process names,
/// VT modes, screen text, PTY echoes or inbox tuples. Never reroute on reconnect.
pub(crate) trait DeliveryEndpoint {
    /// For PTY paths: current focused controller, matching terminal foreground/profile and
    /// bracketed paste. Pi additionally requires authenticated normal-draft identity.
    fn normal_draft(&self) -> Option<Draft>;
    /// Actual installed+active endpoint identity from the authenticated provisioner, not greetings.
    fn active_pi(&self) -> Option<Approval>;
    fn frame_gap(&self, duration: Duration) -> impl Future<Output = ()> {
        tokio::time::sleep(duration)
    }
    fn write_frame(&mut self, expected: &Draft, frame: &[u8]) -> impl Future<Output = bool>;
    /// Requests resolve the committed batch on the target host. Return Some only for the
    /// authenticated response on this exact private request/channel; unsolicited/stale/spoofed
    /// replies do not qualify. Missing endpoint must be reported by active_pi before dispatch.
    fn register_pi(
        &mut self,
        expected: &Draft,
        approval: &Approval,
        approved: &AttachmentStageBeginParams,
        staged_batch_id: &str,
    ) -> impl Future<Output = Option<Ack>>;
}

/// Retain across attempts (including uncertain delivery) for the active approved generation.
#[derive(Default)]
pub(crate) struct RunnerAttach {
    batches: HashSet<String>,
    requests: HashSet<String>,
}

fn version(value: &str) -> Option<(u32, u32, u32)> {
    let mut iter = value.split('.').map(|p| {
        (!p.is_empty()
            && p.bytes().all(|b| b.is_ascii_digit())
            && (p.len() == 1 || !p.starts_with('0')))
        .then(|| p.parse::<u32>().ok())
        .flatten()
    });
    let parsed = (iter.next()??, iter.next()??, iter.next()??);
    iter.next().is_none().then_some(parsed)
}

fn approved_pi(approval: &Approval, draft: &Draft) -> bool {
    approval.runner_id == "pi"
        && Some(approval.runner_version.as_str()) == draft.runner_version.as_deref()
        && approval.host_id == draft.host_id
        && [&approval.provenance, &approval.host_id]
            .into_iter()
            .all(|s| {
                !s.is_empty()
                    && !s
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '*' | '?'))
            })
        && approval.sha256.len() == 64
        && approval
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_commit(
    approved: &AttachmentStageBeginParams,
    begin: &AttachmentStageBeginResult,
    commit: &AttachmentStageCommitResult,
) -> bool {
    if approved.validate().is_err()
        || approved.client_request_id.is_empty()
        || commit.client_request_id != approved.client_request_id
        || commit.session_id != approved.session_id
        || commit.run_generation != approved.run_generation
        || commit.pty_id != approved.pty_id
        || commit.control_epoch != approved.control_epoch
        || commit.managed_root_os != begin.managed_root_os
        || !is_attachment_staged_batch_id(&commit.staged_batch_id)
        || commit.items.len() != approved.items.len()
    {
        return false;
    }
    let prefix = &begin.managed_live_prefix;
    let (dir, sep) = match (begin.managed_root_os, prefix.as_bytes()) {
        (ManagedRootOs::Unix, [b'/', ..]) => (&prefix[1..], '/'),
        (ManagedRootOs::Windows, [drive, b':', b'\\', ..]) if drive.is_ascii_alphabetic() => {
            (&prefix[3..], '\\')
        }
        _ => return false,
    };
    let Some(root) = dir.strip_suffix(&format!(
        "{sep}live{sep}{}{sep}g{}{sep}",
        approved.session_id, approved.run_generation
    )) else {
        return false;
    };
    if !root.split(sep).all(|c| {
        !matches!(c, "" | "." | "..")
            && !c.chars().any(char::is_control)
            && (sep == '/' || valid_windows_component(c))
    }) {
        return false;
    }
    commit
        .items
        .iter()
        .zip(&approved.items)
        .enumerate()
        .all(|(i, (got, want))| {
            got.index == i
                && got.kind == want.kind
                && got.byte_len == want.byte_len
                && got.sha256 == want.sha256
                && got.host_path
                    == format!(
                        "{prefix}{}{sep}{:02}.{}",
                        commit.staged_batch_id,
                        i + 1,
                        want.kind.extension()
                    )
        })
}

fn valid_windows_component(c: &str) -> bool {
    if c.contains(['/', ':', '<', '>', '"', '|', '?', '*']) || c.ends_with([' ', '.']) {
        return false;
    }
    let stem = c
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(p).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

// FZ verified unquoted tokens only. Don't guess a quoting/escaping grammar for TUI parsers.
fn path_frames(commit: &AttachmentStageCommitResult, runner: Runner) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    for item in &commit.items {
        let path = &item.host_path;
        let (tail, sep) = match commit.managed_root_os {
            ManagedRootOs::Unix => (path.as_str(), b'/'),
            ManagedRootOs::Windows => (&path[2..], b'\\'),
        };
        if !tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == sep || b"-_.".contains(&b))
        {
            return None;
        }
        paths.push(path.as_str());
    }
    let frame = |text: &str| format!("\x1b[200~{text}\x1b[201~");
    Some(if runner == Runner::Claude {
        vec![frame(&paths.join(" "))]
    } else {
        paths.into_iter().map(frame).collect()
    })
}

impl RunnerAttach {
    fn reserve(&mut self, commit: &AttachmentStageCommitResult) -> bool {
        if self.batches.contains(&commit.staged_batch_id)
            || self.requests.contains(&commit.client_request_id)
        {
            return false;
        }
        self.batches.insert(commit.staged_batch_id.clone());
        self.requests.insert(commit.client_request_id.clone());
        true
    }

    /// `begin` must be the authenticated begin response retained from this staging attempt.
    /// `approval` is the user's exact saved install approval, independently checked against active_pi.
    pub(crate) async fn deliver(
        &mut self,
        approved: &AttachmentStageBeginParams,
        begin: &AttachmentStageBeginResult,
        commit: &AttachmentStageCommitResult,
        draft: &Draft,
        approval: Option<&Approval>,
        endpoint: &mut impl DeliveryEndpoint,
    ) -> DeliveryOutcome {
        use DeliveryOutcome::*;
        if !valid_commit(approved, begin, commit)
            || draft.session_id != approved.session_id
            || draft.run_generation != approved.run_generation
            || draft.pty_id != approved.pty_id
            || draft.control_epoch != approved.control_epoch
            || draft.draft_id.as_ref().is_some_and(String::is_empty)
            || draft.host_id.is_empty()
            || endpoint.normal_draft().as_ref() != Some(draft)
        {
            return Blocked;
        }
        let version = draft.runner_version.as_deref().map(version);
        let supported = match draft.runner {
            Runner::Claude => version.is_none_or(|v| v.is_some_and(|v| v >= (2, 1, 333))),
            Runner::Codex => version.is_none_or(|v| v.is_some_and(|v| v >= (0, 172, 0))),
            Runner::Pi => version.flatten().is_some_and(|v| v >= (1, 8, 0))
                && draft.draft_id.is_some(),
            Runner::Agy => false, // NOT RUN candidate, not a dispatchable adapter.
        };
        if !supported {
            return Blocked;
        }
        match draft.runner {
            Runner::Claude | Runner::Codex => {
                let Some(frames) = path_frames(commit, draft.runner) else {
                    return Blocked;
                };
                for (i, frame) in frames.iter().enumerate() {
                    if i > 0 {
                        endpoint.frame_gap(FRAME_GAP).await;
                    }
                    if endpoint.normal_draft().as_ref() != Some(draft) {
                        return if i == 0 { Blocked } else { Unknown };
                    }
                    if i == 0 && !self.reserve(commit) {
                        return Blocked;
                    }
                    if !endpoint.write_frame(draft, frame.as_bytes()).await {
                        break;
                    }
                }
                Unknown
            }
            Runner::Pi => {
                let Some(approval) = approval.filter(|a| approved_pi(a, draft)) else {
                    return Blocked;
                };
                if endpoint.active_pi().as_ref() != Some(approval)
                    || endpoint.normal_draft().as_ref() != Some(draft)
                    || !self.reserve(commit)
                {
                    return Blocked;
                }
                match tokio::time::timeout(
                    ACK_TIMEOUT,
                    endpoint.register_pi(draft, approval, approved, &commit.staged_batch_id),
                )
                .await
                {
                    Ok(Some(ack))
                        if ack.session_id == commit.session_id
                            && ack.run_generation == commit.run_generation
                            && ack.pty_id == commit.pty_id
                            && ack.staged_batch_id == commit.staged_batch_id
                            && ack.client_request_id == commit.client_request_id
                            && ack.expected_runner_id == approval.runner_id
                            && (1..=commit.items.len()).contains(&ack.confirmed_count)
                            && endpoint.active_pi().as_ref() == Some(approval)
                            && endpoint.normal_draft().as_ref() == Some(draft) =>
                    {
                        Confirmed(ack.confirmed_count)
                    }
                    _ => Unknown,
                }
            }
            Runner::Agy => Blocked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddg_agents_proto::host::{AttachmentFormat, AttachmentStageItem, AttachmentStagedItem};
    use std::time::Instant;

    const SESSION: &str = "ses_00000000000000000000000001";

    #[derive(Default)]
    struct Mock {
        draft: Option<Draft>,
        frames: Vec<(Instant, Vec<u8>)>,
        stop_after_first: bool,
        reject_write: bool,
        approval: Option<Approval>,
        ack: Option<Ack>,
        pi_calls: usize,
        stale_ack: bool,
        no_reply: bool,
    }

    impl DeliveryEndpoint for Mock {
        fn normal_draft(&self) -> Option<Draft> {
            self.draft.clone()
        }
        fn active_pi(&self) -> Option<Approval> {
            self.approval.clone()
        }
        async fn write_frame(&mut self, target: &Draft, frame: &[u8]) -> bool {
            assert_eq!(self.draft.as_ref(), Some(target));
            self.frames.push((Instant::now(), frame.to_vec()));
            if self.stop_after_first {
                self.draft = None;
            }
            !self.reject_write
        }
        async fn register_pi(
            &mut self,
            _: &Draft,
            _: &Approval,
            _: &AttachmentStageBeginParams,
            _: &str,
        ) -> Option<Ack> {
            self.pi_calls += 1;
            if self.no_reply {
                std::future::pending::<()>().await;
            }
            if self.stale_ack {
                self.draft = None;
            }
            self.ack.take()
        }
    }

    struct Fixture {
        approved: AttachmentStageBeginParams,
        begin: AttachmentStageBeginResult,
        commit: AttachmentStageCommitResult,
        draft: Draft,
        approval: Approval,
        mock: Mock,
        delivery: RunnerAttach,
    }

    impl Fixture {
        fn new(runner: Runner, os: ManagedRootOs) -> Self {
            let draft = Draft {
                connection_id: 1,
                host_id: "host-one".into(),
                session_id: SESSION.into(),
                run_generation: 1,
                pty_id: 17,
                control_epoch: 3,
                window_id: 4,
                pane_id: 5,
                draft_id: Some("prompt-1".into()),
                runner,
                runner_version: Some(match runner {
                    Runner::Claude => "2.1.333",
                    Runner::Codex => "0.172.0",
                    Runner::Pi => "1.8.0",
                    Runner::Agy => "1.5.23",
                }
                .into()),
            };
            let approved = AttachmentStageBeginParams {
                client_request_id: "req-one".into(),
                session_id: draft.session_id.clone(),
                run_generation: 1,
                pty_id: 17,
                control_epoch: 3,
                items: [AttachmentFormat::Png, AttachmentFormat::Webp]
                    .into_iter()
                    .enumerate()
                    .map(|(i, kind)| AttachmentStageItem {
                        kind,
                        byte_len: (i + 1) as u64,
                        sha256: i.to_string().repeat(64),
                    })
                    .collect(),
            };
            let begin = AttachmentStageBeginResult {
                upload_id: format!("upl_{}", "1".repeat(32)),
                chunk_max_bytes: 262144,
                managed_root_os: os,
                managed_live_prefix: match os {
                    ManagedRootOs::Unix => format!("/tmp/attachments/live/{SESSION}/g1/"),
                    ManagedRootOs::Windows => format!(r"C:\DDG\attachments\live\{SESSION}\g1\"),
                },
            };
            let commit = AttachmentStageCommitResult {
                client_request_id: approved.client_request_id.clone(),
                staged_batch_id: format!("bat_{}", "a".repeat(32)),
                session_id: approved.session_id.clone(),
                run_generation: 1,
                pty_id: 17,
                control_epoch: 3,
                managed_root_os: os,
                items: vec![],
            };
            let approval = Approval {
                provenance: "release:ddg/v0.1.0".into(),
                sha256: "1".repeat(64),
                host_id: draft.host_id.clone(),
                runner_id: "pi".into(),
                runner_version: draft.runner_version.clone().unwrap(),
            };
            let mock = Mock {
                draft: Some(draft.clone()),
                approval: (runner == Runner::Pi).then(|| approval.clone()),
                ..Default::default()
            };
            let mut f = Self {
                approved,
                begin,
                commit,
                draft,
                approval,
                mock,
                delivery: RunnerAttach::default(),
            };
            f.bind_paths();
            f
        }

        fn bind_paths(&mut self) {
            let sep = if self.commit.managed_root_os == ManagedRootOs::Unix {
                '/'
            } else {
                '\\'
            };
            self.commit.items = self
                .approved
                .items
                .iter()
                .enumerate()
                .map(|(i, item)| AttachmentStagedItem {
                    index: i,
                    kind: item.kind,
                    byte_len: item.byte_len,
                    sha256: item.sha256.clone(),
                    host_path: format!(
                        "{}{}{sep}{:02}.{}",
                        self.begin.managed_live_prefix,
                        self.commit.staged_batch_id,
                        i + 1,
                        item.kind.extension()
                    ),
                })
                .collect();
        }

        fn ack(&self) -> Ack {
            Ack {
                session_id: self.commit.session_id.clone(),
                run_generation: self.commit.run_generation,
                pty_id: self.commit.pty_id,
                staged_batch_id: self.commit.staged_batch_id.clone(),
                client_request_id: self.commit.client_request_id.clone(),
                expected_runner_id: "pi".into(),
                confirmed_count: 2,
            }
        }

        async fn deliver(&mut self) -> DeliveryOutcome {
            self.delivery
                .deliver(
                    &self.approved,
                    &self.begin,
                    &self.commit,
                    &self.draft,
                    Some(&self.approval),
                    &mut self.mock,
                )
                .await
        }

        async fn blocked(&mut self) {
            assert_eq!(self.deliver().await, DeliveryOutcome::Blocked);
            assert!(self.mock.frames.is_empty());
            assert_eq!(self.mock.pi_calls, 0);
        }
    }

    #[tokio::test]
    async fn exact_path_manifest_and_correlation_or_zero_writes() {
        let edits: &[fn(&mut Fixture)] = &[
            |f| f.commit.client_request_id.push('2'),
            |f| f.commit.session_id.push('2'),
            |f| f.commit.pty_id += 1,
            |f| f.commit.run_generation += 1,
            |f| f.commit.control_epoch += 1,
            |f| f.commit.managed_root_os = ManagedRootOs::Windows,
            |f| f.commit.staged_batch_id.push('/'),
            |f| {
                f.commit.items.pop();
            },
            |f| f.commit.items.swap(0, 1),
            |f| f.commit.items[0].index += 1,
            |f| f.commit.items[0].kind = AttachmentFormat::Jpeg,
            |f| f.commit.items[0].sha256 = "f".repeat(64),
            |f| f.commit.items[0].byte_len += 1,
        ];
        for edit in edits {
            let mut f = Fixture::new(Runner::Claude, ManagedRootOs::Unix);
            edit(&mut f);
            f.blocked().await;
        }
        for substitute in [
            "/staging/",
            "/different-root/",
            "/live/ses_one/g2/",
            "/02.png",
            "/unrelated.png",
            "\x1b[201~\r",
            "\0",
            "\u{85}",
        ] {
            let mut f = Fixture::new(Runner::Claude, ManagedRootOs::Unix);
            f.commit.items[0].host_path =
                f.commit.items[0].host_path.replace("/01.png", substitute);
            f.blocked().await;
        }
        let mut f = Fixture::new(Runner::Claude, ManagedRootOs::Unix);
        f.commit.items[0].host_path = f.commit.items[0]
            .host_path
            .replace(&"a".repeat(32), &"f".repeat(32));
        f.blocked().await;
        for root in [
            "/tmp/../root",
            "/tmp/./root",
            "/tmp//root",
            "/tmp/has space",
            "/tmp/quo'te",
            "/tmp/my\nroot",
        ] {
            let mut f = Fixture::new(Runner::Claude, ManagedRootOs::Unix);
            f.begin.managed_live_prefix = format!("{root}/live/{SESSION}/g1/");
            f.bind_paths();
            f.blocked().await;
        }
        for root in [
            r"\\server\share",
            r"\\?\C:\DDG",
            r"C:\DDG:ads",
            r"C:\NUL.jpg",
            r"C:\..\DDG",
            r"C:\User Space",
        ] {
            let mut f = Fixture::new(Runner::Claude, ManagedRootOs::Windows);
            f.begin.managed_live_prefix = format!("{root}\\live\\{SESSION}\\g1\\");
            f.bind_paths();
            f.blocked().await;
        }
    }

    #[tokio::test]
    async fn requires_same_authoritative_draft_and_never_writes_for_agy() {
        let changes: &[fn(&mut Draft)] = &[
            |d| d.connection_id += 1,
            |d| d.host_id.push('2'),
            |d| d.window_id += 1,
            |d| d.pane_id += 1,
            |d| d.control_epoch += 1,
            |d| d.draft_id.as_mut().unwrap().push('2'),
            |d| d.runner = Runner::Pi,
            |d| d.runner_version.as_mut().unwrap().push('2'),
        ];
        for change in changes {
            let mut f = Fixture::new(Runner::Claude, ManagedRootOs::Unix);
            change(f.mock.draft.as_mut().unwrap());
            f.blocked().await;
        }
        let mut f = Fixture::new(Runner::Claude, ManagedRootOs::Unix);
        f.mock.draft = None; // No trusted mode proof, regardless of process name.
        f.blocked().await;
        Fixture::new(Runner::Agy, ManagedRootOs::Unix)
            .blocked()
            .await;
    }

    #[tokio::test]
    async fn claude_one_frame_of_eight_host_paths_no_enter_or_retry() {
        for os in [ManagedRootOs::Unix, ManagedRootOs::Windows] {
            let mut f = Fixture::new(Runner::Claude, os);
            let pair = f.approved.items.clone();
            f.approved.items.extend(pair.into_iter().cycle().take(6));
            f.bind_paths();
            assert_eq!(f.deliver().await, DeliveryOutcome::Unknown);
            assert_eq!(f.mock.frames.len(), 1);
            let body = f
                .commit
                .items
                .iter()
                .map(|i| i.host_path.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(
                f.mock.frames[0].1,
                format!("\x1b[200~{body}\x1b[201~").as_bytes()
            );
            assert_eq!(f.deliver().await, DeliveryOutcome::Blocked);
            f.commit.staged_batch_id = format!("bat_{}", "b".repeat(32));
            f.bind_paths();
            assert_eq!(f.deliver().await, DeliveryOutcome::Blocked); // Same request, different batch.
            assert_eq!(f.mock.frames.len(), 1);
        }
    }

    #[tokio::test]
    async fn codex_order_pacing_and_stale_or_partial_stop_no_retry() {
        for (stop, fail) in [(false, false), (true, false), (false, true)] {
            let mut f = Fixture::new(Runner::Codex, ManagedRootOs::Unix);
            f.mock.stop_after_first = stop;
            f.mock.reject_write = fail;
            assert_eq!(f.deliver().await, DeliveryOutcome::Unknown);
            assert_eq!(f.mock.frames.len(), if stop || fail { 1 } else { 2 });
            for (frame, item) in f.mock.frames.iter().zip(&f.commit.items) {
                assert_eq!(
                    frame.1,
                    format!("\x1b[200~{}\x1b[201~", item.host_path).as_bytes()
                );
            }
            if let [first, second] = &f.mock.frames[..] {
                assert!(second.0 - first.0 >= FRAME_GAP);
            }
            f.mock.draft = Some(f.draft.clone());
            assert_eq!(f.deliver().await, DeliveryOutcome::Blocked);
        }
    }

    #[tokio::test]
    async fn missing_metadata_is_only_allowed_for_pty_and_known_bad_versions_still_block() {
        for runner in [Runner::Claude, Runner::Codex, Runner::Pi] {
            for version in [None, Some("0.1.0"), Some("invalid")] {
                let mut f = Fixture::new(runner, ManagedRootOs::Unix);
                f.draft.runner_version = version.map(String::from);
                f.draft.draft_id = None;
                f.mock.draft = Some(f.draft.clone());
                if version.is_none() && runner != Runner::Pi {
                    assert_eq!(f.deliver().await, DeliveryOutcome::Unknown);
                    assert!(!f.mock.frames.is_empty());
                } else {
                    f.blocked().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn pi_requires_exact_approval_and_available_private_endpoint() {
        let changes: &[fn(&mut Approval)] = &[
            |a| a.provenance.push('2'),
            |a| a.sha256 = "2".repeat(64),
            |a| a.host_id.push('2'),
            |a| a.runner_id = "codex".into(),
            |a| a.runner_version = "1.8.1".into(),
        ];
        for change in changes {
            let mut f = Fixture::new(Runner::Pi, ManagedRootOs::Unix);
            change(f.mock.approval.as_mut().unwrap());
            f.blocked().await;
        }
        let mut f = Fixture::new(Runner::Pi, ManagedRootOs::Unix);
        f.approval.provenance = "*".into();
        f.mock.approval = Some(f.approval.clone());
        f.blocked().await;
        f.mock.approval = None;
        f.blocked().await;
    }

    #[tokio::test]
    async fn pi_only_authenticated_current_ack_with_bound_tuple_and_count_confirms() {
        let changes: &[fn(&mut Ack)] = &[
            |a| a.session_id.push('2'),
            |a| a.run_generation += 1,
            |a| a.pty_id += 1,
            |a| a.staged_batch_id.push('2'),
            |a| a.client_request_id.push('2'),
            |a| a.expected_runner_id.push('2'),
            |a| a.confirmed_count = 0,
            |a| a.confirmed_count += 1,
        ];
        for change in changes {
            let mut f = Fixture::new(Runner::Pi, ManagedRootOs::Unix);
            let mut ack = f.ack();
            change(&mut ack);
            f.mock.ack = Some(ack);
            assert_eq!(f.deliver().await, DeliveryOutcome::Unknown);
            assert_eq!(f.mock.pi_calls, 1);
            assert!(f.mock.frames.is_empty());
        }
        for (reply, stale, count, expected) in [
            (false, false, 2, DeliveryOutcome::Unknown), // lost or auth rejected before adapter
            (true, true, 2, DeliveryOutcome::Unknown),
            (true, false, 1, DeliveryOutcome::Confirmed(1)),
            (true, false, 2, DeliveryOutcome::Confirmed(2)),
        ] {
            let mut f = Fixture::new(Runner::Pi, ManagedRootOs::Unix);
            let mut ack = f.ack();
            ack.confirmed_count = count;
            f.mock.ack = reply.then_some(ack);
            f.mock.stale_ack = stale;
            assert_eq!(f.deliver().await, expected);
            assert_eq!(f.deliver().await, DeliveryOutcome::Blocked);
            assert_eq!(f.mock.pi_calls, 1);
        }
    }

    #[tokio::test]
    async fn pi_timeout_returns_unknown_and_never_retries() {
        let mut f = Fixture::new(Runner::Pi, ManagedRootOs::Unix);
        f.mock.no_reply = true;
        assert_eq!(f.deliver().await, DeliveryOutcome::Unknown);
        assert_eq!(f.deliver().await, DeliveryOutcome::Blocked);
        assert_eq!(f.mock.pi_calls, 1);
    }
}
