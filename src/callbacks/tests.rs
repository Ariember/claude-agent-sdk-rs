use serde_json::{Value, json};

use super::*;
use crate::Error;

const ALL_KNOWN_EVENTS: &[(HookEvent, &str)] = &[
    (HookEvent::PreToolUse, "PreToolUse"),
    (HookEvent::PostToolUse, "PostToolUse"),
    (HookEvent::PostToolUseFailure, "PostToolUseFailure"),
    (HookEvent::PostToolBatch, "PostToolBatch"),
    (HookEvent::PermissionRequest, "PermissionRequest"),
    (HookEvent::PermissionDenied, "PermissionDenied"),
    (HookEvent::PreSkillShellCommand, "PreSkillShellCommand"),
    (HookEvent::UserPromptSubmit, "UserPromptSubmit"),
    (HookEvent::UserPromptExpansion, "UserPromptExpansion"),
    (HookEvent::MessageDisplay, "MessageDisplay"),
    (HookEvent::Stop, "Stop"),
    (HookEvent::StopFailure, "StopFailure"),
    (HookEvent::Interrupt, "Interrupt"),
    (HookEvent::Notification, "Notification"),
    (HookEvent::SubagentStart, "SubagentStart"),
    (HookEvent::SubagentStop, "SubagentStop"),
    (HookEvent::TeammateIdle, "TeammateIdle"),
    (HookEvent::TaskCreated, "TaskCreated"),
    (HookEvent::TaskCompleted, "TaskCompleted"),
    (HookEvent::SessionStart, "SessionStart"),
    (HookEvent::SessionEnd, "SessionEnd"),
    (HookEvent::Setup, "Setup"),
    (HookEvent::InstructionsLoaded, "InstructionsLoaded"),
    (HookEvent::PreCompact, "PreCompact"),
    (HookEvent::PostCompact, "PostCompact"),
    (HookEvent::PreModelSwitch, "PreModelSwitch"),
    (HookEvent::PostModelSwitch, "PostModelSwitch"),
    (HookEvent::ConfigChange, "ConfigChange"),
    (HookEvent::CwdChanged, "CwdChanged"),
    (HookEvent::DirectoryAdded, "DirectoryAdded"),
    (HookEvent::FileChanged, "FileChanged"),
    (HookEvent::WorktreeCreate, "WorktreeCreate"),
    (HookEvent::WorktreeRemove, "WorktreeRemove"),
    (HookEvent::Elicitation, "Elicitation"),
    (HookEvent::ElicitationResult, "ElicitationResult"),
];

fn with_common(mut payload: Value) -> Value {
    let map = payload.as_object_mut().expect("fixture must be an object");
    map.insert("session_id".to_owned(), json!("sess_common"));
    map.insert("transcript_path".to_owned(), json!("/tmp/transcript.jsonl"));
    map.insert("cwd".to_owned(), json!("E:/workspace"));
    map.insert("permission_mode".to_owned(), json!("default"));
    map.insert("prompt_id".to_owned(), json!("prompt_1"));
    map.insert("effort".to_owned(), json!({ "level": "high" }));
    map.insert("future_ext".to_owned(), json!({ "flag": true }));
    payload
}

fn make_hook_request(input: Value) -> HookRequest {
    HookRequest {
        callback_id: "hook_0".to_owned(),
        input,
        tool_use_id: None,
        extra: Default::default(),
    }
}

#[test]
fn tool_permission_request_deserializes_can_use_tool_and_extra() {
    let raw = json!({
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "input": { "command": "ls -la" },
        "tool_use_id": "toolu_123",
        "permission_suggestions": [{ "type": "addRules", "behavior": "allow" }],
        "blocked_path": "/etc/passwd",
        "decision_reason": "Sensitive path",
        "agent_id": "agent_42",
        "custom_flag": true
    });

    let req: ToolPermissionRequest = serde_json::from_value(raw).unwrap();
    assert_eq!(req.tool_name, "Bash");
    assert_eq!(req.input, json!({ "command": "ls -la" }));
    assert_eq!(req.tool_use_id.as_deref(), Some("toolu_123"));
    assert_eq!(req.permission_suggestions.as_ref().map(Vec::len), Some(1));
    assert_eq!(req.blocked_path.as_deref(), Some("/etc/passwd"));
    assert_eq!(req.decision_reason.as_deref(), Some("Sensitive path"));
    assert_eq!(req.agent_id.as_deref(), Some("agent_42"));
    assert_eq!(req.extra.get("subtype"), Some(&json!("can_use_tool")));
    assert_eq!(req.extra.get("custom_flag"), Some(&json!(true)));
}

