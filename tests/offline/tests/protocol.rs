//! Offline protocol integration tests against the standalone `mock-claude` binary.

use std::error::Error;
use std::future::pending;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, ContentBlock, HookEvent, HookOutput,
    Message, PermissionDecision, PermissionMode, UserContent, query,
};
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::timeout;

type TestResult = std::result::Result<(), Box<dyn Error>>;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn mock_options() -> ClaudeOptionsBuilder {
    ClaudeOptions::builder()
        .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
        .env_remove("CLAUDE_CODE_SIMPLE")
        .env_remove("MOCK_EDGE")
        .request_timeout(Duration::from_secs(5))
        .shutdown_timeout(Duration::from_secs(5))
}

async fn collect_stream<S>(mut stream: S) -> std::result::Result<Vec<Message>, Box<dyn Error>>
where
    S: Stream<Item = claude_agent_sdk::Result<Message>> + Unpin,
{
    timeout(TEST_TIMEOUT, async move {
        let mut messages = Vec::new();
        while let Some(item) = stream.next().await {
            messages.push(item?);
        }
        Ok::<Vec<Message>, Box<dyn Error>>(messages)
    })
    .await?
}

struct DropSignal(Option<oneshot::Sender<()>>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_scenario_preserves_all_frame_and_block_types() -> TestResult {
    let opts = mock_options().include_partial_messages(true).build();
    let stream = timeout(TEST_TIMEOUT, query("stream", opts)).await??;
    let messages = collect_stream(stream).await?;

    assert_eq!(messages.len(), 6, "expected 6 frames in stream scenario");

    match &messages[0] {
        Message::System(sys) => {
            assert_eq!(sys.subtype, "init");
            assert_eq!(sys.extra.get("future_field"), Some(&json!(42)));
        }
        other => panic!("expected System(init) frame, got: {other:?}"),
    }

    match &messages[1] {
        Message::StreamEvent(ev) => {
            assert_eq!(ev.event["type"], "content_block_delta");
            assert_eq!(ev.event["delta"]["type"], "text_delta");
            assert_eq!(ev.event["delta"]["text"], "hi");
        }
        other => panic!("expected StreamEvent frame, got: {other:?}"),
    }

    match &messages[2] {
        Message::Assistant(asst) => {
            assert_eq!(asst.message.content.len(), 3);
            assert!(matches!(
                &asst.message.content[0],
                ContentBlock::Text { text, .. } if text == "hi"
            ));
            assert!(matches!(
                &asst.message.content[1],
                ContentBlock::ToolUse { id, name, input, .. }
                if id == "t1" && name == "Read" && input["file_path"] == "demo"
            ));
            assert!(matches!(
                &asst.message.content[2],
                ContentBlock::Unknown(v) if v["type"] == "future_block" && v["x"] == 7
            ));
        }
        other => panic!("expected Assistant frame, got: {other:?}"),
    }

    match &messages[3] {
        Message::User(user) => {
            let UserContent::Blocks(blocks) = &user.message.content else {
                panic!(
                    "expected UserContent::Blocks, got: {:?}",
                    user.message.content
                );
            };
            assert!(blocks.iter().any(|block| matches!(
                block,
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == "t1" && content.as_ref().and_then(UserContent::text) == Some("ok")
            )));
        }
        other => panic!("expected User frame, got: {other:?}"),
    }

    match &messages[4] {
        Message::Unknown(val) => {
            assert_eq!(val["type"], "future_message");
            assert_eq!(val["data"], 123);
        }
        other => panic!("expected Unknown frame, got: {other:?}"),
    }

    match &messages[5] {
        Message::Result(res) => {
            assert_eq!(res.subtype, "success");
            assert!(!res.is_error);
            assert_eq!(res.result.as_deref(), Some("done"));
        }
        other => panic!("expected Result frame, got: {other:?}"),
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permissions_scenario_handles_allow_rewrite_and_deny() -> TestResult {
    let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>, Value)>::new()));
    let seen_cb = Arc::clone(&seen);

    let opts = mock_options()
        .can_use_tool(move |req| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                seen_cb.lock().unwrap().push((
                    req.tool_name.clone(),
                    req.tool_use_id.clone(),
                    req.input.clone(),
                ));
                match req.tool_name.as_str() {
                    "Read" => PermissionDecision::allow(),
                    "Write" => PermissionDecision::allow_with_input(json!({ "value": 2 })),
                    "Bash" => PermissionDecision::deny("blocked"),
                    other => PermissionDecision::deny(format!("unexpected tool: {other}")),
                }
            }
        })
        .build();

    let stream = timeout(TEST_TIMEOUT, query("permissions", opts)).await??;
    let messages = collect_stream(stream).await?;

    let result = messages
        .iter()
        .find_map(|m| match m {
            Message::Result(res) => Some(res),
            _ => None,
        })
        .ok_or("missing terminal Result message")?;
    assert_eq!(result.subtype, "success");
    assert!(!result.is_error);
    assert_eq!(result.result.as_deref(), Some("permissions-ok"));

    let recorded = seen.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            (
                "Read".to_owned(),
                Some("a".to_owned()),
                json!({ "value": 1 })
            ),
            (
                "Write".to_owned(),
                Some("b".to_owned()),
                json!({ "value": 1 })
            ),
            (
                "Bash".to_owned(),
                Some("c".to_owned()),
                json!({ "value": 1 })
            ),
        ]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_scenario_dispatches_pre_and_post_tool_use() -> TestResult {
    let seen = Arc::new(Mutex::new(Vec::<(
        Option<HookEvent>,
        Option<String>,
        Option<String>,
        Option<Value>,
    )>::new()));

    let seen_pre = Arc::clone(&seen);
    let seen_post = Arc::clone(&seen);

    let opts = mock_options()
        .hook(HookEvent::PreToolUse, Some("Bash"), move |req| {
            let seen_pre = Arc::clone(&seen_pre);
            async move {
                seen_pre.lock().unwrap().push((
                    req.hook_event(),
                    req.tool_name().map(str::to_owned),
                    req.effective_tool_use_id().map(str::to_owned),
                    req.tool_input().cloned(),
                ));
                HookOutput::deny("policy")
            }
        })
        .hook(HookEvent::PostToolUse, Some("Read"), move |req| {
            let seen_post = Arc::clone(&seen_post);
            async move {
                seen_post.lock().unwrap().push((
                    req.hook_event(),
                    req.tool_name().map(str::to_owned),
                    req.effective_tool_use_id().map(str::to_owned),
                    req.tool_input().cloned(),
                ));
                HookOutput::additional_context(HookEvent::PostToolUse, "observed")
            }
        })
        .build();

    let stream = timeout(TEST_TIMEOUT, query("hooks", opts)).await??;
    let messages = collect_stream(stream).await?;

    let result = messages
        .iter()
        .find_map(|m| match m {
            Message::Result(res) => Some(res),
            _ => None,
        })
        .ok_or("missing terminal Result message")?;
    assert_eq!(result.subtype, "success");
    assert!(!result.is_error);
    assert_eq!(result.result.as_deref(), Some("hooks-ok"));

    let recorded = seen.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            (
                Some(HookEvent::PreToolUse),
                Some("Bash".to_owned()),
                Some("h1".to_owned()),
                Some(json!({})),
            ),
            (
                Some(HookEvent::PostToolUse),
                Some("Read".to_owned()),
                Some("h2".to_owned()),
                Some(json!({})),
            ),
        ]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_scenario_cancels_pending_permission_and_recovers_next_turn() -> TestResult {
    let (started_tx, started_rx) = oneshot::channel::<()>();
    let (dropped_tx, dropped_rx) = oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let dropped_tx = Arc::new(Mutex::new(Some(dropped_tx)));
    let call_count = Arc::new(AtomicUsize::new(0));

    let started_cb = Arc::clone(&started_tx);
    let dropped_cb = Arc::clone(&dropped_tx);
    let count_cb = Arc::clone(&call_count);

    let opts = mock_options()
        .can_use_tool(move |req| {
            let started_cb = Arc::clone(&started_cb);
            let dropped_cb = Arc::clone(&dropped_cb);
            let count_cb = Arc::clone(&count_cb);
            async move {
                count_cb.fetch_add(1, Ordering::SeqCst);
                assert_eq!(req.tool_name, "Read");
                assert_eq!(req.input, json!({}));
                assert_eq!(req.tool_use_id.as_deref(), Some("wait"));

                let _guard = DropSignal(dropped_cb.lock().unwrap().take());
                if let Some(tx) = started_cb.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                pending::<PermissionDecision>().await
            }
        })
        .build();

    let client = timeout(TEST_TIMEOUT, ClaudeClient::connect(opts)).await??;
    timeout(TEST_TIMEOUT, client.send_message("interrupt")).await??;

    // Wait until the permission callback is actively running before interrupting.
    timeout(TEST_TIMEOUT, started_rx).await??;
    timeout(TEST_TIMEOUT, client.interrupt()).await??;

    // Confirm the cancelled permission callback future is dropped promptly.
    timeout(TEST_TIMEOUT, dropped_rx).await??;

    let first_turn = collect_stream(client.receive_response()).await?;
    let first_result = first_turn
        .iter()
        .find_map(|m| match m {
            Message::Result(res) => Some(res),
            _ => None,
        })
        .ok_or("missing Result message after interrupt")?;
    assert_eq!(first_result.subtype, "success");
    assert!(!first_result.is_error);
    assert_eq!(first_result.result.as_deref(), Some("interrupted"));

    // Verify the session remains healthy on a subsequent turn and no stale reply broke the protocol.
    timeout(TEST_TIMEOUT, client.send_message("after")).await??;
    let second_turn = collect_stream(client.receive_response()).await?;
    let second_result = second_turn
        .iter()
        .find_map(|m| match m {
            Message::Result(res) => Some(res),
            _ => None,
        })
        .ok_or("missing Result message for second turn")?;
    assert_eq!(second_result.subtype, "success");
    assert!(!second_result.is_error);
    assert_eq!(second_result.result.as_deref(), Some("echo:after"));
    assert_eq!(second_result.extra["turn"], 2);
    assert_eq!(call_count.load(Ordering::SeqCst), 1);

    timeout(TEST_TIMEOUT, client.close()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_scenario_routes_in_process_jsonrpc_request() -> TestResult {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_cb = Arc::clone(&seen);

    let opts = mock_options()
        .mcp_server("demo", move |msg| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                seen_cb.lock().unwrap().push(msg.clone());
                assert_eq!(msg["jsonrpc"], "2.0");
                assert_eq!(msg["method"], "ping");
                let id = msg["id"].clone();
                Ok(Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                })))
            }
        })
        .build();

    let stream = timeout(TEST_TIMEOUT, query("mcp", opts)).await??;
    let messages = collect_stream(stream).await?;

    let result = messages
        .iter()
        .find_map(|m| match m {
            Message::Result(res) => Some(res),
            _ => None,
        })
        .ok_or("missing terminal Result message")?;
    assert_eq!(result.subtype, "success");
    assert!(!result.is_error);
    assert_eq!(result.result.as_deref(), Some("mcp-ok"));

    let recorded = seen.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "ping"
        })]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_turn_conversation_controls_and_block_input() -> TestResult {
    let client = timeout(TEST_TIMEOUT, ClaudeClient::connect(mock_options().build())).await??;

    // Turn 1: plain &str input with default model and permission mode.
    timeout(TEST_TIMEOUT, client.send_message("hello")).await??;
    let turn1 = collect_stream(client.receive_response()).await?;
    assert_eq!(turn1.len(), 1);
    let Message::Result(res1) = &turn1[0] else {
        panic!("expected Result message on turn 1, got: {:?}", turn1[0]);
    };
    assert_eq!(res1.subtype, "success");
    assert!(!res1.is_error);
    assert_eq!(res1.session_id, "mock");
    assert_eq!(res1.duration_ms, Some(1));
    assert_eq!(res1.duration_api_ms, Some(1));
    assert_eq!(res1.num_turns, Some(1));
    assert_eq!(res1.result.as_deref(), Some("echo:hello"));
    assert_eq!(res1.extra.get("turn"), Some(&json!(1)));
    assert_eq!(res1.extra.get("model"), Some(&json!("default")));
    assert_eq!(res1.extra.get("mode"), Some(&json!("default")));

    // Update model and permission mode via control requests.
    timeout(TEST_TIMEOUT, client.set_model("sonnet")).await??;
    timeout(
        TEST_TIMEOUT,
        client.set_permission_mode(PermissionMode::Plan),
    )
    .await??;

    // Turn 2: owned String input reflects updated model and mode.
    timeout(TEST_TIMEOUT, client.send_message(String::from("second"))).await??;
    let turn2 = collect_stream(client.receive_response()).await?;
    assert_eq!(turn2.len(), 1);
    let Message::Result(res2) = &turn2[0] else {
        panic!("expected Result message on turn 2, got: {:?}", turn2[0]);
    };
    assert_eq!(res2.subtype, "success");
    assert!(!res2.is_error);
    assert_eq!(res2.result.as_deref(), Some("echo:second"));
    assert_eq!(res2.extra.get("turn"), Some(&json!(2)));
    assert_eq!(res2.extra.get("model"), Some(&json!("sonnet")));
    assert_eq!(res2.extra.get("mode"), Some(&json!("plan")));

    // Turn 3: Vec<ContentBlock> input consumed via the continuous receive_messages stream.
    let mut continuous = client.receive_messages();
    timeout(
        TEST_TIMEOUT,
        client.send_message(vec![
            ContentBlock::text("from-blocks"),
            ContentBlock::text("ignored-second"),
        ]),
    )
    .await??;

    let msg3 = timeout(TEST_TIMEOUT, continuous.next())
        .await?
        .ok_or("continuous message stream closed before turn 3 result")??;
    let Message::Result(res3) = msg3 else {
        panic!("expected Result message on turn 3, got: {msg3:?}");
    };
    assert_eq!(res3.subtype, "success");
    assert!(!res3.is_error);
    assert_eq!(res3.result.as_deref(), Some("echo:from-blocks"));
    assert_eq!(res3.extra.get("turn"), Some(&json!(3)));
    assert_eq!(res3.extra.get("model"), Some(&json!("sonnet")));
    assert_eq!(res3.extra.get("mode"), Some(&json!("plan")));
    drop(continuous);

    timeout(TEST_TIMEOUT, client.close()).await??;
    Ok(())
}

