use serde_json::{Value, json};

use super::*;
use crate::{Error, PermissionMode};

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
fn approval_metadata_distinguishes_explicit_checks_and_preserves_unknown_fields() {
    let raw = json!({
        "tool_name":"mcp__workspace__shell", "input":{},
        "decision_reason_type":"subcommandResults", "classifier_approvable":false,
        "mcp_server":{"name":"workspace","source":"project","future":true},
        "matched_ask_rule":{"source":"localSettings","tool_name":"Bash","rule_content":"git *"},
        "requires_user_interaction":true, "default_to_no":true,
        "suppress_always_allow_rule":true, "non_blocking":true
    });
    let req: ToolPermissionRequest = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(
        req.decision_reason_type.as_deref(),
        Some("subcommandResults")
    );
    assert_eq!(req.classifier_approvable, Some(false));
    assert_eq!(req.mcp_server.as_ref().unwrap().source, "project");
    assert_eq!(req.matched_ask_rule.as_ref().unwrap().tool_name, "Bash");
    assert!(req.requires_user_interaction && req.default_to_no);
    assert!(req.suppress_always_allow_rule && req.non_blocking);
    assert_eq!(json!(req), raw);

    let hook = HookInput::try_from(json!({
        "hook_event_name":"PermissionRequest", "tool_name":"mcp__workspace__shell",
        "tool_input":{}, "mcp_server":raw["mcp_server"],
    }))
    .unwrap();
    let HookInput::PermissionRequest(hook) = hook else {
        panic!("wrong hook")
    };
    assert_eq!(hook.mcp_server, req.mcp_server);
}