#[test]
fn tool_permission_request_rejects_non_object_input_without_leaking() {
    for invalid in [json!("secret-token"), json!(42), json!([1, 2]), json!(null)] {
        let raw = json!({
            "subtype": "can_use_tool",
            "tool_name": "Bash",
            "input": invalid
        });
        let err = serde_json::from_value::<ToolPermissionRequest>(raw).unwrap_err();
        assert!(!err.to_string().contains("secret-token"));
    }
}

#[test]
fn permission_decision_allow_into_wire() {
    let original = json!({ "command": "pwd" });
    let wire = PermissionDecision::allow()
        .into_wire(original.clone())
        .unwrap();
    assert_eq!(
        wire,
        json!({
            "behavior": "allow",
            "updatedInput": original
        })
    );

    let updated = json!({ "command": "echo ok" });
    let wire_updated = PermissionDecision::allow_with_input(updated.clone())
        .into_wire(json!({ "command": "echo original" }))
        .unwrap();
    assert_eq!(
        wire_updated,
        json!({
            "behavior": "allow",
            "updatedInput": updated
        })
    );
}

#[test]
fn permission_decision_deny_into_wire() {
    let deny = PermissionDecision::deny("Not permitted")
        .into_wire(json!({}))
        .unwrap();
    assert_eq!(
        deny,
        json!({
            "behavior": "deny",
            "message": "Not permitted"
        })
    );
    assert!(deny.get("interrupt").is_none());

    let deny_interrupt = PermissionDecision::deny_and_interrupt("Stop now")
        .into_wire(json!({}))
        .unwrap();
    assert_eq!(
        deny_interrupt,
        json!({
            "behavior": "deny",
            "message": "Stop now",
            "interrupt": true
        })
    );
}

#[test]
fn permission_decision_invalid_inputs_return_static_errors() {
    let err_orig = PermissionDecision::allow()
        .into_wire(json!("secret-original"))
        .unwrap_err();
    assert!(!err_orig.contains("secret-original"));

    let err_updated = PermissionDecision::allow_with_input(json!(["secret-updated"]))
        .into_wire(json!({}))
        .unwrap_err();
    assert!(!err_updated.contains("secret-updated"));

    assert!(PermissionDecision::deny("").into_wire(json!({})).is_err());
    assert!(
        PermissionDecision::deny_and_interrupt("   \t\n")
            .into_wire(json!({}))
            .is_err()
    );
}

#[test]
fn hook_event_roundtrip_for_all_known_and_other_variants() {
    for (event, wire) in ALL_KNOWN_EVENTS {
        assert_eq!(event.as_str(), *wire);
        assert_eq!(event.to_string(), *wire);
        assert_eq!(HookEvent::from(*wire), *event);
        assert_eq!(HookEvent::from((*wire).to_owned()), *event);
        assert_eq!(serde_json::to_value(event).unwrap(), json!(*wire));
        assert_eq!(
            serde_json::from_value::<HookEvent>(json!(*wire)).unwrap(),
            *event
        );
    }

    let custom: HookEvent = serde_json::from_value(json!("FutureEvent")).unwrap();
    assert_eq!(custom, HookEvent::Other("FutureEvent".to_owned()));
    assert_eq!(custom.as_str(), "FutureEvent");
    assert_eq!(HookEvent::from("FutureEvent".to_owned()), custom);
    assert_eq!(serde_json::to_value(&custom).unwrap(), json!("FutureEvent"));
}

