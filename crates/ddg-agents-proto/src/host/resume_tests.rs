use super::*;
use crate::host::{Catalog, SessionListResult, SessionSummary};
use crate::openrpc::agents_host_openrpc;
use crate::plugin::PluginVisibleStateGetResult;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const TAB: &str = "ses_00000000000000000000000001";
const ROOM: &str = "rm_00000000000000000000000001";

fn round_trip<T: DeserializeOwned + Serialize>(wire: Value) -> T {
    let decoded: T = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(json!(&decoded), wire, "{}", std::any::type_name::<T>());
    decoded
}

fn rejects_fields<T: DeserializeOwned>(wire: &Value, fields: &[&str]) {
    for field in fields {
        for value in [Value::Null, json!("fake-secret")] {
            let mut extra = wire.clone();
            extra[*field] = value;
            assert!(
                serde_json::from_value::<T>(extra).is_err(),
                "{} accepted {field}",
                std::any::type_name::<T>()
            );
        }
    }
}

fn requires_fields<T: DeserializeOwned>(wire: &Value, fields: &[&str]) {
    for field in fields {
        let mut missing = wire.clone();
        assert!(missing.as_object_mut().unwrap().remove(*field).is_some());
        assert!(
            serde_json::from_value::<T>(missing).is_err(),
            "missing {field}"
        );
    }
}

fn summary() -> Value {
    json!({"provider": "pi", "availability": "ready", "binding_rev": 7,
        "auto_resume_excluded": false})
}

fn target() -> Value {
    json!({"tab_id": TAB, "expected_run_generation": 2, "expected_binding_rev": 7})
}

#[test]
fn self_only_binding_requires_a_token_and_never_accepts_targets_or_commands() {
    let bind = json!({"session_token": "fake-secret", "provider": "pi",
        "conversation_id": "private-provider-id", "canonical_cwd": "/private/cwd",
        "launch_mode": "direct", "invocation_nonce": "private-invocation"});
    let decoded = round_trip::<SessionBindAgentParams>(bind.clone());
    assert!(decoded.store_scope.is_none());
    let required = bind
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    requires_fields::<SessionBindAgentParams>(&bind, &required);
    let mut scoped = bind.clone();
    scoped["store_scope"] = json!("/private/store");
    scoped["launch_mode"] = json!("interactive_shell");
    round_trip::<SessionBindAgentParams>(scoped);

    let unbind = json!({"session_token": "fake-secret"});
    assert!(
        round_trip::<SessionUnbindAgentParams>(unbind.clone())
            .invocation_nonce
            .is_none()
    );
    let mut unbind_with_nonce = unbind.clone();
    unbind_with_nonce["invocation_nonce"] = json!("private-invocation");
    round_trip::<SessionUnbindAgentParams>(unbind_with_nonce.clone());
    requires_fields::<SessionUnbindAgentParams>(&unbind, &["session_token"]);
    requires_fields::<SessionUnbindAgentParams>(&unbind_with_nonce, &["session_token"]);
    for (mut wire, is_bind) in [(bind.clone(), true), (unbind.clone(), false)] {
        wire["session_token"] = Value::Null;
        if is_bind {
            assert!(serde_json::from_value::<SessionBindAgentParams>(wire).is_err());
        } else {
            assert!(serde_json::from_value::<SessionUnbindAgentParams>(wire).is_err());
        }
    }
    let forbidden = [
        "tab_id",
        "session_id",
        "target",
        "host_id",
        "room_id",
        "run_generation",
        "argv",
        "executor",
        "relay",
        "unknown",
    ];
    rejects_fields::<SessionBindAgentParams>(&bind, &forbidden);
    for wire in [&unbind, &unbind_with_nonce] {
        rejects_fields::<SessionUnbindAgentParams>(wire, &forbidden);
        rejects_fields::<SessionUnbindAgentParams>(wire, &["provider", "conversation_id"]);
    }
    let bound = json!({"resume": summary()});
    let unbound = json!({"unbound": true});
    round_trip::<SessionBindAgentResult>(bound.clone());
    round_trip::<SessionUnbindAgentResult>(unbound.clone());
    let private = [
        "session_token",
        "conversation_id",
        "canonical_cwd",
        "store_scope",
        "argv",
    ];
    rejects_fields::<SessionBindAgentResult>(&bound, &private);
    rejects_fields::<SessionUnbindAgentResult>(&unbound, &private);
}

