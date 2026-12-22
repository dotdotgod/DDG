//! OpenRPC 1.3 document generation for `ddg-terminal-server` and `ddg-host`.

use crate::{host, plugin, rpc, terminal};
use schemars::{JsonSchema, schema_for};
use serde_json::{Value, json};

fn method<P: JsonSchema, R: JsonSchema>(name: &str, summary: &str) -> Value {
    json!({
        "name": name,
        "summary": summary,
        "paramStructure": "by-name",
        "params": [{
            "name": "params",
            "required": true,
            "schema": schema_for!(P),
        }],
        "result": {
            "name": "result",
            "schema": schema_for!(R),
        }
    })
}

pub fn terminal_server_openrpc() -> Value {
    let mut write_input = method::<terminal::SessionWriteInputParams, terminal::SessionWriteInputResult>(
        "session.write_input",
        "Write input without taking control; check the generation if supplied and publish an event with metadata only. The optional guarded_agent field is private to framed Host connections with session_write_guarded_v1.",
    );
    // Core consumes this wire-only guard before decoding the shared plain input type.
    let u32_field = json!({"type": "integer", "format": "uint32", "minimum": 0, "maximum": u32::MAX});
    write_input["params"][0]["schema"]["properties"]["guarded_agent"] = json!({
        "type": "object",
        "properties": {"pty_id": u32_field, "foreground_pid": u32_field},
        "required": ["pty_id", "foreground_pid"],
        "additionalProperties": false,
    });
    json!({
        "openrpc": "1.3.2",
        "info": {
            "title": "ddg-terminal-server",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Single-host terminal server: PTY lifecycle, VT snapshots, single-controller leases, session I/O, and credit-based framed multiplexing."
        },
        "methods": [
            method::<terminal::HelloParams, terminal::HelloResult>("hello", "Negotiate protocol version and optionally upgrade to 9-byte binary framed mode."),
            method::<terminal::PingParams, terminal::PingResult>("ping", "Health check returning server identity and boot generation."),
            method::<terminal::PtySpawnParams, terminal::PtySpawnResult>("pty.spawn", "Spawn an OS PTY process."),
            method::<terminal::PtyListParams, terminal::PtyListResult>("pty.list", "List live PTYs."),
            method::<terminal::PtyProbeBinsParams, terminal::PtyProbeBinsResult>("pty.probe_bins", "Check the fixed built-in executable basenames in the Holder environment without executing them."),
            method::<terminal::PtySubscribeParams, terminal::PtySubscribeResult>("pty.subscribe", "Subscribe to PTY lifecycle, size, title, CWD, control, agent status, and foreground changes."),
            method::<terminal::PtyAttachParams, terminal::PtyAttachResult>("pty.attach", "Attach to a PTY stream; receives first_paint VT snapshot followed by live output."),
            method::<terminal::PtyClaimControlParams, terminal::PtyClaimControlResult>("pty.claim_control", "Claim exclusive input/resize control over a PTY."),
            method::<terminal::PtyReleaseControlParams, terminal::PtyReleaseControlResult>("pty.release_control", "Release exclusive control over a PTY."),
            method::<terminal::PtyLeaseFenceAcquireParams, terminal::PtyLeaseFenceAcquireResult>("pty.lease_fence_acquire", "Acquire a 500 ms fence for the live PTY and exact controller connection and epoch. Requires lease_fence_v1."),
            method::<terminal::PtyLeaseFenceCommitAndReleaseParams, terminal::PtyLeaseFenceCommitAndReleaseResult>("pty.lease_fence_commit_and_release", "Commit and release in the same terminal state lock as lease handoffs. Expired or unauthorized fences fail with permission_denied; only committed=true authorizes publication."),
            method::<terminal::PtyKillParams, terminal::PtyKillResult>("pty.kill", "Terminate a PTY and wait for child reaping."),
            method::<terminal::SessionReadScreenParams, terminal::SessionReadScreenResult>("session.read_screen", "Read plain UTF-8 screen text, truncating only at character boundaries."),
            write_input,
        ],
        "components": {
            "schemas": {
                "CloseReason": schema_for!(terminal::CloseReason),
                "PtyEvent": schema_for!(terminal::PtyEvent),
                "RpcError": schema_for!(rpc::RpcError),
            }
        }
    })
}

