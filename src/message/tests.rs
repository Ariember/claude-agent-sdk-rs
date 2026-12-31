use serde_json::{Value, json};

use super::*;
use crate::Error;

#[test]
fn system_message_roundtrip_and_extra() {
    let raw = json!({
        "type": "system",
        "subtype": "init",
        "session_id": "sess-1",
        "cwd": "/workspace",
        "tools": ["Bash", "Read"]
    });

    let msg: Message = serde_json::from_value(raw).unwrap();
    assert!(!msg.is_result());
    assert_eq!(msg.text(), None);
    assert_eq!(msg.session_id(), Some("sess-1"));

    let Message::System(sys) = &msg else {
        panic!("expected SystemMessage");
    };
    assert_eq!(sys.subtype, "init");
    assert_eq!(sys.session_id.as_deref(), Some("sess-1"));
    assert_eq!(sys.extra.get("cwd"), Some(&json!("/workspace")));
    assert!(!sys.extra.contains_key("type"));

    let encoded = serde_json::to_string(&msg).unwrap();
    let decoded: Message = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, msg);
}

#[test]
fn assistant_message_blocks_and_text() {
    let raw = json!({
        "type": "assistant",
        "session_id": "sess-2",
        "uuid": "u-1",
        "parent_tool_use_id": null,
        "message": {
            "id": "msg_01",
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "stop_reason": "tool_use",
            "usage": { "input_tokens": 10, "output_tokens": 20 },
            "content": [
                {
                    "type": "thinking",
                    "thinking": "step by step",
                    "signature": "sig-123"
                },
                {
                    "type": "text",
                    "text": "Hello world",
                    "citations": []
                },
                {
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "Read",
                    "input": { "file_path": "src/lib.rs" }
                },
                {
                    "type": "redacted_thinking",
                    "data": "opaque"
                }
            ],
            "custom_inner": true
        },
        "custom_outer": 42
    });

    let msg: Message = serde_json::from_value(raw).unwrap();
    assert!(!msg.is_result());
    assert_eq!(msg.text(), Some("Hello world"));

    let Message::Assistant(assistant) = &msg else {
        panic!("expected AssistantMessage");
    };
    assert_eq!(assistant.message.role, "assistant");
    assert_eq!(
        assistant.message.model.as_deref(),
        Some("claude-sonnet-4-5")
    );
    assert_eq!(assistant.message.id.as_deref(), Some("msg_01"));
    assert_eq!(assistant.message.stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(
        assistant.message.extra.get("custom_inner"),
        Some(&json!(true))
    );
    assert_eq!(assistant.extra.get("custom_outer"), Some(&json!(42)));
    assert!(!assistant.extra.contains_key("type"));

    assert_eq!(assistant.message.content.len(), 4);
    assert!(matches!(
        &assistant.message.content[0],
        ContentBlock::Thinking { thinking, signature, .. }
        if thinking == "step by step" && signature.as_deref() == Some("sig-123")
    ));
    assert!(matches!(
        &assistant.message.content[1],
        ContentBlock::Text { text, extra }
        if text == "Hello world" && extra.contains_key("citations") && !extra.contains_key("type")
    ));
    assert!(matches!(
        &assistant.message.content[2],
        ContentBlock::ToolUse { id, name, input, .. }
        if id == "toolu_1" && name == "Read" && input["file_path"] == "src/lib.rs"
    ));
    assert!(matches!(
        &assistant.message.content[3],
        ContentBlock::Unknown(v) if v["type"] == "redacted_thinking" && v["data"] == "opaque"
    ));

    let encoded = serde_json::to_string(&msg).unwrap();
    let decoded: Message = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, msg);
}

#[test]
fn only_replayed_prompts_are_checkpoint_candidates() {
    let mut user = json!({
        "uuid":"u1","message":{"role":"user","content":"edit"},
    });
    let parse = |value: &Value| serde_json::from_value::<UserMessage>(value.clone()).unwrap();
    assert!(parse(&user).checkpoint_id().is_none());
    user["isReplay"] = json!(true);
    assert_eq!(parse(&user).checkpoint_id(), Some("u1"));
    user["parent_tool_use_id"] = json!("t");
    assert!(parse(&user).checkpoint_id().is_none());
    user["parent_tool_use_id"] = Value::Null;
    user["message"]["content"] = json!([{"type":"tool_result","tool_use_id":"t","content":"ok"}]);
    assert!(parse(&user).checkpoint_id().is_none());
}

#[test]
fn user_message_string_and_block_content() {
    let str_msg: Message = serde_json::from_value(json!({
        "type": "user",
        "session_id": "sess-3",
        "message": {
            "role": "user",
            "content": "ping"
        }
    }))
    .unwrap();
    assert_eq!(str_msg.text(), Some("ping"));
    let decoded: Message = serde_json::from_str(&serde_json::to_string(&str_msg).unwrap()).unwrap();
    assert_eq!(decoded, str_msg);

    let blocks_msg: Message = serde_json::from_value(json!({
        "type": "user",
        "parent_tool_use_id": "toolu_1",
        "tool_use_result": { "stdout": "ok" },
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "tool_result",
                    "tool_use_id": "toolu_1",
                    "content": [{ "type": "text", "text": "output" }],
                    "is_error": false
                },
                {
                    "type": "text",
                    "text": "follow up"
                }
            ]
        }
    }))
    .unwrap();
    assert_eq!(blocks_msg.text(), Some("follow up"));

    let Message::User(user) = &blocks_msg else {
        panic!("expected UserMessage");
    };
    assert_eq!(user.parent_tool_use_id.as_deref(), Some("toolu_1"));
    assert_eq!(user.tool_use_result, Some(json!({ "stdout": "ok" })));
    let decoded: Message =
        serde_json::from_str(&serde_json::to_string(&blocks_msg).unwrap()).unwrap();
    assert_eq!(decoded, blocks_msg);
}

#[test]
fn stream_event_preserves_event_payload() {
    let raw = json!({
        "type": "stream_event",
        "session_id": "sess-4",
        "uuid": "u-4",
        "parent_tool_use_id": "toolu_9",
        "event": {
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "hi" }
        }
    });

    let msg: Message = serde_json::from_value(raw).unwrap();
    assert!(!msg.is_result());
    assert_eq!(msg.text(), None);

    let Message::StreamEvent(ev) = &msg else {
        panic!("expected StreamEvent");
    };
    assert_eq!(ev.event["type"], "content_block_delta");
    assert_eq!(ev.text_delta(), Some("hi"));
    assert_eq!(ev.parent_tool_use_id.as_deref(), Some("toolu_9"));

    let decoded: Message = serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap();
    assert_eq!(decoded, msg);
}