#[test]
fn operator_requests_round_trip_and_reject_tokens_and_unknown_fields() {
    fn operator<T: DeserializeOwned + Serialize>(wire: Value, required: &[&str]) {
        round_trip::<T>(wire.clone());
        rejects_fields::<T>(
            &wire,
            &["session_token", "token", "host_id", "argv", "unknown"],
        );
        requires_fields::<T>(&wire, required);
    }
    let mut resume = json!({"tab_id": TAB, "expected_run_generation": 2,
        "expected_binding_rev": 7, "cols": 80, "rows": 24, "default_size": false,
        "trigger": "manual"});
    operator::<TabResumeParams>(
        resume.clone(),
        &[
            "tab_id",
            "expected_run_generation",
            "expected_binding_rev",
            "cols",
            "rows",
            "default_size",
            "trigger",
        ],
    );
    resume["recovery_epoch"] = json!("epoch-1");
    for trigger in ["native_batch", "lazy_on_select"] {
        resume["trigger"] = json!(trigger);
        round_trip::<TabResumeParams>(resume.clone());
    }
    resume["trigger"] = json!("passive_reconnect");
    assert!(serde_json::from_value::<TabResumeParams>(resume).is_err());
    operator::<RecoverySnapshotParams>(json!({}), &[]);
    operator::<RecoveryStartParams>(
        json!({"targets": [target()], "recovery_epoch": "epoch-1",
        "cols": 80, "rows": 24, "default_size": true}),
        &["targets", "recovery_epoch", "cols", "rows", "default_size"],
    );
    let mut start = json!({"targets": [target()], "recovery_epoch": "epoch-1",
        "cols": 80, "rows": 24, "default_size": true});
    let legacy = round_trip::<RecoveryStartParams>(start.clone());
    assert_eq!(legacy.intent, RecoveryStartIntent::Countdown);
    start["intent"] = json!("countdown");
    assert_eq!(serde_json::from_value::<RecoveryStartParams>(start.clone()).unwrap(), legacy);
    start["intent"] = json!("operator_click");
    assert_eq!(round_trip::<RecoveryStartParams>(start.clone()).intent, RecoveryStartIntent::OperatorClick);
    start["intent"] = json!("other");
    assert!(serde_json::from_value::<RecoveryStartParams>(start).is_err());
    rejects_fields::<RecoveryTarget>(&target(), &["session_token", "host_id"]);
    requires_fields::<RecoveryTarget>(
        &target(),
        &["tab_id", "expected_run_generation", "expected_binding_rev"],
    );
    operator::<RecoveryCancelParams>(json!({"recovery_epoch": "epoch-1"}), &["recovery_epoch"]);
    operator::<TabSetResumeExcludedParams>(
        json!({"tab_id": TAB,
        "expected_run_generation": 2, "expected_binding_rev": 7, "auto_resume_excluded": true}),
        &[
            "tab_id",
            "expected_run_generation",
            "expected_binding_rev",
            "auto_resume_excluded",
        ],
    );
    operator::<ResumePolicyGetParams>(json!({}), &[]);
    let consent = json!({"approved_providers": ["pi"], "auto_link_future_detected": false});
    rejects_fields::<ResumeHookConsent>(&consent, &["session_token", "host_id"]);
    operator::<ResumePolicySetParams>(
        json!({"hook_consent": consent,
        "remote_auto_resume_approved": false}),
        &[],
    );
    for policy in ["default_native_batch", "lazy_on_select", "off"] {
        operator::<ResumePolicySetParams>(json!({"policy": policy}), &[]);
        let result = json!({"policy": policy, "hook_consent": consent,
            "remote_auto_resume_approved": false});
        round_trip::<ResumePolicyGetResult>(result.clone());
        round_trip::<ResumePolicySetResult>(result);
    }
}