#[tokio::test]
async fn query_keeps_control_open_for_follow_up_and_hides_internal_state() -> TestResult {
    let options = mock_options()
        .env("MOCK_EDGE", "background")
        .wait_for_background_agents(true)
        .can_use_tool(|_| async { PermissionDecision::allow() })
        .build();
    let messages = collect_stream(query("delegate", options).await?).await?;
    assert_eq!(
        messages
            .iter()
            .filter_map(Message::text)
            .collect::<Vec<_>>(),
        ["first", "follow-up"]
    );
    assert!(
        !messages
            .iter()
            .any(|m| matches!(m, Message::System(e) if e.subtype == "session_state_changed"))
    );
    Ok(())
}

#[tokio::test]
async fn streaming_applies_backpressure_at_the_cli_acknowledgment_limit() -> TestResult {
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let input = futures_util::stream::iter(0..65).map(move |n| {
        count.fetch_add(1, Ordering::SeqCst);
        n.to_string()
    });
    let mut out =
        claude_agent_sdk::query_stream(input, mock_options().env("MOCK_EDGE", "burst").build())
            .await?;
    assert_eq!(
        timeout(TEST_TIMEOUT, out.next()).await?.unwrap()?.text(),
        Some("64")
    );
    assert_eq!(sent.load(Ordering::SeqCst), 64);
    let rest = collect_stream(out).await?;
    assert_eq!(rest[0].text(), Some("1"));
    Ok(())
}