pub fn agents_host_openrpc() -> Value {
    json!({
        "openrpc": "1.3.2",
        "info": {
            "title": "ddg-host",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "DDG Agents entry point: room/tab catalog v2, terminal streams, authenticated session I/O, optional cross-host relay, and ext.<plugin>.* plugins."
        },
        "methods": [
            method::<terminal::HelloParams, host::HostHelloResult>("hello", "Negotiate protocol version and optionally upgrade to 9-byte binary framed mode."),
            method::<terminal::PingParams, terminal::PingResult>("ping", "Health check verifying host and underlying ddg-terminal-server."),
            method::<host::CatalogSubscribeParams, host::CatalogSubscribeResult>("host.catalog_subscribe", "Fetch the room/tab catalog and tab activity snapshot and subscribe to changes."),
            method::<host::HostAgentPresetsDetectParams, host::HostAgentPresetsDetectResult>("host.agent_presets_detect", "Check availability of the fixed built-in agent presets as the operator."),
            method::<host::RoomCreateParams, host::RoomCreateResult>("host.room_create", "Create a new room with its first tab."),
            method::<host::RoomRenameParams, host::RoomRenameResult>("host.room_rename", "Rename a room (null reverts to auto folder name)."),
            method::<host::RoomUpdateParams, host::RoomUpdateResult>("host.room_update", "Atomically update a visible room's name and icon as the framed operator. Omitted patches keep existing values."),
            method::<host::RoomDeleteParams, host::RoomDeleteResult>("host.room_delete", "Operator-only: close the confirmed room membership and eligible hidden descendants, then remove the visible room without deleting files. Requires room_delete_v1."),
            method::<host::RoomIconGetParams, host::RoomIconGetResult>("host.room_icon_get", "Fetch the canonical PNG of a visible room's current icon by SHA-256 as the framed operator."),
            method::<host::browser_tabs::BrowserTabsListParams, host::browser_tabs::BrowserTabsState>(host::browser_tabs::BROWSER_TABS_LIST, "List the saved browser tabs of a visible room as the framed operator."),
            method::<host::browser_tabs::BrowserTabsSaveParams, host::browser_tabs::BrowserTabsState>(host::browser_tabs::BROWSER_TABS_SAVE, "As the framed operator, replace a visible room's browser tabs only if the current revision matches; an empty list closes the tabs."),
            method::<host::browser_live::BrowserLiveParams, host::browser_live::BrowserLiveReply>(host::browser_live::BROWSER_LIVE, "Control a saved browser tab on a live framed operator connection. RTC is explicit and Mesh-only."),
            method::<host::browser_live::BrowserLiveAgentParams, host::browser_live::BrowserLiveAgentReply>(host::browser_live::BROWSER_LIVE_AGENT, "Use restricted browser actions as the explicitly granted local session and run generation."),
            method::<host::AttachmentStageBeginParams, host::AttachmentStageBeginResult>("host.attachment_stage_begin", "As the operator, begin private staging of 1–8 static images (20 MiB each, 64 MiB total). Requires session_attachments_v1, advertised only with terminal lease_fence_v1 support. No final batch ID or item path is exposed."),
            method::<host::AttachmentStageChunkParams, host::AttachmentStageChunkResult>("host.attachment_stage_chunk", "Append up to 262144 decoded bytes at the exact next offset on the authorized upload; return the next offset."),
            method::<host::AttachmentStageCommitParams, host::AttachmentStageCommitResult>("host.attachment_stage_commit", "Verify and publish the batch only after terminal lease fence commit approval. Missing or uncertain authorization fails with permission_denied and does not publish."),
            method::<host::AttachmentStageAbortParams, host::AttachmentStageAbortResult>("host.attachment_stage_abort", "Abort an uncommitted upload. A caller other than the owning operator connection is denied with permission_denied."),
            method::<host::TabRenameParams, host::TabRenameResult>("host.tab_rename", "Rename a tab (null reverts to the automatic tab name)."),
            method::<host::RoomSetLayoutParams, host::RoomSetLayoutResult>("host.room_set_layout", "Replace or reset a visible room's persisted pane layout as the operator."),
            method::<host::WorktreeListParams, host::WorktreeListResult>("host.worktree_list", "List registered linked worktrees for the room's repository, excluding the primary worktree."),
            method::<host::WorktreeCreateParams, host::WorktreeCreateResult>("host.worktree_create", "Create a linked worktree and return the updated linked-only inventory."),
            method::<host::WorktreeRemoveParams, host::WorktreeRemoveResult>("host.worktree_remove", "Remove a registered linked worktree (not the primary worktree) and return the linked-only inventory. Git and catalog outcomes are reported separately."),
            method::<host::TabSplitParams, host::TabSplitResult>("host.tab_split", "Create a session alongside an anchor tab in a visible room as the operator, inheriting the anchor's worktree scope."),
            method::<host::TabCreateParams, host::TabCreateResult>("host.tab_create", "Create a tab in the chosen room, or in the hidden background room when room_id is omitted. Worktree scopes require a linked worktree."),
            method::<host::TabScreenParams, host::SessionScreenResult>("host.tab_screen", "Read bounded UTF-8 screen text from a local tab as the operator."),
            method::<host::TabMarkSeenParams, host::TabMarkSeenResult>("host.tab_mark_seen", "Mark tab activity as seen for the given run generation as the operator."),
            method::<host::TabWriteParams, host::SessionWriteResult>("host.tab_write", "Write to a local tab as the operator without taking control; check the generation if supplied."),
            method::<host::TabMoveParams, host::SessionMoveResult>("host.tab_move", "Move a live split child to the background or promote a background tab into a parent split, existing room or new room as the operator."),
            method::<host::TabAttachParams, host::TabAttachResult>("host.tab_attach", "Attach to a tab's terminal stream (zero-parse passthrough to ddg-terminal-server)."),
            method::<host::TabClaimControlParams, terminal::PtyClaimControlResult>("host.tab_claim_control", "Claim exclusive input/resize control over a tab's running PTY."),
            method::<host::TabReleaseControlParams, terminal::PtyReleaseControlResult>("host.tab_release_control", "Release exclusive input/resize control over a tab's running PTY."),
            method::<host::TabCloseParams, host::TabCloseResult>("host.tab_close", "Explicitly terminate a tab's PTY and remove the tab after reaping. Keep an empty standard room if it has a custom name or icon."),
            method::<host::TabCloseCascadeParams, host::TabCloseCascadeResult>("host.tab_close_cascade", "Operator-only: close a parent run first, then recursively close eligible published same-host hidden ordinary descendants in breadth-first (BFS) order."),
            method::<host::TabRestartParams, host::TabRestartResult>("host.tab_restart", "Explicitly start a new PTY on an exited or post-reboot stopped tab."),
            method::<host::TabResumeParams, host::TabResumeResult>("host.tab_resume", "As the operator, reopen the verified existing conversation of a visible stopped tab as a fresh run. Requires agent_resume_v1."),
            method::<host::RecoverySnapshotParams, host::RecoverySnapshotResult>("host.recovery_snapshot", "Read the connected host's recovery candidates as the operator without starting anything. Requires agent_resume_v1."),
            method::<host::RecoveryStartParams, host::RecoveryStartResult>("host.recovery_start", "As the operator, queue only the selected candidates from the displayed Native recovery snapshot for its verified epoch. Requires agent_resume_v1."),
            method::<host::RecoveryCancelParams, host::RecoveryCancelResult>("host.recovery_cancel", "As the operator, cancel pending recovery for the given epoch without terminating started runs. Requires agent_resume_v1."),
            method::<host::TabSetResumeExcludedParams, host::TabSetResumeExcludedResult>("host.tab_set_resume_excluded", "Persist a tab's automatic recovery exclusion as the operator. Requires agent_resume_v1."),
            method::<host::ResumePolicyGetParams, host::ResumePolicyGetResult>("host.resume_policy_get", "Read recovery policy and hook consent for the connected host and OS user as the operator. Requires agent_resume_v1."),
            method::<host::ResumePolicySetParams, host::ResumePolicySetResult>("host.resume_policy_set", "Set recovery policy and hook consent for the connected host and OS user as the operator. Requires agent_resume_v1."),
            method::<host::ResumeHooksStatusParams, host::ResumeHooksStatusResult>("host.resume_hooks_status", "Read resume hook status for the connected host and OS user as the operator. Requires agent_resume_v1."),
            method::<host::ResumeHooksInstallParams, host::ResumeHooksInstallResult>("host.resume_hooks_install", "As the operator, install resume hooks subject to consent for the connected host and OS user. Requires agent_resume_v1."),
            method::<host::ResumeHooksUninstallParams, host::ResumeHooksUninstallResult>("host.resume_hooks_uninstall", "As the operator, remove only DDG-managed resume hooks for the connected host and OS user. Requires agent_resume_v1."),
            method::<host::SessionBindAgentParams, host::SessionBindAgentResult>("host.session_bind_agent", "Bind the existing provider conversation to the current run identified by the required session token on this host only; no operator fallback or relay. Requires agent_resume_v1."),
            method::<host::SessionUnbindAgentParams, host::SessionUnbindAgentResult>("host.session_unbind_agent", "Clear the binding of the current run identified by the required session token on this host only; no operator fallback or relay. Requires agent_resume_v1."),
            method::<host::SessionCreateParams, host::SessionCreateResult>("host.session_create", "Create an authenticated session, using the hidden background room when room_id is omitted. Worktree scopes require a linked worktree."),
            method::<host::SessionWorktreeListParams, host::WorktreeListResult>("host.session_worktree_list", "List registered linked worktrees for the room's repository, excluding the primary worktree, via the authenticated same-host bridge."),
            method::<host::SessionWorktreeCreateParams, host::WorktreeCreateResult>("host.session_worktree_create", "Create a linked worktree via the authenticated same-host bridge and return the updated linked-only inventory."),
            method::<host::SessionWorktreeRemoveParams, host::WorktreeRemoveResult>("host.session_worktree_remove", "Remove a registered linked worktree (not the primary worktree) via the authenticated same-host bridge and return the linked-only inventory. Git and catalog outcomes are reported separately."),
            method::<host::SessionListParams, host::SessionListResult>("host.session_list", "List sessions, optionally including hidden sessions; multi-host queries may return sessions and per-host errors together."),
            method::<host::SessionMoveParams, host::SessionMoveResult>("host.session_move", "Move a session into an existing or newly created room."),
            method::<host::SessionCloseParams, host::SessionCloseResult>("host.session_close", "Close a session by its stable ID."),
            method::<host::SessionRestartParams, host::SessionRestartResult>("host.session_restart", "Restart a session, preserving its ID and increasing its run generation."),
            method::<host::SessionScreenParams, host::SessionScreenResult>("host.session_screen", "Read bounded UTF-8 screen text from a session."),
            method::<host::SessionWriteParams, host::SessionWriteResult>("host.session_write", "Write authenticated agent input using session_write_guarded_v1 without taking the terminal's control lease; check the generation if supplied."),
            method::<host::ListHostsParams, host::ListHostsResult>("host.list_hosts", "List hosts with only identity, label, and status."),
            method::<host::RelayAttachParams, host::RelayAttachResult>("host.relay_attach", "Attach one bidirectional relay channel; requests and responses use the same Credit stream."),
            method::<host::PluginListParams, host::PluginListResult>("host.plugin_list", "List plugin installations and runtime status."),
            method::<host::PluginInspectParams, host::PluginInspectResult>("host.plugin_inspect", "Inspect one plugin installation."),
            method::<host::PluginBadgesGetParams, host::PluginBadgesGetResult>("host.plugin_badges_get", "Fetch current visible plugin badges."),
            method::<host::PluginSubscribeParams, host::PluginSubscribeResult>("host.plugin_subscribe", "As a local operator, fetch approved plugin state and subscribe on a separate framed channel. Each DATA frame carries a complete PluginStreamEvent snapshot; acknowledge its byte length with CREDIT to receive the next snapshot."),
            method::<host::PluginActionRunParams, host::PluginActionRunResult>("host.plugin_action_run", "Run a declared action after checking scope and expected revisions."),
            method::<host::PluginOverlayCloseParams, host::PluginOverlayCloseResult>("host.plugin_overlay_close", "End an overlay PTY if its generation and overlay ownership match."),
            method::<host::PluginOverlayPromoteParams, host::PluginOverlayPromoteResult>("host.plugin_overlay_promote", "Promote an overlay PTY to a visible tab if its generation and overlay ownership match."),
        ],
        "components": {
            "schemas": {
                "Catalog": schema_for!(host::Catalog),
                "CloseReason": schema_for!(terminal::CloseReason),
                "HostEvent": schema_for!(host::HostEvent),
                "PluginManifest": schema_for!(plugin::PluginManifest),
                "PluginHelloResult": schema_for!(plugin::PluginHelloResult),
                "PluginStreamEvent": schema_for!(host::PluginStreamEvent),
                "RelayEnvelope": schema_for!(host::RelayEnvelope),
                "RelayFrame": schema_for!(host::RelayFrame),
                "RpcError": schema_for!(rpc::RpcError),
            }
        }
    })
}