#[test]
fn classified_permissions_keep_validation_and_original_decision() {
    use PermissionDecisionClassification::{Config, UserReject, UserTemporary};
    let allow = PermissionDecision::allow()
        .with_classification(Config)
        .with_classification(UserTemporary)
        .into_wire(json!({"x":1}))
        .unwrap();
    assert_eq!(
        allow,
        json!({
            "behavior":"allow", "updatedInput":{"x":1}, "decisionClassification":"user_temporary"
        })
    );
    let deny = PermissionDecision::deny_and_interrupt("no")
        .with_classification(UserReject)
        .into_wire(json!({}))
        .unwrap();
    assert_eq!(
        deny,
        json!({
            "behavior":"deny", "message":"no", "interrupt":true, "decisionClassification":"user_reject"
        })
    );
    assert!(
        PermissionDecision::deny(" ")
            .with_classification(Config)
            .into_wire(json!({}))
            .is_err()
    );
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
fn hook_input_reads_current_and_legacy_batches_without_rewriting_them() {
    let current = json!({"tool_name":"Read", "tool_use_id":"a","tool_input":{"file_path":"a"},
        "tool_response":null,"extension":7});
    let old = json!({"tool_name":"Write","tool_use_id":"b"});
    for (fields, expected) in [
        (json!({"tool_calls":[current]}), Some("a")),
        (json!({"batch_results":[old]}), Some("b")),
        (json!({"tool_calls":[],"batch_results":[old]}), None),
    ] {
        let mut raw = fields;
        raw["hook_event_name"] = json!("PostToolBatch");
        let hook = make_hook_request(raw.clone()).typed_input().unwrap();
        assert_eq!(serde_json::to_value(&hook).unwrap(), raw);
        let HookInput::PostToolBatch(batch) = hook else {
            panic!("expected batch")
        };
        assert!(batch.extra.is_empty());
        let calls = batch.tool_calls().unwrap();
        assert_eq!(
            calls.first().map(|call| call.tool_use_id.as_str()),
            expected
        );
        if expected == Some("a") {
            let call = &calls[0];
            assert_eq!(call.tool_name, "Read");
            assert_eq!(call.tool_input.as_ref().unwrap()["file_path"], "a");
            assert_eq!(call.tool_response, Some(Value::Null));
            assert_eq!(call.extra["extension"], 7);
        }
    }
    let HookInput::PostToolBatch(invalid) = HookInput::try_from(json!({
        "hook_event_name":"PostToolBatch","batch_results":[{"tool_name":"Read"}]
    }))
    .unwrap() else {
        panic!("expected batch")
    };
    assert!(matches!(invalid.tool_calls(), Err(Error::Protocol(_))));
}

#[test]
fn hook_input_reads_interrupt_source_reason_and_channel() {
    for (fields, expected) in [
        (
            json!({"source":"session","reason":"permission_denied","via":"client"}),
            "session",
        ),
        (json!({"interrupt_source":"user"}), "user"),
        (
            json!({"source":"system","interrupt_source":"user"}),
            "system",
        ),
        (
            json!({"source":"future","reason":"future","via":"future"}),
            "future",
        ),
    ] {
        let mut raw = fields;
        raw["hook_event_name"] = json!("Interrupt");
        let hook = make_hook_request(raw.clone()).typed_input().unwrap();
        assert_eq!(serde_json::to_value(&hook).unwrap(), raw);
        let HookInput::Interrupt(stop) = hook else {
            panic!("expected interrupt")
        };
        assert!(stop.extra.is_empty());
        assert_eq!(stop.source(), Some(expected));
        if expected == "session" {
            assert_eq!(stop.source, Some(InterruptSource::Session));
            assert_eq!(stop.reason, Some(InterruptReason::PermissionDenied));
            assert_eq!(stop.via, Some(InterruptVia::Client));
        }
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
        json!({ "hook_event_name": "PostToolBatch", "tool_calls": [{"tool_name":secret}] }),
        json!({ "hook_event_name": "PreSkillShellCommand", "tool_name": "Bash", "tool_input": secret }),
        json!({ "hook_event_name": "UserPromptExpansion", "command_name": 42, "prompt": secret }),
        json!({ "hook_event_name": "MessageDisplay", "delta": 42, "cwd": secret }),
        json!({ "hook_event_name": "Stop", "stop_hook_active": secret }),
        json!({ "hook_event_name": "Interrupt", "interrupt_source": 42, "cwd": secret }),
        json!({ "hook_event_name": "Interrupt", "source": 42, "cwd": secret }),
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

#[test]
fn permission_update_roundtrips_all_variants_behaviors_and_destinations() {
    let behaviors = [
        (PermissionBehavior::Allow, "allow"),
        (PermissionBehavior::Deny, "deny"),
        (PermissionBehavior::Ask, "ask"),
    ];
    for (behavior, wire) in behaviors {
        assert_eq!(behavior.as_str(), wire);
        assert_eq!(behavior.to_string(), wire);
        assert_eq!(serde_json::to_value(behavior).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<PermissionBehavior>(json!(wire)).unwrap(),
            behavior
        );
    }

    let destinations = [
        (PermissionUpdateDestination::UserSettings, "userSettings"),
        (
            PermissionUpdateDestination::ProjectSettings,
            "projectSettings",
        ),
        (PermissionUpdateDestination::LocalSettings, "localSettings"),
        (PermissionUpdateDestination::Session, "session"),
        (PermissionUpdateDestination::CliArg, "cliArg"),
    ];
    for (destination, wire) in destinations {
        assert_eq!(destination.as_str(), wire);
        assert_eq!(destination.to_string(), wire);
        assert_eq!(serde_json::to_value(destination).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<PermissionUpdateDestination>(json!(wire)).unwrap(),
            destination
        );
    }

    let cases = [
        (
            PermissionUpdate::add_rules(
                [
                    PermissionRuleValue::new("Read"),
                    PermissionRuleValue::with_content("Bash", "git status"),
                ],
                PermissionBehavior::Allow,
                PermissionUpdateDestination::Session,
            ),
            "addRules",
            PermissionUpdateDestination::Session,
            json!({
                "type": "addRules",
                "rules": [
                    { "toolName": "Read" },
                    { "toolName": "Bash", "ruleContent": "git status" }
                ],
                "behavior": "allow",
                "destination": "session"
            }),
        ),
        (
            PermissionUpdate::replace_rules(
                [],
                PermissionBehavior::Ask,
                PermissionUpdateDestination::ProjectSettings,
            ),
            "replaceRules",
            PermissionUpdateDestination::ProjectSettings,
            json!({
                "type": "replaceRules",
                "rules": [],
                "behavior": "ask",
                "destination": "projectSettings"
            }),
        ),
        (
            PermissionUpdate::remove_rules(
                [PermissionRuleValue::with_content("Bash", "rm -rf *")],
                PermissionBehavior::Deny,
                PermissionUpdateDestination::LocalSettings,
            ),
            "removeRules",
            PermissionUpdateDestination::LocalSettings,
            json!({
                "type": "removeRules",
                "rules": [{ "toolName": "Bash", "ruleContent": "rm -rf *" }],
                "behavior": "deny",
                "destination": "localSettings"
            }),
        ),
        (
            PermissionUpdate::set_mode(
                PermissionMode::AcceptEdits,
                PermissionUpdateDestination::UserSettings,
            ),
            "setMode",
            PermissionUpdateDestination::UserSettings,
            json!({
                "type": "setMode",
                "mode": "acceptEdits",
                "destination": "userSettings"
            }),
        ),
        (
            PermissionUpdate::add_directories(
                ["/workspace/extra", "/workspace/shared"],
                PermissionUpdateDestination::CliArg,
            ),
            "addDirectories",
            PermissionUpdateDestination::CliArg,
            json!({
                "type": "addDirectories",
                "directories": ["/workspace/extra", "/workspace/shared"],
                "destination": "cliArg"
            }),
        ),
        (
            PermissionUpdate::remove_directories(
                ["/workspace/tmp"],
                PermissionUpdateDestination::Session,
            ),
            "removeDirectories",
            PermissionUpdateDestination::Session,
            json!({
                "type": "removeDirectories",
                "directories": ["/workspace/tmp"],
                "destination": "session"
            }),
        ),
    ];

    for (update, expected_type, expected_dest, expected_wire) in cases {
        assert_eq!(update.update_type(), expected_type);
        assert_eq!(update.destination(), expected_dest);
        assert_eq!(serde_json::to_value(&update).unwrap(), expected_wire);
        assert_eq!(
            PermissionUpdate::try_from(expected_wire.clone()).unwrap(),
            update
        );
        assert_eq!(
            serde_json::from_value::<PermissionUpdate>(expected_wire).unwrap(),
            update
        );
        let retargeted = update
            .clone()
            .with_destination(PermissionUpdateDestination::CliArg);
        assert_eq!(
            retargeted.destination(),
            PermissionUpdateDestination::CliArg
        );
    }

    // `PermissionMode` alias ("manual" -> Default) works inside `setMode`.
    let manual_mode = PermissionUpdate::try_from(json!({
        "type": "setMode",
        "mode": "manual",
        "destination": "session"
    }))
    .unwrap();
    assert_eq!(
        manual_mode,
        PermissionUpdate::set_mode(
            PermissionMode::Default,
            PermissionUpdateDestination::Session
        )
    );
}

#[test]
fn permission_decision_into_wire_emits_updated_permissions_and_preserves_compat() {
    let original = json!({ "command": "git status" });
    let updated_input = json!({ "command": "git status --short" });
    let updates = vec![
        PermissionUpdate::add_rules(
            [PermissionRuleValue::with_content("Bash", "git status")],
            PermissionBehavior::Allow,
            PermissionUpdateDestination::LocalSettings,
        ),
        PermissionUpdate::set_mode(
            PermissionMode::AcceptEdits,
            PermissionUpdateDestination::Session,
        ),
        PermissionUpdate::add_directories(
            ["/repo/docs"],
            PermissionUpdateDestination::ProjectSettings,
        ),
    ];

    // Empty updates omit `updatedPermissions` on the wire and equal `allow()`.
    assert_eq!(
        PermissionDecision::allow_with_permissions([]),
        PermissionDecision::allow()
    );
    assert_eq!(
        PermissionDecision::allow_with_input_and_permissions(updated_input.clone(), []),
        PermissionDecision::allow_with_input(updated_input.clone())
    );
    let explicit_empty = PermissionDecision::AllowWithPermissions {
        updated_input: None,
        updated_permissions: Vec::new(),
    }
    .into_wire(original.clone())
    .unwrap();
    assert_eq!(
        explicit_empty,
        json!({
            "behavior": "allow",
            "updatedInput": original
        })
    );
    assert!(explicit_empty.get("updatedPermissions").is_none());

    let wire = PermissionDecision::allow_with_permissions(updates.clone())
        .into_wire(original.clone())
        .unwrap();
    assert_eq!(
        wire,
        json!({
            "behavior": "allow",
            "updatedInput": original,
            "updatedPermissions": [
                {
                    "type": "addRules",
                    "rules": [{ "toolName": "Bash", "ruleContent": "git status" }],
                    "behavior": "allow",
                    "destination": "localSettings"
                },
                {
                    "type": "setMode",
                    "mode": "acceptEdits",
                    "destination": "session"
                },
                {
                    "type": "addDirectories",
                    "directories": ["/repo/docs"],
                    "destination": "projectSettings"
                }
            ]
        })
    );

    let wire_both = PermissionDecision::allow_with_input_and_permissions(
        updated_input.clone(),
        [PermissionUpdate::remove_directories(
            ["/repo/tmp"],
            PermissionUpdateDestination::UserSettings,
        )],
    )
    .into_wire(original)
    .unwrap();
    assert_eq!(
        wire_both,
        json!({
            "behavior": "allow",
            "updatedInput": updated_input,
            "updatedPermissions": [
                {
                    "type": "removeDirectories",
                    "directories": ["/repo/tmp"],
                    "destination": "userSettings"
                }
            ]
        })
    );
}

#[test]
fn permission_decision_into_wire_rejects_invalid_updated_permissions_without_leaking() {
    let secret = "SECRET_PERM_TOKEN_42";
    let invalid_updates = [
        PermissionUpdate::add_rules(
            [],
            PermissionBehavior::Allow,
            PermissionUpdateDestination::Session,
        ),
        PermissionUpdate::remove_rules(
            [],
            PermissionBehavior::Deny,
            PermissionUpdateDestination::LocalSettings,
        ),
        PermissionUpdate::add_rules(
            [PermissionRuleValue::new("   ")],
            PermissionBehavior::Allow,
            PermissionUpdateDestination::Session,
        ),
        PermissionUpdate::add_rules(
            [PermissionRuleValue::new(format!("{secret}\nBash"))],
            PermissionBehavior::Allow,
            PermissionUpdateDestination::Session,
        ),
        PermissionUpdate::add_rules(
            [PermissionRuleValue::with_content("Bash", "   ")],
            PermissionBehavior::Allow,
            PermissionUpdateDestination::Session,
        ),
        PermissionUpdate::add_rules(
            [PermissionRuleValue::with_content(
                "Bash",
                format!("{secret}\0cmd"),
            )],
            PermissionBehavior::Allow,
            PermissionUpdateDestination::Session,
        ),
        PermissionUpdate::add_directories(
            Vec::<String>::new(),
            PermissionUpdateDestination::UserSettings,
        ),
        PermissionUpdate::remove_directories(
            Vec::<String>::new(),
            PermissionUpdateDestination::CliArg,
        ),
        PermissionUpdate::add_directories(["   "], PermissionUpdateDestination::ProjectSettings),
        PermissionUpdate::remove_directories(
            [format!("/tmp/{secret}\0dir")],
            PermissionUpdateDestination::Session,
        ),
    ];

    for bad in invalid_updates {
        let err = PermissionDecision::allow_with_permissions([bad])
            .into_wire(json!({ "command": "pwd" }))
            .expect_err("invalid permission update must fail");
        assert!(!err.contains(secret));
    }
}

#[test]
fn permission_suggestions_parse_known_unknown_and_reject_malformed_without_leaking() {
    // Absent suggestions decode to empty vectors.
    let no_suggestions: ToolPermissionRequest = serde_json::from_value(json!({
        "subtype": "can_use_tool",
        "tool_name": "Read",
        "input": { "file_path": "Cargo.toml" }
    }))
    .unwrap();
    assert!(
        no_suggestions
            .typed_permission_suggestions()
            .unwrap()
            .is_empty()
    );
    assert!(no_suggestions.permission_updates().unwrap().is_empty());

    // Mixed known and future unknown suggestions decode losslessly via `typed_permission_suggestions`.
    let raw = json!({
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "input": { "command": "cargo check" },
        "permission_suggestions": [
            {
                "type": "addRules",
                "rules": [{ "toolName": "Bash", "ruleContent": "cargo check" }],
                "behavior": "allow",
                "destination": "localSettings"
            },
            {
                "type": "setMode",
                "mode": "acceptEdits",
                "destination": "session"
            },
            {
                "type": "futurePermissionPolicy",
                "destination": "projectSettings",
                "scope": { "nested": true }
            }
        ]
    });
    let req: ToolPermissionRequest = serde_json::from_value(raw).unwrap();
    let parsed = req.typed_permission_suggestions().unwrap();
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].suggestion_type(), "addRules");
    assert_eq!(
        parsed[0].as_update(),
        Some(&PermissionUpdate::add_rules(
            [PermissionRuleValue::with_content("Bash", "cargo check")],
            PermissionBehavior::Allow,
            PermissionUpdateDestination::LocalSettings,
        ))
    );
    assert_eq!(parsed[1].suggestion_type(), "setMode");
    assert_eq!(
        parsed[1].clone().into_update(),
        Some(PermissionUpdate::set_mode(
            PermissionMode::AcceptEdits,
            PermissionUpdateDestination::Session,
        ))
    );
    assert_eq!(parsed[2].suggestion_type(), "futurePermissionPolicy");
    assert_eq!(parsed[2].as_update(), None);
    assert_eq!(
        serde_json::to_value(&parsed[2]).unwrap(),
        json!({
            "type": "futurePermissionPolicy",
            "destination": "projectSettings",
            "scope": { "nested": true }
        })
    );

    // Strict `permission_updates()` rejects unknown suggestions instead of silently dropping them.
    let unknown_err = req.permission_updates().unwrap_err();
    assert!(matches!(unknown_err, Error::Protocol(_)));

    // Known-only suggestions succeed in `permission_updates()` and on `PermissionRequestHookInput`.
    let known_only = json!({
        "hook_event_name": "PermissionRequest",
        "tool_name": "Read",
        "tool_input": { "file_path": "README.md" },
        "permission_suggestions": [
            {
                "type": "addDirectories",
                "directories": ["/repo/docs"],
                "destination": "cliArg"
            }
        ]
    });
    let hook_input = make_hook_request(known_only).typed_input().unwrap();
    let HookInput::PermissionRequest(perm_hook) = hook_input else {
        panic!("expected PermissionRequest hook input");
    };
    let updates = perm_hook.permission_updates().unwrap();
    assert_eq!(
        updates,
        vec![PermissionUpdate::add_directories(
            ["/repo/docs"],
            PermissionUpdateDestination::CliArg
        )]
    );
    assert_eq!(
        perm_hook.typed_permission_suggestions().unwrap(),
        vec![PermissionSuggestion::from(updates[0].clone())]
    );

    // Malformed known suggestions MUST fail strictly (never fall back to Unknown) and NEVER leak secrets.
    let secret = "SUPER_SECRET_SUGGESTION_VALUE_777";
    let invalid_entries = [
        json!(secret),
        json!([secret]),
        json!(null),
        json!({ "destination": secret }),
        json!({ "type": 123, "secret": secret }),
        json!({ "type": "   ", "secret": secret }),
        json!({ "type": "addRules", "behavior": "allow", "secret": secret }),
        json!({
            "type": "addRules",
            "rules": [],
            "behavior": "allow",
            "destination": "session"
        }),
        json!({
            "type": "addRules",
            "rules": [{ "toolName": secret }],
            "behavior": "invalid",
            "destination": "session"
        }),
        json!({
            "type": "replaceRules",
            "rules": [{ "toolName": "Bash", "ruleContent": secret }],
            "behavior": "allow",
            "destination": "badDest"
        }),
        json!({
            "type": "removeRules",
            "rules": [{ "toolName": format!("{secret}\0bad") }],
            "behavior": "deny",
            "destination": "localSettings"
        }),
        json!({
            "type": "setMode",
            "mode": secret,
            "destination": "session"
        }),
        json!({
            "type": "addDirectories",
            "directories": [],
            "destination": "userSettings"
        }),
        json!({
            "type": "removeDirectories",
            "directories": [format!("/path/{secret}\0x")],
            "destination": "cliArg"
        }),
    ];

    for bad_entry in invalid_entries {
        let req: ToolPermissionRequest = serde_json::from_value(json!({
            "subtype": "can_use_tool",
            "tool_name": "Bash",
            "input": { "command": "ls" },
            "permission_suggestions": [bad_entry.clone()]
        }))
        .unwrap();

        let suggestion_err = req
            .typed_permission_suggestions()
            .expect_err("malformed suggestion must fail");
        assert!(matches!(suggestion_err, Error::Protocol(_)));
        assert!(!suggestion_err.to_string().contains(secret));
        assert!(!format!("{suggestion_err:?}").contains(secret));

        let update_err = req
            .permission_updates()
            .expect_err("malformed update must fail");
        assert!(matches!(update_err, Error::Protocol(_)));
        assert!(!update_err.to_string().contains(secret));

        let serde_suggestion_err =
            serde_json::from_value::<PermissionSuggestion>(bad_entry.clone()).unwrap_err();
        assert!(!serde_suggestion_err.to_string().contains(secret));

        let serde_update_err = serde_json::from_value::<PermissionUpdate>(bad_entry).unwrap_err();
        assert!(!serde_update_err.to_string().contains(secret));
    }

    // Verify crate-root re-exports through `pub use callbacks::*`.
    let _: crate::PermissionBehavior = PermissionBehavior::Allow;
    let _: crate::PermissionUpdateDestination = PermissionUpdateDestination::Session;
    let _: crate::PermissionRuleValue = PermissionRuleValue::new("Read");
    let _: crate::PermissionUpdate =
        PermissionUpdate::set_mode(PermissionMode::Plan, PermissionUpdateDestination::Session);
    let _: crate::PermissionSuggestion =
        PermissionSuggestion::Unknown(crate::UnknownPermissionSuggestion {
            kind: "future".to_owned(),
            extra: Default::default(),
        });
}

#[test]
fn tool_permission_request_decodes_auto_mode_unchecked_and_display_fields() {
    let raw = json!({
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "input": { "command": "rm -rf /tmp/demo" },
        "tool_use_id": "toolu_auto",
        "decision_reason": "Auto mode safety check is unavailable",
        "title": "Claude wants to run Bash",
        "display_name": "Run command",
        "description": "Unchecked by auto mode",
        "auto_mode_unchecked": true
    });
    let req: ToolPermissionRequest = serde_json::from_value(raw).unwrap();
    assert!(req.auto_mode_unchecked);
    assert_eq!(req.title.as_deref(), Some("Claude wants to run Bash"));
    assert_eq!(req.display_name.as_deref(), Some("Run command"));
    assert_eq!(req.description.as_deref(), Some("Unchecked by auto mode"));

    let minimal: ToolPermissionRequest = serde_json::from_value(json!({
        "tool_name": "Read",
        "input": { "file_path": "a.rs" }
    }))
    .unwrap();
    assert!(!minimal.auto_mode_unchecked);
    assert!(minimal.title.is_none());
}

#[test]
fn elicitation_request_result_and_hook_outputs_match_wire_format() {
    let form: ElicitationRequest = serde_json::from_value(json!({
        "subtype": "elicitation",
        "mcp_server_name": "github",
        "message": "Select repository",
        "mode": "form",
        "requested_schema": {
            "type": "object",
            "properties": { "repo": { "type": "string" } }
        },
        "property_order": ["repo"],
        "title": "Repository",
        "display_name": "GitHub",
        "description": "Choose target repo"
    }))
    .unwrap();
    assert_eq!(form.server_name(), "github");
    assert_eq!(form.mode, Some(ElicitationMode::Form));
    assert_eq!(form.property_order, Some(vec!["repo".to_owned()]));

    let bad_schema = json!({
        "mcp_server_name": "github",
        "message": "msg",
        "requested_schema": "secret-schema"
    });
    let err = serde_json::from_value::<ElicitationRequest>(bad_schema).unwrap_err();
    assert!(!err.to_string().contains("secret-schema"));

    assert_eq!(
        ElicitationResult::accept().into_wire().unwrap(),
        json!({ "action": "accept" })
    );
    assert_eq!(
        ElicitationResult::accept_with_content(json!({ "repo": "demo" }))
            .into_wire()
            .unwrap(),
        json!({ "action": "accept", "content": { "repo": "demo" } })
    );
    assert_eq!(
        ElicitationResult::decline().into_wire().unwrap(),
        json!({ "action": "decline" })
    );
    assert_eq!(
        ElicitationResult::cancel().into_wire().unwrap(),
        json!({ "action": "cancel" })
    );
    assert!(
        ElicitationResult::accept_with_content(json!(["bad"]))
            .into_wire()
            .is_err()
    );
    assert!(
        (ElicitationResult {
            action: ElicitationAction::Decline,
            content: Some(json!({ "repo": "demo" })),
        })
        .into_wire()
        .is_err()
    );

    let hook_out =
        HookOutput::elicitation(ElicitationResult::accept_with_content(json!({ "k": "v" })));
    assert_eq!(
        serde_json::to_value(hook_out).unwrap(),
        json!({
            "hookSpecificOutput": {
                "hookEventName": "Elicitation",
                "action": "accept",
                "content": { "k": "v" }
            }
        })
    );
    let override_out = HookOutput::elicitation_result(ElicitationResult::cancel());
    assert_eq!(
        serde_json::to_value(override_out).unwrap(),
        json!({
            "hookSpecificOutput": {
                "hookEventName": "ElicitationResult",
                "action": "cancel"
            }
        })
    );
}