#[test]
fn resume_hook_requests_require_explicit_consent_flags_and_reject_extra_fields() {
    let forbidden = ["session_token", "host_id", "config_path", "unknown"];
    let status = json!({});
    round_trip::<ResumeHooksStatusParams>(status.clone());
    rejects_fields::<ResumeHooksStatusParams>(&status, &forbidden);

    let install = json!({"providers": ["pi"], "grant_consent": true});
    assert!(
        round_trip::<ResumeHooksInstallParams>(install.clone())
            .auto_link_future_detected
            .is_none()
    );
    requires_fields::<ResumeHooksInstallParams>(&install, &["providers", "grant_consent"]);
    rejects_fields::<ResumeHooksInstallParams>(&install, &forbidden);
    let mut patched = install.clone();
    for enabled in [true, false] {
        patched["auto_link_future_detected"] = json!(enabled);
        round_trip::<ResumeHooksInstallParams>(patched.clone());
    }
    patched["auto_link_future_detected"] = Value::Null;
    assert_eq!(
        json!(serde_json::from_value::<ResumeHooksInstallParams>(patched).unwrap()),
        install
    );

    let uninstall = json!({"providers": ["pi"], "revoke_consent": false});
    round_trip::<ResumeHooksUninstallParams>(uninstall.clone());
    requires_fields::<ResumeHooksUninstallParams>(&uninstall, &["providers", "revoke_consent"]);
    rejects_fields::<ResumeHooksUninstallParams>(&uninstall, &forbidden);
}

#[test]
fn resume_hook_status_has_only_public_fields_and_snake_case_states() {
    let mut provider = json!({"provider": "pi", "state": "installed",
        "approved": true, "supports_auto_resume": false});
    for state in [
        "not_installed",
        "installed",
        "conflict",
        "manual_picker_only",
        "binary_not_found",
    ] {
        provider["state"] = json!(state);
        assert!(
            round_trip::<ResumeHookProviderStatus>(provider.clone())
                .reason
                .is_none()
        );
    }
    requires_fields::<ResumeHookProviderStatus>(
        &provider,
        &["provider", "state", "approved", "supports_auto_resume"],
    );
    let mut invalid = provider.clone();
    invalid["state"] = json!("BinaryNotFound");
    assert!(serde_json::from_value::<ResumeHookProviderStatus>(invalid).is_err());
    let private = ["session_token", "config_path", "config", "secret"];
    rejects_fields::<ResumeHookProviderStatus>(&provider, &private);
    provider["reason"] = json!("binary_not_found");
    let result = json!({"auto_link_future_detected": false, "providers": [provider]});
    round_trip::<ResumeHooksStatusResult>(result.clone());
    round_trip::<ResumeHooksInstallResult>(result.clone());
    round_trip::<ResumeHooksUninstallResult>(result.clone());
    requires_fields::<ResumeHooksStatusResult>(
        &result,
        &["auto_link_future_detected", "providers"],
    );
    rejects_fields::<ResumeHooksStatusResult>(&result, &private);
}