#[test]
fn typed_result_usage_and_reasons_keep_raw_data_and_unknown_values() {
    let raw = json!({"type":"result","subtype":"success","session_id":"s","is_error":false,
        "origin":{"kind":"peer","from":"somewhere","senderTaskId":"t","future":7},
        "stop_reason":"end_turn","terminal_reason":"future_reason","api_error_status":429,
        "usage":{"output_tokens":10,"server_tool_use":{"web_search_requests":1}},
        "modelUsage":{"sonnet":{"inputTokens":12,"costUSD":0.001,"future":true}},
        "permission_denials":[{"tool_name":"Edit","tool_use_id":"u","tool_input":{}}],
        "deferred_tool_use":{"name":"Edit","id":"u","input":{}}
    });
    let msg = Message::try_from(raw.clone()).unwrap();
    assert_eq!(json!(msg), raw);
    let Message::Result(mut res) = msg else {
        panic!("expected result")
    };
    let origin = res.origin.as_ref().unwrap();
    assert_eq!(origin.kind, MessageOriginKind::Peer);
    assert_eq!(origin.sender_task_id.as_deref(), Some("t"));
    assert_eq!(origin.extra["future"], 7);
    assert_eq!(
        res.terminal_reason,
        Some(TerminalReason::Other("future_reason".into()))
    );
    assert_eq!(res.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(res.api_error_status, Some(429));
    let usage = res.typed_usage().unwrap().unwrap();
    assert_eq!(usage.input_tokens, None);
    assert_eq!(usage.server_tool_use.unwrap().web_search_requests, Some(1));
    let models = res.typed_model_usage().unwrap().unwrap();
    assert_eq!(models["sonnet"].input_tokens, Some(12));
    assert_eq!(models["sonnet"].cost_usd, Some(0.001));
    assert_eq!(models["sonnet"].extra["future"], true);
    assert_eq!(
        res.permission_denials().unwrap().unwrap()[0].tool_use_id,
        "u"
    );
    assert_eq!(res.deferred_tool_use().unwrap().unwrap().name, "Edit");
    res.model_usage = Some(json!({"sonnet":{"costUSD":"bad"}}));
    assert!(matches!(res.typed_model_usage(), Err(Error::Protocol(_))));
}

#[test]
fn server_tool_blocks_round_trip_without_becoming_host_calls() {
    let raw = json!([
        {"type":"server_tool_use","name":"advisor","input":{},"id":"s","extra_flag":true},
        {"type":"advisor_tool_result","tool_use_id":"s","content":{"type":"response"},"new":1},
        {"type":"web_search_tool_result","tool_use_id":"w","content":[{"title":"x"}]}
    ]);
    let blocks: Vec<ContentBlock> = serde_json::from_value(raw.clone()).unwrap();
    assert!(matches!(&blocks[0],ContentBlock::ServerToolUse { id,.. } if id=="s"));
    assert!(
        matches!(&blocks[1],ContentBlock::ServerToolResult(b) if b.kind=="advisor_tool_result" && b.tool_use_id=="s")
    );
    assert!(matches!(&blocks[2],ContentBlock::ServerToolResult(b) if b.content[0]["title"]=="x"));
    assert_eq!(json!(blocks), raw);
    assert!(
        serde_json::from_value::<ContentBlock>(json!({"type":"advisor_tool_result","content":{}}))
            .is_err()
    );
}

#[test]
fn result_message_success_and_error() {
    let success_raw = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "session_id": "sess-5",
        "duration_ms": 1200,
        "duration_api_ms": 950,
        "num_turns": 2,
        "total_cost_usd": 0.0125,
        "usage": { "input_tokens": 100, "output_tokens": 50 },
        "result": "All done",
        "structured_output": { "ok": true },
        "modelUsage": { "claude-sonnet-4-5": { "costUSD": 0.0125 } },
        "permission_denials": []
    });

    let msg: Message = serde_json::from_value(success_raw).unwrap();
    assert!(msg.is_result());
    assert_eq!(msg.text(), Some("All done"));

    let Message::Result(res) = &msg else {
        panic!("expected ResultMessage");
    };
    assert_eq!(res.subtype, "success");
    assert!(!res.is_error);
    assert_eq!(res.num_turns, Some(2));
    assert_eq!(res.total_cost_usd, Some(0.0125));
    assert!(res.model_usage.is_some());
    assert!(res.extra.contains_key("permission_denials"));

    let encoded = serde_json::to_value(&msg).unwrap();
    assert!(encoded.get("modelUsage").is_some());
    let decoded: Message = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, msg);

    let err_raw = json!({
        "type": "result",
        "subtype": "error_during_execution",
        "is_error": true,
        "session_id": "sess-5",
        "duration_ms": 50,
        "duration_api_ms": 0,
        "num_turns": 0,
        "errors": ["boom"]
    });
    let err_msg: Message = serde_json::from_value(err_raw).unwrap();
    assert!(err_msg.is_result());
    assert_eq!(err_msg.text(), None);
    let Message::Result(err_res) = err_msg else {
        panic!("expected ResultMessage");
    };
    assert!(err_res.is_error);
    assert_eq!(err_res.errors, Some(vec!["boom".to_owned()]));
}

#[test]
fn unknown_message_type_preserved_verbatim() {
    let raw = json!({
        "type": "future_protocol_event",
        "nested": { "a": 1 }
    });
    let msg: Message = serde_json::from_value(raw.clone()).unwrap();
    assert!(!msg.is_result());
    assert_eq!(msg.text(), None);
    assert_eq!(msg, Message::Unknown(raw.clone()));
    assert_eq!(serde_json::to_value(&msg).unwrap(), raw);
}

#[test]
fn malformed_known_frames_return_error() {
    let cases = [
        json!(null),
        json!({ "type": 2 }),
        json!({ "type": "assistant", "message": { "content": [false] } }),
        json!({ "type": "system" }),
        json!({ "type": "assistant", "message": "corrupt" }),
        json!({ "type": "assistant", "message": { "role": "assistant" } }),
        json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{ "type": "tool_use", "id": "toolu_1" }]
            }
        }),
        json!({ "type": "user", "message": { "role": "user", "content": 123 } }),
        json!({ "type": "stream_event" }),
        json!({ "type": "result", "subtype": "success" }),
        json!({ "type": "rate_limit_event" }),
        json!({ "type": "rate_limit_event", "rate_limit_info": {} }),
        json!({ "type": "rate_limit_event", "rate_limit_info": { "status": 42 } }),
        json!({ "type": "conversation_reset", "trigger": 99 }),
        json!({ "type": "conversation_reset", "new_conversation_id": false }),
        json!({ "type": "tool_progress", "tool_use_id": "t1" }),
        json!({ "type": "tool_use_summary", "preceding_tool_use_ids": ["t1"] }),
        json!({ "type": "auth_status", "output": [] }),
        json!({ "type": "prompt_suggestion", "suggestion": 123 }),
    ];

    for case in cases {
        let parsed = serde_json::from_value::<Message>(case.clone());
        assert!(
            parsed.is_err(),
            "expected error for malformed frame: {case}"
        );
    }
}

