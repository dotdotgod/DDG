use super::*;
use serde_json::json;
const ID: &str = "11111111-1111-4111-8111-111111111111";

#[test]
fn only_foreground_session_start_metadata_can_form_argv() {
    let cwd = std::env::temp_dir().canonicalize().unwrap();
    let event = json!({"session_id":ID,"cwd":cwd,"hook_event_name":"SessionStart","source":"startup","transcript_path":"secret transcript","prompt":"secret prompt"});
    let args = bind_args("codex", event.to_string().as_bytes()).unwrap();
    assert_eq!(
        &args[..8],
        [
            "session",
            "bind-agent",
            "--provider",
            "codex",
            "--conversation-id",
            ID,
            "--cwd",
            cwd.to_str().unwrap()
        ]
    );
    assert_eq!(args.last().unwrap().len(), 32);
    assert_ne!(
        args.last(),
        bind_args("codex", event.to_string().as_bytes())
            .unwrap()
            .last()
    );
    assert!(!args.join(" ").contains("secret"));
    for (k, v) in [
        ("is_subagent", json!(true)),
        ("agent_id", json!("child")),
        ("print", json!(true)),
        ("sdk", json!(true)),
        ("interactive", json!(false)),
        ("non_interactive", json!(true)),
        ("mode", json!("exec")),
        ("source", json!("sdk")),
        ("hook_event_name", json!("SubagentStart")),
        ("cwd", json!("relative")),
        ("session_id", json!("--last")),
    ] {
        let mut bad = event.clone();
        bad[k] = v;
        assert!(
            bind_args("codex", bad.to_string().as_bytes()).is_none(),
            "{k}"
        );
    }
    let agy = json!({"conversationId":ID,"workspacePaths":[cwd]});
    assert!(bind_args("antigravity", agy.to_string().as_bytes()).is_some());
    assert!(interactive_argv("claude", "node /bin/claude"));
    assert!(interactive_argv("codex", &format!("codex resume {ID}")));
    for command in [
        "claude --print",
        "node claude -p",
        "claude --output-format stream-json",
        "node claude --resume id",
        "claude
",
        "claude prompt",
    ] {
        assert!(!interactive_argv("claude", command));
    }
    assert!(!interactive_argv("codex", "codex exec"));
}