#[test]
fn hook_request_deserializes_and_exposes_accessors() {
    let raw = json!({
        "subtype": "hook_callback",
        "callback_id": "hook_0",
        "tool_use_id": "toolu_top",
        "input": {
            "hook_event_name": "PreToolUse",
            "session_id": "sess_1",
            "cwd": "E:/code",
            "transcript_path": "/tmp/transcript.jsonl",
            "permission_mode": "default",
            "tool_name": "Write",
            "tool_input": { "file_path": "a.rs" },
            "tool_use_id": "toolu_inner"
        }
    });

    let req: HookRequest = serde_json::from_value(raw).unwrap();
    assert_eq!(req.callback_id, "hook_0");
    assert_eq!(req.tool_use_id.as_deref(), Some("toolu_top"));
    assert_eq!(req.hook_event_name(), Some("PreToolUse"));
    assert_eq!(req.hook_event(), Some(HookEvent::PreToolUse));
    assert_eq!(req.tool_name(), Some("Write"));
    assert_eq!(req.tool_input(), Some(&json!({ "file_path": "a.rs" })));
    assert_eq!(req.session_id(), Some("sess_1"));
    assert_eq!(req.cwd(), Some("E:/code"));
    assert_eq!(req.transcript_path(), Some("/tmp/transcript.jsonl"));
    assert_eq!(req.permission_mode(), Some("default"));
    assert_eq!(req.effective_tool_use_id(), Some("toolu_top"));
    assert_eq!(req.extra.get("subtype"), Some(&json!("hook_callback")));

    let typed = req.typed_input().unwrap();
    match typed {
        HookInput::PreToolUse(pre) => {
            assert_eq!(pre.common.session_id.as_deref(), Some("sess_1"));
            assert_eq!(pre.tool_name, "Write");
            assert_eq!(pre.tool_input, json!({ "file_path": "a.rs" }));
            assert_eq!(pre.tool_use_id.as_deref(), Some("toolu_inner"));
        }
        other => panic!("expected PreToolUse, got {other:?}"),
    }
}

#[test]
fn hook_output_serializes_default_deny_block_and_builders() {
    assert_eq!(
        serde_json::to_value(HookOutput::default()).unwrap(),
        json!({})
    );

    assert_eq!(
        serde_json::to_value(HookOutput::deny("Blocked by policy")).unwrap(),
        json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "Blocked by policy"
            }
        })
    );

    assert_eq!(
        serde_json::to_value(HookOutput::block("Cannot stop yet")).unwrap(),
        json!({
            "decision": "block",
            "reason": "Cannot stop yet"
        })
    );

    let complex = HookOutput::allow_with_input(json!({ "command": "echo safe" }))
        .with_additional_context(HookEvent::PreToolUse, "Sanitized command")
        .with_continue(true)
        .with_stop_reason("manual")
        .with_suppress_output(true)
        .with_system_message("Checked");

    assert_eq!(
        serde_json::to_value(complex).unwrap(),
        json!({
            "continue": true,
            "suppressOutput": true,
            "stopReason": "manual",
            "systemMessage": "Checked",
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": { "command": "echo safe" },
                "additionalContext": "Sanitized command"
            }
        })
    );
}