/// Full checked-in wire contract, including physically separate private channels.
/// Use `agents_host_openrpc` for live discovery.
pub fn agents_host_wire_openrpc() -> Value {
    use plugin::admin;
    let mut doc = agents_host_openrpc();
    doc["components"]["schemas"]["PluginEvent"] = json!(schema_for!(plugin::PluginEvent));
    doc["x-plugin-stdio-methods"] = json!([
        method::<plugin::PluginHelloParams, plugin::PluginHelloResult>("plugin.hello", "Negotiate the plugin stdio contract."),
        method::<plugin::PluginVisibleStateGetParams, plugin::PluginVisibleStateGetResult>("host.visible_state_get", "Fetch a plugin's projected visible state and event watermark."),
        method::<plugin::PluginBadgeSetParams, admin::AckResult>("host.plugin_badge_set", "Set a badge owned by the calling plugin."),
        method::<plugin::PluginBadgeClearParams, admin::AckResult>("host.plugin_badge_clear", "Remove a badge owned by the calling plugin."),
    ]);
    doc["x-host-admin-methods"] = json!([
        method::<admin::ReleaseInstallParams, admin::AckResult>("admin.plugin_release_install", "Validate the following length-delimited binary package against the approved digests, release metadata and prior revision."),
        method::<admin::TrustPrepareParams, admin::TrustPrepareResult>("admin.plugin_trust_prepare", "Freeze a manual package for review."),
        method::<admin::TrustCommitParams, admin::AckResult>("admin.plugin_trust_commit", "Commit the exact frozen package after approval and CAS."),
        method::<admin::LinkPrepareParams, admin::LinkPrepareResult>("admin.plugin_link_prepare", "Read a local development manifest for approval."),
        method::<admin::LinkCommitParams, admin::AckResult>("admin.plugin_link_commit", "Commit a local development link after digest and CAS checks."),
        method::<admin::StageAbortParams, admin::AckResult>("admin.plugin_stage_abort", "Discard an uncommitted stage."),
        method::<admin::UnlinkParams, admin::AckResult>("admin.plugin_unlink", "Remove a local link without deleting its source."),
        method::<admin::ReloadParams, admin::AckResult>("admin.plugin_reload", "Reload one approved installation."),
        method::<admin::RevokeParams, admin::AckResult>("admin.plugin_revoke", "Revoke approval for one installation."),
        method::<admin::UninstallParams, admin::AckResult>("admin.plugin_uninstall", "Uninstall one plugin."),
    ]);
    doc
}