#[test]
fn rate_limit_event_camel_case_snake_case_unknown_and_roundtrip() {
    let camel_raw = json!({
        "type": "rate_limit_event",
        "uuid": "rl-1",
        "session_id": "sess-rl",
        "rate_limit_info": {
            "status": "allowed_warning",
            "resetsAt": 1771606800,
            "rateLimitType": "five_hour",
            "utilization": 0.85,
            "overageStatus": "rejected",
            "overageResetsAt": 1771693200,
            "overageDisabledReason": "org_level_disabled",
            "isUsingOverage": false,
            "surpassedThreshold": 0.75,
            "future_limit_metric": "extra"
        },
        "future_outer": 7
    });

    let msg: Message = serde_json::from_value(camel_raw).unwrap();
    assert!(!msg.is_result());
    assert_eq!(msg.text(), None);
    assert_eq!(msg.session_id(), Some("sess-rl"));

    let Message::RateLimitEvent(ev) = &msg else {
        panic!("expected RateLimitEvent");
    };
    assert_eq!(ev.uuid.as_deref(), Some("rl-1"));
    assert_eq!(ev.rate_limit_info.status, RateLimitStatus::AllowedWarning);
    assert_eq!(ev.rate_limit_info.resets_at, Some(1771606800));
    assert_eq!(
        ev.rate_limit_info.rate_limit_type,
        Some(RateLimitType::FiveHour)
    );
    assert_eq!(ev.rate_limit_info.utilization, Some(0.85));
    assert_eq!(
        ev.rate_limit_info.overage_status,
        Some(RateLimitStatus::Rejected)
    );
    assert_eq!(ev.rate_limit_info.overage_resets_at, Some(1771693200));
    assert_eq!(
        ev.rate_limit_info.overage_disabled_reason.as_deref(),
        Some("org_level_disabled")
    );
    assert_eq!(ev.rate_limit_info.is_using_overage, Some(false));
    assert_eq!(ev.rate_limit_info.surpassed_threshold, Some(0.75));
    assert_eq!(
        ev.rate_limit_info.extra.get("future_limit_metric"),
        Some(&json!("extra"))
    );
    assert_eq!(ev.extra.get("future_outer"), Some(&json!(7)));
    assert!(!ev.extra.contains_key("type"));

    let encoded = serde_json::to_value(&msg).unwrap();
    assert_eq!(encoded["type"], "rate_limit_event");
    assert_eq!(encoded["rate_limit_info"]["resetsAt"], 1771606800);
    assert_eq!(encoded["rate_limit_info"]["rateLimitType"], "five_hour");
    assert_eq!(encoded["rate_limit_info"]["isUsingOverage"], false);
    let decoded: Message = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, msg);

    // Snake_case aliases + unknown enum values + minimal optional fields.
    let snake_raw = json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "soft_throttle",
            "resets_at": 1771609999,
            "rate_limit_type": "seven_day_cowork",
            "overage_status": "allowed"
        }
    });
    let snake_msg: Message = serde_json::from_value(snake_raw).unwrap();
    let Message::RateLimitEvent(snake_ev) = &snake_msg else {
        panic!("expected RateLimitEvent");
    };
    assert_eq!(
        snake_ev.rate_limit_info.status,
        RateLimitStatus::Other("soft_throttle".to_owned())
    );
    assert_eq!(snake_ev.rate_limit_info.status.as_str(), "soft_throttle");
    assert_eq!(
        snake_ev.rate_limit_info.rate_limit_type,
        Some(RateLimitType::Other("seven_day_cowork".to_owned()))
    );
    assert_eq!(
        snake_ev.rate_limit_info.overage_status,
        Some(RateLimitStatus::Allowed)
    );
    assert!(snake_ev.rate_limit_info.utilization.is_none());
    assert!(snake_ev.uuid.is_none());

    let roundtrip: Message =
        serde_json::from_str(&serde_json::to_string(&snake_msg).unwrap()).unwrap();
    assert_eq!(roundtrip, snake_msg);
}

#[test]
fn conversation_reset_top_level_and_system_variants_roundtrip() {
    let top_level_raw = json!({
        "type": "conversation_reset",
        "session_id": "sess-old",
        "new_conversation_id": "sess-new",
        "trigger": "clear",
        "user_message_uuid": "user-clear-1",
        "timestamp": "2026-12-31T09:00:00Z",
        "uuid": "reset-1",
        "reason_code": "manual_clear"
    });

    let msg: Message = serde_json::from_value(top_level_raw).unwrap();
    assert_eq!(msg.session_id(), Some("sess-old"));
    let Message::ConversationReset(reset) = &msg else {
        panic!("expected ConversationReset");
    };
    assert_eq!(reset.new_conversation_id.as_deref(), Some("sess-new"));
    assert_eq!(reset.trigger, Some(ConversationResetTrigger::Clear));
    assert_eq!(reset.user_message_uuid.as_deref(), Some("user-clear-1"));
    assert_eq!(reset.timestamp.as_deref(), Some("2026-12-31T09:00:00Z"));
    assert_eq!(reset.uuid.as_deref(), Some("reset-1"));
    assert_eq!(reset.extra.get("reason_code"), Some(&json!("manual_clear")));
    assert!(!reset.extra.contains_key("type"));

    let encoded = serde_json::to_string(&msg).unwrap();
    let decoded: Message = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, msg);

    // System-wrapped conversation_reset with an unknown future trigger.
    let system_raw = json!({
        "type": "system",
        "subtype": "conversation_reset",
        "session_id": "sess-old",
        "new_conversation_id": "sess-plan",
        "trigger": "future_reset_trigger",
        "extra_flag": true
    });
    let sys_msg: Message = serde_json::from_value(system_raw).unwrap();
    let Message::System(sys) = &sys_msg else {
        panic!("expected SystemMessage");
    };
    let typed = sys.typed().unwrap();
    assert_eq!(typed.subtype(), "conversation_reset");
    assert_eq!(typed.session_id(), Some("sess-old"));
    let SystemEvent::ConversationReset(sys_reset) = &typed else {
        panic!("expected SystemEvent::ConversationReset");
    };
    assert_eq!(sys_reset.new_conversation_id.as_deref(), Some("sess-plan"));
    assert_eq!(
        sys_reset.trigger,
        Some(ConversationResetTrigger::Other(
            "future_reset_trigger".to_owned()
        ))
    );
    assert_eq!(sys_reset.extra.get("extra_flag"), Some(&json!(true)));

    let typed_roundtrip: SystemEvent =
        serde_json::from_value(serde_json::to_value(&typed).unwrap()).unwrap();
    assert_eq!(typed_roundtrip, typed);
    let back_to_sys = SystemMessage::try_from(typed.clone()).unwrap();
    assert_eq!(back_to_sys, *sys);
}