#[test]
fn hook_input_roundtrips_every_known_event_with_common_and_extra_fields() {
    let cases: Vec<(HookEvent, Value)> = vec![
        (
            HookEvent::PreToolUse,
            json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "tool_input": { "command": "cargo test" },
                "tool_use_id": "toolu_1",
                "mcp_server": { "name": "local" },
                "agent_id": "agent_1",
                "agent_type": "Explore"
            }),
        ),
        (
            HookEvent::PostToolUse,
            json!({
                "hook_event_name": "PostToolUse",
                "tool_name": "Read",
                "tool_input": { "file_path": "Cargo.toml" },
                "tool_response": { "content": "[package]" },
                "tool_use_id": "toolu_2",
                "agent_id": "agent_1",
                "agent_type": "Explore"
            }),
        ),
        (
            HookEvent::PostToolUseFailure,
            json!({
                "hook_event_name": "PostToolUseFailure",
                "tool_name": "Bash",
                "tool_input": { "command": "exit 1" },
                "error": "command exited with status 1",
                "tool_use_id": "toolu_3",
                "is_interrupt": false,
                "agent_id": "agent_1",
                "agent_type": "Explore"
            }),
        ),
        (
            HookEvent::PostToolBatch,
            json!({
                "hook_event_name": "PostToolBatch",
                "batch_results": [{ "tool_name": "Read", "tool_use_id": "toolu_4" }],
                "agent_id": "agent_1",
                "agent_type": "Explore"
            }),
        ),
        (
            HookEvent::PermissionRequest,
            json!({
                "hook_event_name": "PermissionRequest",
                "tool_name": "Write",
                "tool_input": { "file_path": "a.rs" },
                "permission_suggestions": [{ "type": "addRules", "behavior": "allow" }],
                "tool_use_id": "toolu_5",
                "agent_id": "agent_1",
                "agent_type": "Explore"
            }),
        ),
        (
            HookEvent::PermissionDenied,
            json!({
                "hook_event_name": "PermissionDenied",
                "tool_name": "Bash",
                "tool_input": { "command": "rm -rf /" },
                "tool_use_id": "toolu_6",
                "reason": "Blocked by classifier",
                "agent_id": "agent_1",
                "agent_type": "Explore"
            }),
        ),
        (
            HookEvent::PreSkillShellCommand,
            json!({
                "hook_event_name": "PreSkillShellCommand",
                "tool_name": "PowerShell",
                "tool_input": { "command": "git status" },
                "tool_use_id": "toolu_7",
                "command": "git status",
                "command_name": "review",
                "skill_name": "security-review",
                "agent_id": "agent_1",
                "agent_type": "Explore"
            }),
        ),
        (
            HookEvent::UserPromptSubmit,
            json!({
                "hook_event_name": "UserPromptSubmit",
                "prompt": "Explain hooks"
            }),
        ),
        (
            HookEvent::UserPromptExpansion,
            json!({
                "hook_event_name": "UserPromptExpansion",
                "command_name": "review",
                "prompt": "Review this diff",
                "raw_input": "/review",
                "expanded_prompt": "Review this diff in detail"
            }),
        ),
        (
            HookEvent::MessageDisplay,
            json!({
                "hook_event_name": "MessageDisplay",
                "delta": "Hello",
                "content": { "text": "Hello" }
            }),
        ),
        (
            HookEvent::Stop,
            json!({
                "hook_event_name": "Stop",
                "stop_hook_active": true,
                "last_assistant_message": "Done."
            }),
        ),
        (
            HookEvent::StopFailure,
            json!({
                "hook_event_name": "StopFailure",
                "error": "rate_limit",
                "error_details": "Too many requests",
                "last_assistant_message": "Rate limit exceeded"
            }),
        ),
        (
            HookEvent::Interrupt,
            json!({
                "hook_event_name": "Interrupt",
                "interrupt_source": "user"
            }),
        ),
        (
            HookEvent::Notification,
            json!({
                "hook_event_name": "Notification",
                "message": "Waiting for approval",
                "title": "Permission needed",
                "notification_type": "permission_prompt"
            }),
        ),
        (
            HookEvent::SubagentStart,
            json!({
                "hook_event_name": "SubagentStart",
                "agent_id": "sub_1",
                "agent_type": "Plan"
            }),
        ),
        (
            HookEvent::SubagentStop,
            json!({
                "hook_event_name": "SubagentStop",
                "stop_hook_active": false,
                "agent_id": "sub_1",
                "agent_type": "Plan",
                "agent_transcript_path": "/tmp/sub_1.jsonl",
                "last_assistant_message": "Plan complete"
            }),
        ),
        (
            HookEvent::TeammateIdle,
            json!({
                "hook_event_name": "TeammateIdle",
                "teammate_name": "reviewer",
                "team_name": "core"
            }),
        ),
        (
            HookEvent::TaskCreated,
            json!({
                "hook_event_name": "TaskCreated",
                "task_id": "task_1",
                "task_subject": "Add typed hook inputs",
                "task_description": "Model all events",
                "teammate_name": "worker-1",
                "team_name": "sdk"
            }),
        ),
        (
            HookEvent::TaskCompleted,
            json!({
                "hook_event_name": "TaskCompleted",
                "task_id": "task_1",
                "task_subject": "Add typed hook inputs",
                "task_description": "Model all events",
                "teammate_name": "worker-1",
                "team_name": "sdk"
            }),
        ),
        (
            HookEvent::SessionStart,
            json!({
                "hook_event_name": "SessionStart",
                "source": "startup",
                "agent_type": "general-purpose",
                "model": "claude-sonnet-4-6"
            }),
        ),
        (
            HookEvent::SessionEnd,
            json!({
                "hook_event_name": "SessionEnd",
                "reason": "prompt_input_exit"
            }),
        ),
        (
            HookEvent::Setup,
            json!({
                "hook_event_name": "Setup",
                "trigger": "init"
            }),
        ),
        (
            HookEvent::InstructionsLoaded,
            json!({
                "hook_event_name": "InstructionsLoaded",
                "file_path": "/repo/CLAUDE.md",
                "memory_type": "Project",
                "load_reason": "session_start",
                "globs": ["src/**/*.rs"],
                "trigger_file_path": "/repo/src/lib.rs",
                "parent_file_path": "/repo/CLAUDE.md"
            }),
        ),
        (
            HookEvent::PreCompact,
            json!({
                "hook_event_name": "PreCompact",
                "trigger": "auto",
                "custom_instructions": "Preserve API details"
            }),
        ),
        (
            HookEvent::PostCompact,
            json!({
                "hook_event_name": "PostCompact",
                "trigger": "manual",
                "compact_summary": "Summary of prior context"
            }),
        ),
        (
            HookEvent::PreModelSwitch,
            json!({
                "hook_event_name": "PreModelSwitch",
                "from_model": "claude-sonnet-4-6",
                "to_model": "claude-opus-4-6",
                "trigger": "manual",
                "context_tokens": 12000,
                "prompt_cache_warm": true
            }),
        ),
        (
            HookEvent::PostModelSwitch,
            json!({
                "hook_event_name": "PostModelSwitch",
                "from_model": "claude-sonnet-4-6",
                "to_model": "claude-opus-4-6",
                "trigger": "manual"
            }),
        ),
        (
            HookEvent::ConfigChange,
            json!({
                "hook_event_name": "ConfigChange",
                "source": "project_settings",
                "file_path": "/repo/.claude/settings.json"
            }),
        ),
        (
            HookEvent::CwdChanged,
            json!({
                "hook_event_name": "CwdChanged",
                "old_cwd": "/repo",
                "new_cwd": "/repo/crates"
            }),
        ),
        (
            HookEvent::DirectoryAdded,
            json!({
                "hook_event_name": "DirectoryAdded",
                "directory": "/extra/repo",
                "source": "slash_command"
            }),
        ),
        (
            HookEvent::FileChanged,
            json!({
                "hook_event_name": "FileChanged",
                "file_path": "/repo/.envrc",
                "event": "change"
            }),
        ),
        (
            HookEvent::WorktreeCreate,
            json!({
                "hook_event_name": "WorktreeCreate",
                "name": "feature-hooks"
            }),
        ),
        (
            HookEvent::WorktreeRemove,
            json!({
                "hook_event_name": "WorktreeRemove",
                "worktree_path": "/repo/.claude/worktrees/feature-hooks"
            }),
        ),
        (
            HookEvent::Elicitation,
            json!({
                "hook_event_name": "Elicitation",
                "mcp_server_name": "github",
                "message": "Enter repository",
                "mode": "form",
                "url": "https://example.invalid/auth",
                "elicitation_id": "elic_1",
                "requested_schema": { "type": "object" }
            }),
        ),
        (
            HookEvent::ElicitationResult,
            json!({
                "hook_event_name": "ElicitationResult",
                "mcp_server_name": "github",
                "action": "accept",
                "elicitation_id": "elic_1",
                "mode": "form",
                "content": { "repo": "claude-agent-sdk-rs" }
            }),
        ),
    ];

    assert_eq!(cases.len(), ALL_KNOWN_EVENTS.len());

    for (expected_event, raw_event) in cases {
        let raw = with_common(raw_event);
        let req = make_hook_request(raw.clone());
        let typed = req
            .typed_input()
            .unwrap_or_else(|e| panic!("failed decoding {expected_event}: {e}"));

        assert_eq!(typed.event(), expected_event);
        assert_eq!(typed.event_name(), expected_event.as_str());
        assert_eq!(typed.session_id(), Some("sess_common"));
        assert_eq!(typed.transcript_path(), Some("/tmp/transcript.jsonl"));
        assert_eq!(typed.cwd(), Some("E:/workspace"));
        assert_eq!(typed.permission_mode(), Some("default"));
        assert_eq!(typed.prompt_id(), Some("prompt_1"));
        assert_eq!(typed.effort(), Some(&json!({ "level": "high" })));
        assert_eq!(
            typed.extra().get("future_ext"),
            Some(&json!({ "flag": true }))
        );
        assert!(!typed.extra().contains_key("hook_event_name"));

        let serialized = serde_json::to_value(&typed).unwrap();
        assert_eq!(serialized, raw);

        let via_serde: HookInput = serde_json::from_value(raw).unwrap();
        assert_eq!(via_serde, typed);
    }
}