fn canonicalize(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize).collect()),
        Value::Object(map) => {
            let sorted: std::collections::BTreeMap<_, _> =
                map.into_iter().map(|(k, v)| (k, canonicalize(v))).collect();
            Value::Object(sorted.into_iter().collect())
        }
        other => other,
    }
}

pub fn to_pretty_json(doc: Value) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(&canonicalize(doc)).expect("serializable")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn schema_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("schema")
    }

    #[test]
    fn room_icon_method_schemas_expose_only_wire_fields() {
        let doc = agents_host_openrpc();
        let methods = doc["methods"].as_array().unwrap();
        let method = |name: &str| methods.iter().find(|m| m["name"] == name).unwrap();

        let update = method("host.room_update");
        let params = &update["params"][0]["schema"];
        assert_eq!(params["required"], json!(["room_id"]));
        assert_eq!(params["additionalProperties"], false);
        for (patch, ops) in [
            ("RoomNamePatch", &["keep", "set"][..]),
            ("RoomIconPatch", &["keep", "clear", "set"][..]),
        ] {
            let variants = params["$defs"][patch]["oneOf"].as_array().unwrap();
            assert_eq!(variants.len(), ops.len());
            for (variant, op) in variants.iter().zip(ops) {
                assert_eq!(variant["properties"]["op"]["const"], *op);
            }
        }
        let reply = &update["result"]["schema"];
        assert_eq!(reply["required"], json!(["room", "catalog_seq"]));
        let room = &reply["$defs"]["RoomRecord"];
        assert!(room["properties"].get("icon").is_some());
        assert!(!room["required"].as_array().unwrap().contains(&json!("icon")));

        let get = method("host.room_icon_get");
        let params = &get["params"][0]["schema"];
        assert_eq!(params["required"], json!(["room_id", "sha256"]));
        assert_eq!(params["additionalProperties"], false);
        let reply = &get["result"]["schema"];
        assert_eq!(reply["required"], json!(["icon", "data_b64"]));
        let meta = &reply["$defs"]["RoomIconMeta"];
        assert_eq!(meta["additionalProperties"], false);
        assert_eq!(meta["required"], json!(["sha256", "mime", "width", "height", "bytes"]));
        for (field, max) in [
            ("width", u32::from(host::MAX_ROOM_ICON_DIM)),
            ("height", u32::from(host::MAX_ROOM_ICON_DIM)),
            ("bytes", host::MAX_ROOM_ICON_BYTES as u32),
        ] {
            assert_eq!(meta["properties"][field]["minimum"], 1);
            assert_eq!(meta["properties"][field]["maximum"], max);
        }
    }

    // UT-PROTO-02
    #[test]
    fn preset_probe_methods_require_empty_object_params() {
        for (doc, name, item_key) in [
            (terminal_server_openrpc(), "pty.probe_bins", "bin"),
            (agents_host_openrpc(), "host.agent_presets_detect", "id"),
        ] {
            let mut methods = doc["methods"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["name"] == name);
            let method = methods.next().expect(name);
            assert!(methods.next().is_none(), "duplicate method {name}");
            let params = &method["params"][0]["schema"];
            assert_eq!(params["type"], "object");
            assert_eq!(params["additionalProperties"], false);
            assert!(
                params["properties"]
                    .as_object()
                    .is_none_or(|p| p.is_empty())
            );
            let result = &method["result"]["schema"];
            assert_eq!(result["required"], json!(["items"]));
            let defs = result["$defs"].as_object().unwrap();
            assert!(
                defs.values()
                    .any(|s| s["required"] == json!([item_key, "status"]))
            );
            assert!(
                defs.values()
                    .any(|s| s["enum"] == json!(["found", "not_found", "unknown"]))
            );
        }
    }

    #[test]
    fn excludes_untrusted_parent_reset_notice_and_private_methods() {
        let host_doc = agents_host_openrpc();
        let methods = host_doc["methods"].as_array().unwrap();
        let tab_create = methods
            .iter()
            .find(|m| m["name"] == "host.tab_create")
            .unwrap();
        assert!(
            tab_create["params"][0]["schema"]["properties"]
                .get("parent_session_id")
                .is_none()
        );
        let mut params =
            json!({"room_id": "rm_00000000000000000000000000", "cols": 80, "rows": 24});
        assert!(serde_json::from_value::<host::TabCreateParams>(params.clone()).is_ok());
        params["parent_session_id"] = json!("ses_00000000000000000000000000");
        assert!(serde_json::from_value::<host::TabCreateParams>(params).is_err());

        let hello = methods.iter().find(|m| m["name"] == "hello").unwrap();
        assert!(
            hello["result"]["schema"]["properties"]
                .get("reset_notice")
                .is_none()
        );
        let hello: host::HostHelloResult = serde_json::from_value(json!({
            "protocol_version": 1, "host_id": "test", "boot_generation": 1, "conn_id": 1,
            "reset_notice": {"notice_id": "reset", "backup_file": "catalog.json.v1.bak.0"}
        }))
        .unwrap();
        assert!(json!(hello).get("reset_notice").is_none());

        assert!(methods.iter().all(|m| m["name"] != "host.relay_exec"));
    }

    #[test]
    fn operator_tab_rpc_schemas_match_wire_params() {
        let doc = agents_host_openrpc();
        let methods = doc["methods"].as_array().unwrap();
        let schema = |name: &str| {
            let mut matching = methods.iter().filter(|m| m["name"] == name);
            let method = matching.next().expect(name);
            assert!(matching.next().is_none(), "duplicate method {name}");
            &method["params"][0]["schema"]
        };

        let create = schema("host.tab_create");
        assert_eq!(create["required"], json!(["cols", "rows"]));
        let legacy = json!({"room_id": "rm_00000000000000000000000000", "cols": 80, "rows": 24});
        let params: host::TabCreateParams = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(json!(params)["room_id"], legacy["room_id"]);
        assert!(json!(params).get("background").is_none());
        assert!(json!(params).get("title").is_none());
        let params: host::TabCreateParams =
            serde_json::from_value(json!({"cols": 80, "rows": 24})).unwrap();
        assert_eq!(params.room_id, None);
        assert!(!params.background);

        for (name, required) in [
            ("host.tab_screen", json!(["tab_id"])),
            ("host.tab_write", json!(["tab_id", "data_b64"])),
            ("host.tab_move", json!(["tab_id", "target"])),
            (
                "host.tab_split",
                json!(["anchor_tab_id", "axis", "cols", "rows"]),
            ),
            ("host.room_set_layout", json!(["room_id"])),
        ] {
            let params = schema(name);
            assert_eq!(params["required"], required);
            assert_eq!(params["additionalProperties"], false);
            assert!(params["properties"].get("session_token").is_none());
        }
        let screen = schema("host.tab_screen");
        let params: host::TabScreenParams =
            serde_json::from_value(json!({"tab_id": "ses_00000000000000000000000001"})).unwrap();
        assert_eq!(screen["properties"]["lines"]["default"], params.lines);
        assert_eq!(
            screen["properties"]["max_bytes"]["default"],
            params.max_bytes
        );
        assert_eq!((params.lines, params.max_bytes), (24, 262_144));
    }

    #[test]
    fn worktree_routes_separate_operator_and_same_host_params() {
        let doc = agents_host_openrpc();
        let methods = doc["methods"].as_array().unwrap();
        let schema = |name: &str| {
            let mut matching = methods.iter().filter(|method| method["name"] == name);
            let method = matching.next().expect(name);
            assert!(matching.next().is_none(), "duplicate method {name}");
            &method["params"][0]["schema"]
        };
        for suffix in ["worktree_list", "worktree_create", "worktree_remove"] {
            let operator = schema(&format!("host.{suffix}"));
            let bridge = schema(&format!("host.session_{suffix}"));
            assert_eq!(operator["additionalProperties"], false);
            assert_eq!(bridge["additionalProperties"], false);
            assert!(operator["properties"].get("session_token").is_none());
            assert!(bridge["properties"].get("host_id").is_none());
            assert!(bridge["required"].as_array().unwrap().contains(&json!("session_token")));
            for params in [operator, bridge] {
                assert_eq!(params["properties"].get("repo_id").is_some(), suffix != "worktree_list");
            }
        }
        for name in ["host.worktree_list", "host.session_worktree_list"] {
            let method = methods.iter().find(|method| method["name"] == name).unwrap();
            let result = &method["result"]["schema"];
            assert_eq!(result["additionalProperties"], false);
            assert!(result["properties"].get("repo").is_some());
            assert!(result["properties"].get("repos").is_none());
            assert!(!result["required"].as_array().is_some_and(|fields| fields.contains(&json!("repo"))));
        }
        for name in ["host.worktree_remove", "host.session_worktree_remove"] {
            let force = &schema(name)["properties"]["force_level"];
            assert_eq!(force["default"], 0);
            assert_eq!(force["maximum"], 2);
        }
        for name in ["host.tab_create", "host.session_create"] {
            let create = schema(name);
            assert!(create["properties"].get("worktree_scope").is_some());
            assert!(!create["required"].as_array().is_some_and(|fields| fields.contains(&json!("worktree_scope"))));
        }
    }

    #[test]
    fn room_icon_openrpc_matches_wire_contract() {
        let doc = agents_host_openrpc();
        let methods = doc["methods"].as_array().unwrap();
        for (name, params, result) in [
            (
                "host.room_update",
                json!(["room_id"]),
                json!(["room", "catalog_seq"]),
            ),
            (
                "host.room_icon_get",
                json!(["room_id", "sha256"]),
                json!(["icon", "data_b64"]),
            ),
        ] {
            let mut matches = methods.iter().filter(|m| m["name"] == name);
            let method = matches.next().unwrap();
            assert!(matches.next().is_none());
            let input = &method["params"][0]["schema"];
            let output = &method["result"]["schema"];
            assert_eq!(input["required"], params);
            assert_eq!(output["required"], result);
            assert_eq!(input["additionalProperties"], false);
            assert_eq!(output["additionalProperties"], false);
            assert!(input["properties"].get("session_token").is_none());
            if name == "host.room_update" {
                let icon = &input["$defs"]["RoomIconPatch"]["oneOf"];
                let name = &input["$defs"]["RoomNamePatch"]["oneOf"];
                assert_eq!(icon[0]["properties"]["op"]["const"], "keep");
                assert_eq!(icon[1]["properties"]["op"]["const"], "clear");
                assert_eq!(icon[2]["properties"]["op"]["const"], "set");
                assert_eq!(icon[2]["required"], json!(["op", "mime", "data_b64"]));
                assert_eq!(name[0]["properties"]["op"]["const"], "keep");
                assert_eq!(name[1]["properties"]["op"]["const"], "set");
                assert_eq!(name[1]["required"], json!(["op"]));
                assert_eq!(
                    name[1]["properties"]["name"]["type"],
                    json!(["string", "null"])
                );
            }
        }
        let defs = &doc["components"]["schemas"]["Catalog"]["$defs"];
        let room = &defs["RoomRecord"];
        assert!(
            !room["required"]
                .as_array()
                .unwrap()
                .contains(&json!("icon"))
        );
        assert!(room.get("additionalProperties").is_none());
        assert_eq!(
            room["properties"]["icon"]["anyOf"][0]["$ref"],
            "#/$defs/RoomIconMeta"
        );
        let meta = &defs["RoomIconMeta"];
        assert_eq!(
            meta["required"],
            json!(["sha256", "mime", "width", "height", "bytes"])
        );
        assert_eq!(meta["additionalProperties"], false);
        for (field, max) in [("width", 256), ("height", 256), ("bytes", 131072)] {
            assert_eq!(meta["properties"][field]["minimum"], 1);
            assert_eq!(meta["properties"][field]["maximum"], max);
        }
    }

    #[test]
    fn create_name_schemas_are_optional_and_keep_unknown_field_policy() {
        let doc = agents_host_openrpc();
        let methods = doc["methods"].as_array().unwrap();
        for (method, required, additional_properties) in [
            ("host.tab_create", json!(["cols", "rows"]), json!(false)),
            ("host.session_create", Value::Null, Value::Null),
        ] {
            let method = methods.iter().find(|m| m["name"] == method).unwrap();
            let schema = &method["params"][0]["schema"];
            assert_eq!(
                schema["properties"]["name"]["type"],
                json!(["string", "null"])
            );
            assert_eq!(schema["required"], required);
            assert_eq!(schema["additionalProperties"], additional_properties);
        }
    }

    #[test]
    fn advertises_session_and_relay_methods() {
        for (doc, names) in [
            (
                terminal_server_openrpc(),
                &[
                    "session.read_screen",
                    "session.write_input",
                ][..],
            ),
            (
                agents_host_openrpc(),
                &[
                    "host.session_create",
                    "host.session_list",
                    "host.session_move",
                    "host.session_close",
                    "host.session_restart",
                    "host.session_screen",
                    "host.session_write",
                    "host.list_hosts",
                    "host.relay_attach",
                ][..],
            ),
        ] {
            let methods = doc["methods"].as_array().unwrap();
            for name in names {
                assert_eq!(
                    methods.iter().filter(|m| m["name"] == *name).count(),
                    1,
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn guarded_agent_is_optional_and_only_in_the_terminal_write_wire_schema() {
        let params = |doc: Value, name: &str| {
            doc["methods"].as_array().unwrap().iter()
                .find(|method| method["name"] == name).unwrap()["params"][0]["schema"].clone()
        };
        let terminal = params(terminal_server_openrpc(), "session.write_input");
        assert!(!terminal["required"].as_array().unwrap().contains(&json!("guarded_agent")));
        let guard = &terminal["properties"]["guarded_agent"];
        assert_eq!(guard["type"], "object");
        assert_eq!(guard["required"], json!(["pty_id", "foreground_pid"]));
        assert_eq!(guard["additionalProperties"], false);
        for name in ["pty_id", "foreground_pid"] {
            let field = &guard["properties"][name];
            assert_eq!(field["type"], "integer");
            assert_eq!(field["format"], "uint32");
            assert_eq!(field["minimum"], 0);
            assert_eq!(field["maximum"], u32::MAX);
        }
        let host = params(agents_host_openrpc(), "host.session_write");
        assert!(host["properties"].get("guarded_agent").is_none());
    }

    #[test]
    fn retired_inbox_methods_and_schemas_are_not_advertised() {
        for (doc, retired) in [
            (terminal_server_openrpc(), &[
                "session.send", "session.send_guarded", "session.recv",
                "session.inbox_subscribe", "session.purge_mailbox",
            ][..]),
            (agents_host_wire_openrpc(), &[
                "host.tab_msg_send", "host.msg_send", "host.msg_recv",
                "host.msg_subscribe", "host.browser_annotation_send",
            ][..]),
        ] {
            let methods = doc["methods"].as_array().unwrap();
            for name in retired {
                assert!(methods.iter().all(|method| method["name"] != *name), "{name}");
            }
            assert!(doc["components"]["schemas"].get("SessionMessage").is_none());
        }
    }

    #[test]
    fn agent_activity_openrpc_matches_wire_contract() {
        let host = agents_host_openrpc();
        let methods = host["methods"].as_array().unwrap();
        let mut mark_seen = methods.iter().filter(|m| m["name"] == "host.tab_mark_seen");
        let params = &mark_seen.next().expect("host.tab_mark_seen")["params"][0]["schema"];
        assert!(mark_seen.next().is_none());
        assert_eq!(params["additionalProperties"], false);
        assert_eq!(
            params["required"],
            json!(["tab_id", "run_generation", "seen_seq"])
        );
        assert!(params["properties"].get("session_token").is_none());
        assert!(
            methods
                .iter()
                .all(|m| m["name"] != "host.tab_activity_snapshot")
        );

        let create = methods
            .iter()
            .find(|m| m["name"] == "host.tab_create")
            .unwrap();
        for field in ["parent_session_id", "parent_host_id"] {
            assert!(
                create["params"][0]["schema"]["properties"]
                    .get(field)
                    .is_none()
            );
        }

        let terminal = terminal_server_openrpc();
        let host_events = &host["components"]["schemas"]["HostEvent"];
        let pty_events = &terminal["components"]["schemas"]["PtyEvent"];
        for (schema, expected) in [
            (host_events, ["tab_activity_changed", "tab_seen_changed"]),
            (pty_events, ["agent_status_changed", "foreground_changed"]),
        ] {
            let variants = schema["oneOf"].as_array().unwrap();
            for name in expected {
                assert!(
                    variants
                        .iter()
                        .any(|event| event["properties"]["type"]["const"] == name),
                    "missing {name}"
                );
            }
            let status = schema["$defs"]["AgentStatus"]["properties"]
                .as_object()
                .unwrap();
            assert!(!status.contains_key("turn"));
        }
    }

    #[test]
    fn plugin_contract_exposes_public_methods_but_keeps_private_channels_out_of_live_discovery() {
        let wire = agents_host_wire_openrpc();
        let live = agents_host_openrpc();
        let methods = wire["methods"].as_array().unwrap();
        let live_methods = live["methods"].as_array().unwrap();
        for name in [
            "host.plugin_list",
            "host.plugin_inspect",
            "host.plugin_subscribe",
            "host.plugin_badges_get",
            "host.plugin_action_run",
            "host.plugin_overlay_close",
            "host.plugin_overlay_promote",
        ] {
            assert_eq!(methods.iter().filter(|m| m["name"] == name).count(), 1);
            assert_eq!(live_methods.iter().filter(|m| m["name"] == name).count(), 1);
        }
        for channel in ["x-host-admin-methods", "x-plugin-stdio-methods"] {
            for private in wire[channel].as_array().unwrap() {
                assert!(methods.iter().all(|m| m["name"] != private["name"]));
            }
            assert!(live.get(channel).is_none());
        }
        let schemas = &wire["components"]["schemas"];
        assert!(schemas["HostEvent"]["oneOf"].as_array().unwrap().iter().all(
            |variant| variant["properties"]["type"]["const"] != "snapshot"
        ));
        assert_eq!(schemas["PluginStreamEvent"]["oneOf"][0]["properties"]["type"]["const"], "snapshot");

        let action = methods.iter().find(|m| m["name"] == "host.plugin_action_run").unwrap();
        assert_eq!(
            action["params"][0]["schema"]["required"],
            json!(["plugin", "action_id", "expected_action_rev"])
        );
        let hello = wire["x-plugin-stdio-methods"].as_array().unwrap().iter()
            .find(|method| method["name"] == "plugin.hello").unwrap();
        for schema in [&schemas["PluginManifest"], &hello["params"][0]["schema"]] {
            let protocol = &schema["properties"]["protocol_version"];
            assert!(protocol.get("default").is_none());
            assert_eq!(protocol["minimum"], 2);
            assert_eq!(protocol["maximum"], 2);
            assert!(schema["required"].as_array().unwrap().contains(&json!("protocol_version")));
        }

        let terminal = terminal_server_openrpc();
        let spawn = terminal["methods"].as_array().unwrap().iter().find(|m| m["name"] == "pty.spawn").unwrap();
        let params = &spawn["params"][0]["schema"];
        assert!(!params["required"].as_array().unwrap().contains(&json!("auth_policy")));
        assert_eq!(params["properties"]["auth_policy"]["default"], "session_bridge");
        assert_eq!(params["$defs"]["SpawnAuthPolicy"]["enum"], json!(["session_bridge", "no_session_bridge"]));
    }

    #[test]
    fn openrpc_schemas_are_valid_and_up_to_date() {
        let docs = [
            (
                "ddg-terminal-server.openrpc.json",
                terminal_server_openrpc(),
            ),
            ("ddg-agents-host.openrpc.json", agents_host_wire_openrpc()),
        ];
        let update = std::env::var_os("DDG_UPDATE_SCHEMA").is_some();
        let dir = schema_dir();
        if update {
            std::fs::create_dir_all(&dir).unwrap();
        }
        for (file, doc) in docs {
            assert_eq!(doc["openrpc"], "1.3.2");
            let methods = doc["methods"].as_array().unwrap();
            let hello = methods.iter().find(|m| m["name"] == "hello").unwrap();
            let schema = &hello["result"]["schema"];
            let mut fields = vec![
                "app_version",
                "platform",
                "holder_protocol_version",
                "active_pty_count",
            ];
            if file == "ddg-agents-host.openrpc.json" {
                fields.extend(["terminal_server_version", "rollback_version"]);
                assert!(schema["properties"].get("rollback_available").is_none());
            } else {
                fields.push("holder_instance");
            }
            for field in fields {
                assert!(schema["properties"].get(field).is_some(), "{file}: {field}");
                assert!(
                    !schema["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(field))
                );
            }
            let formatted = to_pretty_json(doc);
            let path = dir.join(file);
            if update {
                if std::fs::read(&path).as_deref().ok() != Some(formatted.as_bytes()) {
                    std::fs::write(&path, &formatted).unwrap();
                }
            } else {
                let existing = std::fs::read_to_string(&path).unwrap_or_else(|e| {
                    panic!(
                        "missing schema {}: {e} (run with DDG_UPDATE_SCHEMA=1)",
                        path.display()
                    )
                });
                assert_eq!(
                    existing.replace("\r\n", "\n"),
                    formatted,
                    "stale schema {} (run with DDG_UPDATE_SCHEMA=1)",
                    path.display()
                );
            }
        }
    }
}