#[test]
fn tool_progress_summary_auth_status_and_prompt_suggestion_roundtrip() {
    let progress_raw = json!({
        "type": "tool_progress",
        "tool_use_id": "toolu_1",
        "tool_name": "Bash",
        "parent_tool_use_id": null,
        "elapsed_time_seconds": 12.5,
        "task_id": "task-1",
        "uuid": "tp-1",
        "session_id": "sess-tp",
        "heartbeat": true
    });
    let progress_msg: Message = serde_json::from_value(progress_raw).unwrap();
    let Message::ToolProgress(tp) = &progress_msg else {
        panic!("expected ToolProgress");
    };
    assert_eq!(tp.tool_use_id, "toolu_1");
    assert_eq!(tp.tool_name, "Bash");
    assert_eq!(tp.elapsed_time_seconds, 12.5);
    assert_eq!(tp.task_id.as_deref(), Some("task-1"));
    assert_eq!(tp.extra.get("heartbeat"), Some(&json!(true)));
    assert_eq!(
        serde_json::from_str::<Message>(&serde_json::to_string(&progress_msg).unwrap()).unwrap(),
        progress_msg
    );

    let summary_raw = json!({
        "type": "tool_use_summary",
        "summary": "Read 2 files",
        "preceding_tool_use_ids": ["toolu_1", "toolu_2"],
        "uuid": "tus-1",
        "session_id": "sess-tp"
    });
    let summary_msg: Message = serde_json::from_value(summary_raw).unwrap();
    let Message::ToolUseSummary(summary) = &summary_msg else {
        panic!("expected ToolUseSummary");
    };
    assert_eq!(summary.summary, "Read 2 files");
    assert_eq!(summary.preceding_tool_use_ids, vec!["toolu_1", "toolu_2"]);
    assert_eq!(
        serde_json::from_str::<Message>(&serde_json::to_string(&summary_msg).unwrap()).unwrap(),
        summary_msg
    );

    let auth_raw = json!({
        "type": "auth_status",
        "isAuthenticating": true,
        "output": ["Opening browser..."],
        "uuid": "auth-1",
        "session_id": "sess-auth"
    });
    let auth_msg: Message = serde_json::from_value(auth_raw).unwrap();
    let Message::AuthStatus(auth) = &auth_msg else {
        panic!("expected AuthStatus");
    };
    assert!(auth.is_authenticating);
    assert_eq!(auth.output, vec!["Opening browser..."]);
    let auth_encoded = serde_json::to_value(&auth_msg).unwrap();
    assert_eq!(auth_encoded["isAuthenticating"], true);
    assert_eq!(
        serde_json::from_value::<Message>(auth_encoded).unwrap(),
        auth_msg
    );

    let auth_snake: Message = serde_json::from_value(json!({
        "type": "auth_status",
        "is_authenticating": false,
        "error": "expired"
    }))
    .unwrap();
    assert!(matches!(
        auth_snake,
        Message::AuthStatus(AuthStatusMessage {
            is_authenticating: false,
            error: Some(ref err),
            ..
        }) if err == "expired"
    ));

    let suggestion_raw = json!({
        "type": "prompt_suggestion",
        "suggestion": "Run cargo test",
        "uuid": "ps-1",
        "session_id": "sess-ps"
    });
    let suggestion_msg: Message = serde_json::from_value(suggestion_raw).unwrap();
    let Message::PromptSuggestion(ps) = &suggestion_msg else {
        panic!("expected PromptSuggestion");
    };
    assert_eq!(ps.suggestion, "Run cargo test");
    assert_eq!(
        serde_json::from_str::<Message>(&serde_json::to_string(&suggestion_msg).unwrap()).unwrap(),
        suggestion_msg
    );
}