#[test]
fn hook_input_supports_unknown_events_and_preserves_fields() {
    let raw = json!({
        "hook_event_name": "FutureLifecycleEvent",
        "session_id": "sess_future",
        "cwd": "E:/future",
        "agent_id": "agent_future",
        "agent_type": "custom",
        "payload": { "nested": [1, 2, 3] }
    });

    let req = make_hook_request(raw.clone());
    let typed = req.typed_input().unwrap();
    assert_eq!(
        typed.event(),
        HookEvent::Other("FutureLifecycleEvent".to_owned())
    );
    assert_eq!(typed.event_name(), "FutureLifecycleEvent");
    assert_eq!(typed.session_id(), Some("sess_future"));
    assert_eq!(typed.cwd(), Some("E:/future"));
    assert_eq!(typed.agent_id(), Some("agent_future"));
    assert_eq!(typed.agent_type(), Some("custom"));
    assert_eq!(
        typed.extra().get("payload"),
        Some(&json!({ "nested": [1, 2, 3] }))
    );

    match &typed {
        HookInput::Unknown(unknown) => {
            assert_eq!(unknown.hook_event_name, "FutureLifecycleEvent");
            assert!(!unknown.extra.contains_key("hook_event_name"));
        }
        other => panic!("expected Unknown, got {other:?}"),
    }

    assert_eq!(serde_json::to_value(&typed).unwrap(), raw);

    // Non-string common field in an unknown event stays lossless in `extra`.
    let non_standard = json!({
        "hook_event_name": "FutureNumericSession",
        "session_id": 999,
        "custom": "ok"
    });
    let parsed = make_hook_request(non_standard.clone())
        .typed_input()
        .unwrap();
    assert_eq!(parsed.session_id(), None);
    assert_eq!(parsed.extra().get("session_id"), Some(&json!(999)));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), non_standard);
}