#[test]
fn projected_resume_data_is_optional_and_has_only_public_fields() {
    let legacy_tab = json!({"id": TAB, "run_generation": 2, "runtime": {"state": "stopped_after_reboot"},
        "title": "", "executor": {"kind": "default_shell"}});
    let legacy_session = json!({"session_id": TAB, "room_id": ROOM, "room_kind": "standard",
        "visibility": "visible", "host_id": "host", "title": "", "run_generation": 2,
        "runtime": {"state": "stopped_after_reboot"}});
    assert!(round_trip::<TabRecord>(legacy_tab.clone()).resume.is_none());
    assert!(
        round_trip::<SessionSummary>(legacy_session.clone())
            .resume
            .is_none()
    );

    for availability in ["ready", "manual_picker_only", "stale", "unavailable"] {
        round_trip::<TabResumeSummary>(json!({"provider": "pi", "availability": availability,
            "binding_rev": 7, "auto_resume_excluded": true, "reason": "host_reason"}));
    }
    let mut contaminated = json!({"provider": "pi", "availability": "ready", "binding_rev": 7});
    for field in [
        "conversation_id",
        "session_token",
        "canonical_cwd",
        "transcript_path",
        "store_scope",
        "invocation_nonce",
        "argv",
        "prompt",
    ] {
        contaminated[field] = json!("private-unused-value");
    }
    let public = serde_json::from_value::<TabResumeSummary>(contaminated).unwrap();
    assert_eq!(json!(&public), summary());

    let mut tab = legacy_tab;
    tab["resume"] = json!(&public);
    round_trip::<TabRecord>(tab.clone());
    let mut session = legacy_session;
    session["resume"] = json!(&public);
    round_trip::<SessionSummary>(session.clone());
    round_trip::<SessionListResult>(json!({"sessions": [session]}));
    let mut resumed = tab.clone();
    resumed["run_generation"] = json!(3);
    resumed["runtime"] = json!({"state": "running", "pty_id": 1, "pid": 42});
    resumed["executor"] = json!({"kind": "command", "argv": ["original-command"]});
    round_trip::<TabResumeResult>(json!({"tab": resumed}));
    assert!(serde_json::from_value::<TabResumeResult>(json!({"session": session})).is_err());
    round_trip::<TabSetResumeExcludedResult>(json!({"resume": summary()}));
    round_trip::<RecoverySnapshotResult>(json!({"host_id": "host", "cancelled": false,
        "policy": "default_native_batch", "candidates": []}));
    round_trip::<RecoverySnapshotResult>(json!({"host_id": "host", "recovery_epoch": "epoch-1",
        "cancelled": false, "policy": "default_native_batch",
        "candidates": [
            {"room_id": ROOM, "tab_id": TAB, "run_generation": 2, "resume": summary()},
            {"room_id": ROOM, "tab_id": "ses_00000000000000000000000002", "run_generation": 1}]}));
    round_trip::<RecoveryStartResult>(json!({"queued_tab_ids": [TAB]}));
    round_trip::<RecoveryCancelResult>(json!({"cancelled": true}));

    let catalog = json!({"schema_version": 2, "host_id": "host", "rooms": [{
        "id": ROOM, "kind": "standard", "visibility": "visible", "auto_name": "Room", "tabs": [tab]}]});
    let decoded: Catalog = serde_json::from_value(catalog).unwrap();
    assert_eq!(json!(decoded)["rooms"][0]["tabs"][0]["resume"], summary());
    let plugin = PluginVisibleStateGetResult {
        instance_gen: 1,
        event_seq: 1,
        catalog: decoded,
        activities: vec![],
    };
    let wire = json!(plugin);
    assert_eq!(wire["catalog"]["rooms"][0]["tabs"][0]["resume"], summary());
    assert!(!wire.to_string().contains("private-unused-value"));
}