#[test]
fn task_lifecycle_system_events_preserve_task_id_and_roundtrip() {
    // 1. task_started
    let started_raw = json!({
        "type": "system",
        "subtype": "task_started",
        "task_id": "task-42",
        "description": "Run background test suite",
        "uuid": "u-start",
        "session_id": "sess-task",
        "tool_use_id": "toolu_bg",
        "task_type": "local_bash",
        "workflow_name": "ci",
        "prompt": "cargo test",
        "run_id": "run-1",
        "subagent_type": "Explore",
        "parent_task_id": "task-0",
        "ambient": false,
        "depth": 1
    });
    let Message::System(started_sys) = serde_json::from_value(started_raw).unwrap() else {
        panic!("expected Message::System");
    };
    assert_eq!(started_sys.task_id(), Some("task-42"));
    assert_eq!(started_sys.uuid(), Some("u-start"));
    let started_ev = started_sys.typed().unwrap();
    assert_eq!(started_ev.task_id(), Some("task-42"));
    assert_eq!(started_ev.subtype(), "task_started");
    let SystemEvent::TaskStarted(started) = &started_ev else {
        panic!("expected TaskStarted");
    };
    assert_eq!(started.description, "Run background test suite");
    assert_eq!(started.tool_use_id.as_deref(), Some("toolu_bg"));
    assert_eq!(started.task_type.as_deref(), Some("local_bash"));
    assert_eq!(started.workflow_name.as_deref(), Some("ci"));
    assert_eq!(started.prompt.as_deref(), Some("cargo test"));
    assert_eq!(started.run_id.as_deref(), Some("run-1"));
    assert_eq!(started.subagent_type.as_deref(), Some("Explore"));
    assert_eq!(started.parent_task_id.as_deref(), Some("task-0"));
    assert_eq!(started.ambient, Some(false));
    assert_eq!(started.extra.get("depth"), Some(&json!(1)));
    assert_eq!(
        SystemMessage::try_from(started_ev.clone()).unwrap(),
        started_sys
    );
    assert_eq!(
        serde_json::from_value::<SystemEvent>(serde_json::to_value(&started_ev).unwrap()).unwrap(),
        started_ev
    );

    // 2. task_progress
    let progress_raw = json!({
        "type": "system",
        "subtype": "task_progress",
        "task_id": "task-42",
        "description": "Executing checks",
        "usage": {
            "total_tokens": 1250,
            "tool_uses": 3,
            "duration_ms": 4800,
            "cache_hits": 2
        },
        "uuid": "u-prog",
        "session_id": "sess-task",
        "tool_use_id": "toolu_bg",
        "last_tool_name": "Bash",
        "summary": "Running unit tests"
    });
    let Message::System(progress_sys) = serde_json::from_value(progress_raw).unwrap() else {
        panic!("expected Message::System");
    };
    assert_eq!(progress_sys.task_id(), Some("task-42"));
    let progress_ev = progress_sys.typed().unwrap();
    let SystemEvent::TaskProgress(progress) = &progress_ev else {
        panic!("expected TaskProgress");
    };
    assert_eq!(progress.usage.total_tokens, 1250);
    assert_eq!(progress.usage.tool_uses, 3);
    assert_eq!(progress.usage.duration_ms, 4800);
    assert_eq!(progress.usage.extra.get("cache_hits"), Some(&json!(2)));
    assert_eq!(progress.last_tool_name.as_deref(), Some("Bash"));
    assert_eq!(progress.summary.as_deref(), Some("Running unit tests"));
    assert_eq!(
        SystemMessage::try_from(progress_ev.clone()).unwrap(),
        progress_sys
    );

    // 3. task_updated
    let updated_raw = json!({
        "type": "system",
        "subtype": "task_updated",
        "task_id": "task-42",
        "session_id": "sess-task",
        "uuid": "u-upd",
        "patch": {
            "status": "killed",
            "description": "Stopped by user",
            "end_time": 1771606900000_u64,
            "total_paused_ms": 250,
            "is_backgrounded": true,
            "custom_patch": "ok"
        }
    });
    let Message::System(updated_sys) = serde_json::from_value(updated_raw).unwrap() else {
        panic!("expected Message::System");
    };
    assert_eq!(updated_sys.task_id(), Some("task-42"));
    let updated_ev = updated_sys.typed().unwrap();
    let SystemEvent::TaskUpdated(updated) = &updated_ev else {
        panic!("expected TaskUpdated");
    };
    assert_eq!(updated.patch.status, Some(TaskStatus::Killed));
    assert_eq!(updated.patch.end_time, Some(1771606900000));
    assert_eq!(updated.patch.total_paused_ms, Some(250));
    assert_eq!(updated.patch.is_backgrounded, Some(true));
    assert_eq!(updated.patch.extra.get("custom_patch"), Some(&json!("ok")));
    assert_eq!(
        SystemMessage::try_from(updated_ev.clone()).unwrap(),
        updated_sys
    );

    // 4. task_notification (both with optional usage/output_file and unknown status)
    let notif_raw = json!({
        "type": "system",
        "subtype": "task_notification",
        "task_id": "task-42",
        "status": "completed",
        "output_file": "/tmp/task-42.log",
        "summary": "All tests passed",
        "uuid": "u-done",
        "session_id": "sess-task",
        "tool_use_id": "toolu_bg",
        "usage": {
            "total_tokens": 2500,
            "tool_uses": 5,
            "duration_ms": 9100
        }
    });
    let Message::System(notif_sys) = serde_json::from_value(notif_raw).unwrap() else {
        panic!("expected Message::System");
    };
    assert_eq!(notif_sys.task_id(), Some("task-42"));
    let notif_ev = notif_sys.typed().unwrap();
    let SystemEvent::TaskNotification(notif) = &notif_ev else {
        panic!("expected TaskNotification");
    };
    assert_eq!(notif.status, TaskNotificationStatus::Completed);
    assert_eq!(notif.output_file.as_deref(), Some("/tmp/task-42.log"));
    assert_eq!(notif.summary, "All tests passed");
    assert_eq!(notif.usage.as_ref().map(|u| u.total_tokens), Some(2500));
    assert_eq!(
        SystemMessage::try_from(notif_ev.clone()).unwrap(),
        notif_sys
    );

    // Blank task_id still returns None on both SystemMessage::task_id() and SystemEvent::task_id().
    let blank_sys: SystemMessage = serde_json::from_value(json!({
        "subtype": "task_started",
        "task_id": "   ",
        "description": "blank"
    }))
    .unwrap();
    assert_eq!(blank_sys.task_id(), None);
    assert_eq!(blank_sys.typed().unwrap().task_id(), None);
}

#[test]
fn session_state_changed_and_compact_boundary_roundtrip() {
    for (wire, expected) in [
        ("idle", SessionState::Idle),
        ("running", SessionState::Running),
        ("requires_action", SessionState::RequiresAction),
        (
            "waiting_for_remote",
            SessionState::Other("waiting_for_remote".to_owned()),
        ),
    ] {
        let raw = json!({
            "type": "system",
            "subtype": "session_state_changed",
            "state": wire,
            "sdk_host_only": false,
            "uuid": "u-state",
            "session_id": "sess-state",
            "reason": "turn_lifecycle"
        });
        let Message::System(sys) = serde_json::from_value(raw).unwrap() else {
            panic!("expected Message::System");
        };
        let ev = sys.typed().unwrap();
        assert_eq!(ev.subtype(), "session_state_changed");
        let SystemEvent::SessionStateChanged(changed) = &ev else {
            panic!("expected SessionStateChanged");
        };
        assert_eq!(changed.state, expected);
        assert_eq!(changed.state.as_str(), wire);
        assert_eq!(changed.sdk_host_only, Some(false));
        assert_eq!(changed.extra.get("reason"), Some(&json!("turn_lifecycle")));
        assert_eq!(SystemMessage::try_from(ev.clone()).unwrap(), sys);
        assert_eq!(
            serde_json::from_value::<SystemEvent>(serde_json::to_value(&ev).unwrap()).unwrap(),
            ev
        );
    }

    let compact_raw = json!({
        "type": "system",
        "subtype": "compact_boundary",
        "session_id": "sess-compact",
        "uuid": "u-compact",
        "compact_metadata": {
            "trigger": "auto",
            "pre_tokens": 167189,
            "preserved_segment": { "head_uuid": "h-1", "tail_uuid": "t-1" },
            "custom_meta": 1
        }
    });
    let Message::System(compact_sys) = serde_json::from_value(compact_raw).unwrap() else {
        panic!("expected Message::System");
    };
    let compact_ev = compact_sys.typed().unwrap();
    let SystemEvent::CompactBoundary(cb) = &compact_ev else {
        panic!("expected CompactBoundary");
    };
    assert_eq!(cb.compact_metadata.trigger, CompactTrigger::Auto);
    assert_eq!(cb.compact_metadata.pre_tokens, 167189);
    assert!(cb.compact_metadata.preserved_segment.is_some());
    assert_eq!(
        cb.compact_metadata.extra.get("custom_meta"),
        Some(&json!(1))
    );
    assert_eq!(
        SystemMessage::try_from(compact_ev.clone()).unwrap(),
        compact_sys
    );

    // CamelCase aliases for compactMetadata / preTokens + unknown trigger.
    let camel_compact: SystemEvent = serde_json::from_value(json!({
        "type": "system",
        "subtype": "compact_boundary",
        "compactMetadata": {
            "trigger": "micro",
            "preTokens": 4096
        }
    }))
    .unwrap();
    let SystemEvent::CompactBoundary(cb_camel) = camel_compact else {
        panic!("expected CompactBoundary");
    };
    assert_eq!(
        cb_camel.compact_metadata.trigger,
        CompactTrigger::Other("micro".to_owned())
    );
    assert_eq!(cb_camel.compact_metadata.pre_tokens, 4096);
}