#[tokio::test]
async fn streamed_input_handles_merged_results_and_preserves_ids() -> TestResult {
    use claude_agent_sdk::{QueryInput, UserMessage};
    let mut a = UserMessage::from("/literal");
    a.uuid = Some("known".into());
    a.extra.insert("client_composed".into(), json!(false));
    let input = QueryInput::stream(futures_util::stream::iter([a, UserMessage::from("@file")]));
    let warm = claude_agent_sdk::prewarm(
        mock_options()
            .env("MOCK_EDGE", "batch")
            .verbatim_prompts(true)
            .build(),
    )
    .await?;
    let messages = collect_stream(warm.query(input).await?).await?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text(), Some("combined"));
    Ok(())
}

#[tokio::test]
async fn streaming_waits_for_late_input_and_propagates_input_errors() -> TestResult {
    use claude_agent_sdk::{Error, QueryInput, query_stream};
    use futures_util::stream;
    let (send, recv) = oneshot::channel();
    let input = stream::iter(["first"]).chain(stream::once(async move { recv.await.unwrap() }));
    let mut out = query_stream(input, mock_options().build()).await?;
    assert_eq!(
        timeout(TEST_TIMEOUT, out.next()).await?.unwrap()?.text(),
        Some("echo:first")
    );
    send.send("second").unwrap();
    let rest = collect_stream(out).await?;
    assert_eq!(rest[0].text(), Some("echo:second"));
    let fail = QueryInput::try_stream(stream::iter([Err::<String, _>(Error::Protocol("input"))]));
    let mut out = query(fail, mock_options().build()).await?;
    assert!(matches!(
        out.next().await,
        Some(Err(Error::Protocol("input")))
    ));
    assert!(out.next().await.is_none());
    Ok(())
}