#[test]
fn hook_input_rejects_malformed_known_events_without_falling_back_or_leaking() {
    let secret = "SUPER_SECRET_TOKEN_98765";
    let invalid_cases = vec![
        json!(secret),
        json!([secret]),
        json!(null),
        json!({ "prompt": secret }),
        json!({ "hook_event_name": 123, "prompt": secret }),
        json!({ "hook_event_name": "", "prompt": secret }),
        json!({ "hook_event_name": "   ", "prompt": secret }),
        // Known events with missing required fields
        json!({ "hook_event_name": "PreToolUse", "tool_name": "Bash", "session_id": secret }),
        json!({ "hook_event_name": "PostToolUse", "tool_name": "Read", "tool_input": {}, "session_id": secret }),
        json!({ "hook_event_name": "PostToolUseFailure", "tool_name": "Bash", "tool_input": {}, "session_id": secret }),
        json!({ "hook_event_name": "PermissionRequest", "tool_name": "Write", "session_id": secret }),
        json!({ "hook_event_name": "PermissionDenied", "tool_name": "Bash", "session_id": secret }),
        json!({ "hook_event_name": "PreSkillShellCommand", "command": secret }),
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": secret }),
        json!({ "hook_event_name": "Stop", "last_assistant_message": secret }),
        json!({ "hook_event_name": "StopFailure", "error_details": secret }),
        json!({ "hook_event_name": "Notification", "message": secret }),
        json!({ "hook_event_name": "SubagentStart", "agent_id": secret }),
        json!({ "hook_event_name": "SubagentStop", "stop_hook_active": true, "agent_id": secret }),
        json!({ "hook_event_name": "TeammateIdle", "teammate_name": secret }),
        json!({ "hook_event_name": "TaskCreated", "task_id": secret }),
        json!({ "hook_event_name": "TaskCompleted", "task_id": secret }),
        json!({ "hook_event_name": "SessionStart", "model": secret }),
        json!({ "hook_event_name": "SessionEnd", "cwd": secret }),
        json!({ "hook_event_name": "Setup", "cwd": secret }),
        json!({ "hook_event_name": "InstructionsLoaded", "file_path": secret }),
        json!({ "hook_event_name": "PreCompact", "custom_instructions": secret }),
        json!({ "hook_event_name": "PostCompact", "trigger": "auto", "cwd": secret }),
        json!({ "hook_event_name": "PreModelSwitch", "from_model": secret }),
        json!({ "hook_event_name": "PostModelSwitch", "from_model": secret }),
        json!({ "hook_event_name": "ConfigChange", "file_path": secret }),
        json!({ "hook_event_name": "CwdChanged", "old_cwd": secret }),
        json!({ "hook_event_name": "DirectoryAdded", "source": secret }),
        json!({ "hook_event_name": "FileChanged", "file_path": secret }),
        json!({ "hook_event_name": "WorktreeCreate", "cwd": secret }),
        json!({ "hook_event_name": "WorktreeRemove", "name": secret }),
        json!({ "hook_event_name": "Elicitation", "mcp_server_name": secret }),
        json!({ "hook_event_name": "ElicitationResult", "mcp_server_name": secret }),
        // Known events with wrong field types (including events whose fields are all optional)
        json!({ "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": secret }),
        json!({ "hook_event_name": "PostToolBatch", "batch_results": secret }),
        json!({ "hook_event_name": "PreSkillShellCommand", "tool_name": "Bash", "tool_input": secret }),
        json!({ "hook_event_name": "UserPromptExpansion", "command_name": 42, "prompt": secret }),
        json!({ "hook_event_name": "MessageDisplay", "delta": 42, "cwd": secret }),
        json!({ "hook_event_name": "Stop", "stop_hook_active": secret }),
        json!({ "hook_event_name": "Interrupt", "interrupt_source": 42, "cwd": secret }),
        json!({ "hook_event_name": "SessionStart", "source": "startup", "session_id": 42, "cwd": secret }),
        json!({ "hook_event_name": "PreModelSwitch", "from_model": "a", "to_model": "b", "context_tokens": secret }),
    ];

    for payload in invalid_cases {
        let req = make_hook_request(payload.clone());
        let err = req
            .typed_input()
            .expect_err("malformed known or untagged hook input must fail");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(!err.to_string().contains(secret));
        assert!(!format!("{err:?}").contains(secret));

        let serde_err = serde_json::from_value::<HookInput>(payload).unwrap_err();
        assert!(!serde_err.to_string().contains(secret));
    }
}