#[test]
fn init_status_api_retry_files_persisted_hooks_and_other_system_events() {
    // init
    let init_sys: SystemMessage = serde_json::from_value(json!({
        "subtype": "init",
        "session_id": "sess-init",
        "uuid": "u-init",
        "cwd": "/repo",
        "model": "claude-sonnet-4-6",
        "permissionMode": "default",
        "apiKeySource": "user",
        "claude_code_version": "2.1.358",
        "tools": ["Read", "Bash"],
        "mcp_servers": [{ "name": "demo", "status": "connected" }],
        "plugins": [{ "name": "helper", "path": "/plugins/helper" }],
        "future_init": true
    }))
    .unwrap();
    let init_ev = init_sys.typed().unwrap();
    let SystemEvent::Init(init) = &init_ev else {
        panic!("expected Init");
    };
    assert_eq!(init.permission_mode.as_deref(), Some("default"));
    assert_eq!(init.api_key_source.as_deref(), Some("user"));
    assert_eq!(init.mcp_servers.as_ref().map(Vec::len), Some(1));
    assert_eq!(init.plugins.as_ref().map(Vec::len), Some(1));
    assert_eq!(init.extra.get("future_init"), Some(&json!(true)));
    assert_eq!(SystemMessage::try_from(init_ev).unwrap(), init_sys);

    // status (including null status clearing)
    let status_sys: SystemMessage = serde_json::from_value(json!({
        "subtype": "status",
        "status": "compacting",
        "permissionMode": "plan",
        "session_id": "sess-init"
    }))
    .unwrap();
    let status_ev = status_sys.typed().unwrap();
    assert!(matches!(
        &status_ev,
        SystemEvent::Status(StatusMessage {
            status: Some(s),
            permission_mode: Some(pm),
            ..
        }) if s == "compacting" && pm == "plan"
    ));
    assert_eq!(SystemMessage::try_from(status_ev).unwrap(), status_sys);

    // api_retry with fractional delay and nullable error_status
    let retry_sys: SystemMessage = serde_json::from_value(json!({
        "subtype": "api_retry",
        "attempt": 2,
        "max_retries": 10,
        "retry_delay_ms": 555.87,
        "error_status": 429,
        "error": "rate_limit",
        "session_id": "sess-init"
    }))
    .unwrap();
    let retry_ev = retry_sys.typed().unwrap();
    let SystemEvent::ApiRetry(retry) = &retry_ev else {
        panic!("expected ApiRetry");
    };
    assert_eq!(retry.attempt, 2);
    assert_eq!(retry.max_retries, 10);
    assert_eq!(retry.retry_delay_ms, 555.87);
    assert_eq!(retry.error_status, Some(429));
    assert_eq!(retry.error.as_deref(), Some("rate_limit"));
    assert_eq!(SystemMessage::try_from(retry_ev).unwrap(), retry_sys);

    // files_persisted
    let files_sys: SystemMessage = serde_json::from_value(json!({
        "subtype": "files_persisted",
        "files": [{ "filename": "a.rs", "file_id": "f1" }],
        "failed": [{ "filename": "b.rs", "error": "denied" }],
        "processed_at": "2026-12-31T09:00:00Z"
    }))
    .unwrap();
    let files_ev = files_sys.typed().unwrap();
    let SystemEvent::FilesPersisted(fp) = &files_ev else {
        panic!("expected FilesPersisted");
    };
    assert_eq!(fp.files.len(), 1);
    assert_eq!(fp.failed.len(), 1);
    assert_eq!(SystemMessage::try_from(files_ev).unwrap(), files_sys);

    // hook_started, hook_progress, hook_response
    let hs: SystemEvent = serde_json::from_value(json!({
        "subtype": "hook_started",
        "hook_id": "h1",
        "hook_name": "lint",
        "hook_event": "PreToolUse"
    }))
    .unwrap();
    assert!(matches!(hs, SystemEvent::HookStarted(_)));

    let hp: SystemEvent = serde_json::from_value(json!({
        "subtype": "hook_progress",
        "hook_id": "h1",
        "hook_name": "lint",
        "hook_event": "PreToolUse",
        "stdout": "checking..."
    }))
    .unwrap();
    assert!(matches!(hp, SystemEvent::HookProgress(_)));

    let hr_sys: SystemMessage = serde_json::from_value(json!({
        "subtype": "hook_response",
        "hook_id": "h1",
        "hook_name": "lint",
        "hook_event": "PreToolUse",
        "exit_code": 0,
        "outcome": "success"
    }))
    .unwrap();
    let hr_ev = hr_sys.typed().unwrap();
    assert!(matches!(
        &hr_ev,
        SystemEvent::HookResponse(HookResponseMessage {
            outcome: HookOutcome::Success,
            exit_code: Some(0),
            ..
        })
    ));
    assert_eq!(SystemMessage::try_from(hr_ev).unwrap(), hr_sys);

    // elicitation_complete, local_command_output, post_turn_summary
    let elic: SystemEvent = serde_json::from_value(json!({
        "subtype": "elicitation_complete",
        "mcp_server_name": "github",
        "elicitation_id": "el-1"
    }))
    .unwrap();
    assert!(matches!(elic, SystemEvent::ElicitationComplete(_)));

    let local_cmd: SystemEvent = serde_json::from_value(json!({
        "subtype": "local_command_output",
        "content": "clean working tree"
    }))
    .unwrap();
    assert!(matches!(local_cmd, SystemEvent::LocalCommandOutput(_)));

    let pts_sys: SystemMessage = serde_json::from_value(json!({
        "subtype": "post_turn_summary",
        "summarizes_uuid": "turn-1",
        "title": "Added message types",
        "is_noteworthy": true
    }))
    .unwrap();
    let pts_ev = pts_sys.typed().unwrap();
    assert!(matches!(
        &pts_ev,
        SystemEvent::PostTurnSummary(PostTurnSummaryMessage {
            is_noteworthy: Some(true),
            ..
        })
    ));
    assert_eq!(SystemMessage::try_from(pts_ev).unwrap(), pts_sys);
}