#[test]
fn openrpc_resume_methods_match_the_wire_auth_and_privacy_contract() {
    assert_eq!(crate::FEATURE_AGENT_RESUME_V1, "agent_resume_v1");
    let doc = agents_host_openrpc();
    let methods = doc["methods"].as_array().unwrap();
    for (name, required) in [
        (
            "host.session_bind_agent",
            &[
                "session_token",
                "provider",
                "conversation_id",
                "canonical_cwd",
                "launch_mode",
                "invocation_nonce",
            ][..],
        ),
        ("host.session_unbind_agent", &["session_token"]),
        (
            "host.tab_resume",
            &[
                "tab_id",
                "expected_run_generation",
                "expected_binding_rev",
                "cols",
                "rows",
                "default_size",
                "trigger",
            ],
        ),
        ("host.recovery_snapshot", &[]),
        (
            "host.recovery_start",
            &["recovery_epoch", "targets", "cols", "rows", "default_size"],
        ),
        ("host.recovery_cancel", &["recovery_epoch"]),
        (
            "host.tab_set_resume_excluded",
            &[
                "tab_id",
                "expected_run_generation",
                "expected_binding_rev",
                "auto_resume_excluded",
            ],
        ),
        ("host.resume_policy_get", &[]),
        ("host.resume_policy_set", &[]),
        ("host.resume_hooks_status", &[]),
        ("host.resume_hooks_install", &["providers", "grant_consent"]),
        (
            "host.resume_hooks_uninstall",
            &["providers", "revoke_consent"],
        ),
    ] {
        let mut matching = methods.iter().filter(|m| m["name"] == name);
        let method = matching.next().unwrap_or_else(|| panic!("missing {name}"));
        assert!(matching.next().is_none(), "duplicate {name}");
        assert_eq!(method["paramStructure"], "by-name");
        let params = &method["params"][0]["schema"];
        assert_eq!(params["additionalProperties"], false);
        assert_eq!(
            params["required"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            json!(required).as_array().unwrap()
        );
        assert_eq!(
            params["properties"].get("session_token").is_some(),
            name.starts_with("host.session_")
        );
        for field in ["argv", "executor"] {
            assert!(
                params["properties"].get(field).is_none(),
                "{name} accepts {field}"
            );
        }
        if name == "host.session_unbind_agent" {
            assert_eq!(
                params["properties"]["invocation_nonce"]["type"],
                json!(["string", "null"])
            );
        }
        let mut result = method["result"]["schema"].clone();
        if name.starts_with("host.resume_hooks_") {
            let status = methods
                .iter()
                .find(|m| m["name"] == "host.resume_hooks_status")
                .unwrap();
            assert_eq!(result, status["result"]["schema"]);
            assert_eq!(result["additionalProperties"], false);
            assert_eq!(
                result["required"],
                json!(["auto_link_future_detected", "providers"])
            );
            let provider = &result["$defs"]["ResumeHookProviderStatus"];
            assert_eq!(provider["additionalProperties"], false);
            assert_eq!(
                provider["required"],
                json!(["provider", "state", "approved", "supports_auto_resume"])
            );
            assert_eq!(provider["properties"].as_object().unwrap().len(), 5);
            assert_eq!(
                provider["properties"]["reason"]["type"],
                json!(["string", "null"])
            );
            assert_eq!(
                result["$defs"]["ResumeHookState"]["enum"],
                json!([
                    "not_installed",
                    "installed",
                    "conflict",
                    "manual_picker_only",
                    "binary_not_found"
                ])
            );
            if name == "host.resume_hooks_install" {
                assert_eq!(
                    params["properties"]["auto_link_future_detected"]["type"],
                    json!(["boolean", "null"])
                );
            }
        }
        if name == "host.tab_resume" {
            let restart = methods
                .iter()
                .find(|m| m["name"] == "host.tab_restart")
                .unwrap();
            let mut restart_result = restart["result"]["schema"].clone();
            assert_eq!(result["required"], json!(["tab"]));
            for schema in [&mut result, &mut restart_result] {
                schema.as_object_mut().unwrap().remove("title");
            }
            assert_eq!(result, restart_result);
            // The only argv in the result is the original executor on the tab.
            let variants = result["$defs"]["ExecutorSpec"]["oneOf"]
                .as_array_mut()
                .unwrap();
            let command = variants
                .iter_mut()
                .find(|v| v["properties"]["kind"]["const"] == "command")
                .unwrap();
            assert!(
                command["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("argv")
                    .is_some()
            );
            command["required"]
                .as_array_mut()
                .unwrap()
                .retain(|field| field != "argv");
        }
        let result = result.to_string();
        for field in [
            "session_token",
            "conversation_id",
            "canonical_cwd",
            "transcript_path",
            "store_scope",
            "invocation_nonce",
            "argv",
            "prompt",
        ] {
            assert!(
                !result.contains(&format!("\"{field}\"")),
                "{name} leaks {field}"
            );
        }
    }
    for schema in [
        schemars::schema_for!(TabRecord),
        schemars::schema_for!(SessionSummary),
    ] {
        let schema = json!(schema);
        assert!(schema["properties"].get("resume").is_some());
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("resume"))
        );
    }
}