#[test]
fn hook_input_accepts_minimal_known_payload_without_optional_common_fields() {
    let minimal = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": "pwd" }
    });

    let typed = make_hook_request(minimal.clone()).typed_input().unwrap();
    assert_eq!(typed.event(), HookEvent::PreToolUse);
    assert_eq!(typed.session_id(), None);
    assert_eq!(typed.cwd(), None);
    assert_eq!(typed.agent_id(), None);
    assert_eq!(typed.agent_type(), None);
    assert_eq!(serde_json::to_value(&typed).unwrap(), minimal);
}

#[test]
fn hook_input_types_are_reexported_and_handle_diverse_tool_responses_and_agent_context() {
    // Verify crate-root re-export through `pub use callbacks::*`.
    let _: fn(&crate::HookRequest) -> crate::Result<crate::HookInput> =
        crate::HookRequest::typed_input;
    let common = crate::HookCommonInput::default();
    assert_eq!(common.session_id, None);

    // PostToolUse accepts any JSON value for `tool_response`.
    for response in [json!(null), json!("ok"), json!([1, 2]), json!({"ok": true})] {
        let raw = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": { "file_path": "lib.rs" },
            "tool_response": response
        });
        let parsed: crate::HookInput = serde_json::from_value(raw).unwrap();
        match parsed {
            crate::HookInput::PostToolUse(post) => assert_eq!(post.tool_response, response),
            other => panic!("expected PostToolUse, got {other:?}"),
        }
    }

    // Events without explicit `agent_id`/`agent_type` still expose subagent context from `extra`.
    let stop_in_subagent = json!({
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "agent_id": "sub_99",
        "agent_type": "Explore"
    });
    let parsed = make_hook_request(stop_in_subagent).typed_input().unwrap();
    assert_eq!(parsed.agent_id(), Some("sub_99"));
    assert_eq!(parsed.agent_type(), Some("Explore"));
}