#[test]
fn unknown_system_subtype_preserves_fields_and_roundtrips() {
    let raw = json!({
        "type": "system",
        "subtype": "update_started",
        "session_id": "sess-u",
        "uuid": "u-unk",
        "task_id": "bg-9",
        "nested": { "version": "2.2.0" }
    });
    let Message::System(sys) = serde_json::from_value(raw).unwrap() else {
        panic!("expected Message::System");
    };
    let ev = sys.typed().unwrap();
    assert_eq!(ev.subtype(), "update_started");
    assert_eq!(ev.session_id(), Some("sess-u"));
    assert_eq!(ev.uuid(), Some("u-unk"));
    assert_eq!(ev.task_id(), Some("bg-9"));
    assert!(matches!(&ev, SystemEvent::Unknown(inner) if inner == &sys));

    let encoded = serde_json::to_value(&ev).unwrap();
    assert_eq!(encoded["subtype"], "update_started");
    assert_eq!(encoded["nested"]["version"], "2.2.0");
    let decoded: SystemEvent = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, ev);
    assert_eq!(SystemMessage::try_from(ev).unwrap(), sys);
}

#[test]
fn malformed_new_messages_and_system_events_fail_without_leaking_secrets() {
    let secret = "sk-secret-token-do-not-leak";
    let malformed_system_frames = [
        json!({ "subtype": "task_started", "description": secret }),
        json!({ "subtype": "task_progress", "task_id": "t1", "description": secret }),
        json!({ "subtype": "task_updated", "task_id": "t1", "patch": secret }),
        json!({ "subtype": "task_notification", "task_id": "t1", "summary": secret }),
        json!({ "subtype": "session_state_changed", "detail": secret }),
        json!({ "subtype": "compact_boundary", "secret": secret }),
        json!({ "subtype": "api_retry", "attempt": "bad", "secret": secret }),
        json!({ "subtype": "hook_response", "hook_id": "h1", "hook_name": "n", "hook_event": "e", "secret": secret }),
        json!({ "subtype": "elicitation_complete", "mcp_server_name": secret }),
        json!({ "subtype": "local_command_output", "secret": secret }),
        json!({ "subtype": "conversation_reset", "trigger": 123, "secret": secret }),
        json!({ "subtype": "   ", "secret": secret }),
    ];

    for raw in malformed_system_frames {
        let sys: SystemMessage = serde_json::from_value(raw.clone()).unwrap();
        let err = sys.typed().unwrap_err();
        assert!(
            matches!(err, Error::Protocol(_)),
            "expected Protocol error for {raw}"
        );
        assert!(!format!("{err:?}").contains(secret));
        assert!(!err.to_string().contains(secret));
    }

    // SystemEvent::try_from(Value) rejects non-object, wrong type, missing subtype, non-string session_id.
    for bad in [
        json!(123),
        json!({ "type": "assistant", "subtype": "init" }),
        json!({ "type": "system" }),
        json!({ "type": "system", "subtype": "init", "session_id": 42 }),
    ] {
        let err = SystemEvent::try_from(bad.clone()).unwrap_err();
        assert!(
            matches!(err, Error::Protocol(_)),
            "expected Protocol error for {bad}"
        );
    }
}

#[test]
fn message_session_id_covers_unknown_frames() {
    let unknown: Message = serde_json::from_value(json!({
        "type": "future_event",
        "session_id": "sess-future"
    }))
    .unwrap();
    assert_eq!(unknown.session_id(), Some("sess-future"));
}

#[test]
fn result_message_user_message_uuids_roundtrip() {
    let raw = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "session_id": "sess-uuids",
        "result": "done",
        "user_message_uuid": "u-2",
        "user_message_uuids": ["u-1", "u-2"]
    });
    let msg: Message = serde_json::from_value(raw).unwrap();
    let Message::Result(res) = &msg else {
        panic!("expected ResultMessage");
    };
    assert_eq!(
        res.user_message_uuids,
        Some(vec!["u-1".to_owned(), "u-2".to_owned()])
    );
    assert!(!res.extra.contains_key("user_message_uuids"));
    assert_eq!(res.extra.get("user_message_uuid"), Some(&json!("u-2")));

    let encoded = serde_json::to_value(&msg).unwrap();
    assert_eq!(encoded["user_message_uuids"], json!(["u-1", "u-2"]));
    assert_eq!(serde_json::from_value::<Message>(encoded).unwrap(), msg);
}

#[test]
fn s12_system_events_roundtrip_and_preserve_unknown_fields() {
    let samples = [
        json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "session_id": "s1",
            "uuid": "u-bg",
            "tasks": [{
                "task_id": "t-1",
                "run_id": "r-1",
                "task_type": "local_agent",
                "subagent_type": "Explore",
                "description": "Scan repo",
                "parent_task_id": "t-0",
                "ambient": false,
                "accepts_messages": true
            }],
            "future_bg": 1
        }),
        json!({
            "type": "system",
            "subtype": "commands_changed",
            "session_id": "s1",
            "uuid": "u-cmd",
            "commands": [{
                "name": "review",
                "description": "Review diff",
                "argumentHint": "<path>",
                "aliases": ["rv"],
                "builtin": false,
                "future_cmd": "x"
            }]
        }),
        json!({
            "type": "system",
            "subtype": "control_request_progress",
            "session_id": "s1",
            "uuid": "u-crp",
            "request_id": "req_9",
            "status": "api_retry",
            "attempt": 1,
            "max_retries": 3,
            "retry_delay_ms": 250.5,
            "error_status": 529
        }),
        json!({
            "type": "system",
            "subtype": "thinking_tokens",
            "session_id": "s1",
            "uuid": "u-tt",
            "estimated_tokens": 1200,
            "estimated_tokens_delta": 150,
            "user_message_uuid": "um-1"
        }),
        json!({
            "type": "system",
            "subtype": "informational",
            "session_id": "s1",
            "uuid": "u-info",
            "content": "Hook feedback",
            "level": "warning",
            "tool_use_id": "toolu_1",
            "prevent_continuation": true,
            "tag": "hook"
        }),
        json!({
            "type": "system",
            "subtype": "notification",
            "session_id": "s1",
            "uuid": "u-notif",
            "key": "k1",
            "text": "Saved",
            "priority": "immediate",
            "color": "green",
            "timeout_ms": 3000
        }),
        json!({
            "type": "system",
            "subtype": "permission_denied",
            "session_id": "s1",
            "uuid": "u-pd",
            "tool_name": "Bash",
            "tool_use_id": "toolu_2",
            "agent_id": "ag-1",
            "decision_reason_type": "rule",
            "decision_reason": "deny rule",
            "message": "Blocked"
        }),
        json!({
            "type": "system",
            "subtype": "memory_recall",
            "session_id": "s1",
            "uuid": "u-mem",
            "mode": "synthesize",
            "memories": [{
                "path": "<synthesis:/repo>",
                "scope": "organization",
                "content": "Remember rule",
                "score": 0.9
            }]
        }),
        json!({
            "type": "system",
            "subtype": "plugin_install",
            "session_id": "s1",
            "uuid": "u-pi",
            "status": "installed",
            "name": "demo@market"
        }),
        json!({
            "type": "system",
            "subtype": "mirror_error",
            "session_id": "s1",
            "uuid": "u-me",
            "error": "append timed out",
            "key": {
                "projectKey": "proj",
                "sessionId": "s1",
                "subpath": "subagents/agent-1"
            }
        }),
        json!({
            "type": "system",
            "subtype": "model_refusal_fallback",
            "session_id": "s1",
            "uuid": "u-mrf",
            "trigger": "refusal",
            "direction": "retry",
            "scope": "local",
            "original_model": "m1",
            "fallback_model": "m2",
            "request_id": "req_a",
            "api_refusal_category": "cyber",
            "retracted_message_uuids": ["m-1"],
            "refused_user_message_uuid": "um-1",
            "content": "Retried on fallback"
        }),
        json!({
            "type": "system",
            "subtype": "model_refusal_no_fallback",
            "session_id": "s1",
            "uuid": "u-mrnf",
            "original_model": "m1",
            "request_id": null,
            "content": "No fallback configured"
        }),
        json!({
            "type": "system",
            "subtype": "worker_shutting_down",
            "session_id": "s1",
            "uuid": "u-wsd",
            "reason": "host_exit"
        }),
        json!({
            "type": "system",
            "subtype": "session_writes_lost",
            "session_id": "s1",
            "uuid": "u-swl",
            "error_code": "ENOSPC",
            "lost": ["transcript", "global_config"],
            "transcript_session_ids": ["s1"]
        }),
    ];

    for raw in samples {
        let Message::System(sys) = serde_json::from_value(raw.clone()).unwrap() else {
            panic!("expected SystemMessage for {raw}");
        };
        let typed = sys.typed().unwrap();
        assert_eq!(typed.subtype(), raw["subtype"].as_str().unwrap());
        assert_eq!(typed.session_id(), Some("s1"));
        assert_eq!(typed.uuid(), raw["uuid"].as_str());
        assert!(!matches!(typed, SystemEvent::Unknown(_)));

        let encoded = serde_json::to_value(&typed).unwrap();
        assert_eq!(
            serde_json::from_value::<SystemEvent>(encoded).unwrap(),
            typed
        );
        let roundtrip_sys = SystemMessage::try_from(typed).unwrap();
        // Skip null-optional comparison where skip_serializing_if omits null fields.
        assert_eq!(roundtrip_sys.typed().unwrap(), sys.typed().unwrap());
    }

    // Open enums accept unrecognized future wire values and init exposes capabilities.
    let future_info: SystemEvent = serde_json::from_value(json!({
        "subtype": "informational",
        "content": "hi",
        "level": "banner_v2"
    }))
    .unwrap();
    assert!(matches!(
        future_info,
        SystemEvent::Informational(InformationalMessage {
            level: InformationalLevel::Other(ref v),
            ..
        }) if v == "banner_v2"
    ));

    let init: SystemEvent = serde_json::from_value(json!({
        "subtype": "init",
        "capabilities": ["mcp_read_resource_v1", "reload_plugins_refuse_if_busy_v1"],
        "mcp_servers": [{"name": "s", "status": "connected", "source": "sdk"}],
        "plugins": [{"name": "p", "path": "/p", "version": "0.1.0"}]
    }))
    .unwrap();
    let SystemEvent::Init(init) = init else {
        panic!("expected Init");
    };
    assert_eq!(
        init.capabilities.as_deref(),
        Some(
            &[
                "mcp_read_resource_v1".to_owned(),
                "reload_plugins_refuse_if_busy_v1".to_owned()
            ][..]
        )
    );
    assert_eq!(init.mcp_servers.unwrap()[0].source.as_deref(), Some("sdk"));
    assert_eq!(init.plugins.unwrap()[0].version.as_deref(), Some("0.1.0"));

    // Malformed new system subtypes fail without leaking payload secrets.
    let secret = "sk-do-not-leak-s12";
    for bad in [
        json!({"subtype": "background_tasks_changed", "tasks": secret}),
        json!({"subtype": "commands_changed", "commands": secret}),
        json!({"subtype": "control_request_progress", "request_id": secret}),
        json!({"subtype": "thinking_tokens", "estimated_tokens": secret}),
        json!({"subtype": "informational", "content": secret}),
        json!({"subtype": "notification", "key": secret}),
        json!({"subtype": "permission_denied", "tool_name": secret}),
        json!({"subtype": "memory_recall", "mode": "select", "memories": secret}),
        json!({"subtype": "plugin_install", "name": secret}),
        json!({"subtype": "mirror_error", "error": secret}),
        json!({"subtype": "model_refusal_fallback", "trigger": secret}),
        json!({"subtype": "model_refusal_no_fallback", "original_model": secret}),
        json!({"subtype": "worker_shutting_down", "secret": secret}),
        json!({"subtype": "session_writes_lost", "error_code": secret}),
    ] {
        let sys: SystemMessage = serde_json::from_value(bad.clone()).unwrap();
        let err = sys.typed().unwrap_err();
        assert!(
            matches!(err, Error::Protocol(_)),
            "expected Protocol error for {bad}"
        );
        assert!(!format!("{err:?} {err}").contains(secret));
    }
}
