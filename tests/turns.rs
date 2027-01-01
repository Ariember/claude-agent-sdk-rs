//! Response boundaries and callback lifetime over in-memory transports.

use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, CustomTransport, Error, HookEvent, HookOutput, Message,
    PermissionDecision, QueryInput, UserMessage, query, query_stream,
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
    sync::oneshot,
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(3);

struct Peer {
    reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    writer: tokio::io::WriteHalf<DuplexStream>,
}

impl Peer {
    fn new(stream: DuplexStream) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read),
            writer: write,
        }
    }

    async fn read_frame(&mut self) -> Option<Value> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).await.expect("peer read");
        if n == 0 {
            return None;
        }
        Some(serde_json::from_str(line.trim()).expect("valid JSON from SDK"))
    }

    async fn write_frame(&mut self, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("serialize frame");
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await.expect("peer write");
        self.writer.flush().await.expect("peer flush");
    }

    async fn write_raw(&mut self, raw: &[u8]) {
        self.writer.write_all(raw).await.expect("peer write raw");
        self.writer.flush().await.expect("peer flush raw");
    }

    async fn accept_initialize(&mut self, response: Value) -> Value {
        let init = self.read_frame().await.expect("initialize request");
        assert_eq!(init["type"], "control_request");
        assert_eq!(init["request"]["subtype"], "initialize");
        let id = init["request_id"].as_str().expect("request_id");
        self.write_frame(&json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": id,
                "response": response,
            }
        }))
        .await;
        init
    }

    async fn send_permission_and_expect_allow(&mut self, request_id: &str, tool_name: &str) {
        self.write_frame(&json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": tool_name,
                "input": {},
                "tool_use_id": request_id,
            }
        }))
        .await;
        let reply = self
            .read_frame()
            .await
            .expect("permission control_response before EOF");
        assert_eq!(reply["type"], "control_response");
        assert_eq!(reply["response"]["subtype"], "success");
        assert_eq!(reply["response"]["request_id"], request_id);
        assert_eq!(reply["response"]["response"]["behavior"], "allow");
    }

    async fn shutdown(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

fn transport_with<F, Fut>(handler: F) -> (CustomTransport, tokio::sync::oneshot::Receiver<()>)
where
    F: FnOnce(Peer) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (done_tx, done_rx) = oneshot::channel();
    let handler = Arc::new(Mutex::new(Some((handler, done_tx))));
    let transport = CustomTransport::new(move |_args| {
        let (sdk_side, peer_side) = tokio::io::duplex(64 * 1024);
        let (handler, done_tx) = handler
            .lock()
            .expect("handler lock")
            .take()
            .expect("transport opened once");
        tokio::spawn(async move {
            let peer = Peer::new(peer_side);
            handler(peer).await;
            let _ = done_tx.send(());
        });
        Ok(tokio::io::split(sdk_side))
    });
    (transport, done_rx)
}

fn result_frame(text: &str, uuids: &[&str]) -> Value {
    json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "session_id": "s1",
        "result": text,
        "user_message_uuids": uuids,
    })
}

fn hidden_state(state: &str) -> Value {
    json!({
        "type": "system",
        "subtype": "session_state_changed",
        "state": state,
        "sdk_host_only": true,
    })
}

#[tokio::test]
async fn controlled_query_accepts_more_input_and_controls_after_initial_result() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let first = peer.read_frame().await.unwrap();
        assert_eq!(first["message"]["content"], "one");
        peer.write_frame(&result_frame("first", &[first["uuid"].as_str().unwrap()]))
            .await;
        let control = peer.read_frame().await.unwrap();
        assert_eq!(
            control["request"],
            json!({"subtype":"set_model","model":"sonnet"})
        );
        peer.write_frame(&json!({"type":"control_response","response":{
            "subtype":"success","request_id":control["request_id"],"response":{}
        }}))
        .await;
        let second = peer.read_frame().await.unwrap();
        assert_eq!(second["message"]["content"], "two");
        peer.write_frame(&result_frame("second", &[second["uuid"].as_str().unwrap()]))
            .await;
        assert!(peer.read_frame().await.is_none());
    });
    let opts = ClaudeOptions::builder().custom_transport(transport).build();
    let mut run =
        claude_agent_sdk::query_controlled(QueryInput::stream(stream::iter(["one"])), opts)
            .await
            .unwrap();
    assert_eq!(run.next().await.unwrap().unwrap().text(), Some("first"));
    let control = run.client();
    let write = async {
        control.set_model("sonnet").await.unwrap();
        control.send_message("two").await.unwrap();
    };
    let (next, ()) = timeout(LIMIT, async { tokio::join!(run.next(), write) })
        .await
        .unwrap();
    assert_eq!(next.unwrap().unwrap().text(), Some("second"));
    run.close().await.unwrap();
    peer_done.await.unwrap();
}

#[tokio::test]
async fn claim_receipt_preserves_wire_values_and_exit_watch_does_not_retain_spare() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({"hooks_applied":true})).await;
        let claim = peer.read_frame().await.unwrap();
        assert_eq!(claim["request"]["subtype"], "claim_session");
        peer.write_frame(&json!({"type":"control_response","response":{
            "subtype":"success","request_id":claim["request_id"],"response":{
                "session_id":"new","parked_ms":150,"sdk_mcp_settled":false,"cwd":"project",
                "initialize":{"commands":[]},"future":1
            }
        }}))
        .await;
        assert!(peer.read_frame().await.is_none());
    });
    let spare = claude_agent_sdk::prewarm_spare(
        ClaudeOptions::builder().custom_transport(transport).build(),
    )
    .await
    .unwrap();
    let exited = spare.exited();
    let (warm, receipt) = spare
        .claim_with_receipt(".", Default::default())
        .await
        .unwrap();
    assert_eq!(receipt.session_id, "new");
    assert_eq!(receipt.parked_ms, Some(150));
    assert_eq!(receipt.sdk_mcp_settled, Some(false));
    assert_eq!(receipt.cwd, std::path::Path::new("project"));
    assert_eq!(receipt.extra["future"], 1);
    assert_eq!(receipt.initialize, Some(json!({"commands":[]})));
    let claimed_exit = warm.exited();
    let client = warm.into_client();
    assert_eq!(client.hooks_applied().unwrap(), Some(true));
    drop(client);
    timeout(LIMIT, exited).await.unwrap().unwrap();
    timeout(LIMIT, claimed_exit).await.unwrap().unwrap();
    peer_done.await.unwrap();
}

#[tokio::test]
async fn default_query_with_can_use_tool_keeps_stdin_open_for_background_agent() {
    let approval_seen = Arc::new(AtomicBool::new(false));
    let approval_flag = Arc::clone(&approval_seen);

    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let prompt = peer.read_frame().await.expect("prompt");
        let uuid = prompt["uuid"].as_str().expect("uuid").to_owned();

        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "agent-1",
            "task_type": "local_agent",
            "description": "background worker"
        }))
        .await;
        peer.write_frame(&result_frame("first", &[&uuid])).await;

        // With default Wait::FirstResult + can_use_tool, stdin must remain open
        // so the background agent's approval request still receives a reply.
        peer.send_permission_and_expect_allow("perm-bg", "Read")
            .await;

        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "agent-1",
            "status": "completed"
        }))
        .await;
        peer.write_frame(&json!({"type": "system", "subtype": "init"}))
            .await;
        peer.write_frame(&json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "s1",
            "origin": {"kind": "task-notification"},
            "user_message_uuids": [],
            "result": "follow-up"
        }))
        .await;
        peer.write_frame(&hidden_state("idle")).await;

        assert!(
            peer.read_frame().await.is_none(),
            "stdin should close once background work and session settle"
        );
        peer.shutdown().await;
    });

    let options = ClaudeOptions::builder()
        .custom_transport(transport)
        .idle_timeout(Duration::from_millis(400))
        .can_use_tool(move |_| {
            approval_flag.store(true, Ordering::SeqCst);
            async { PermissionDecision::allow() }
        })
        .build();

    let mut stream = timeout(LIMIT, query("delegate", options))
        .await
        .unwrap()
        .unwrap();
    let mut texts = Vec::new();
    while let Some(item) = timeout(LIMIT, stream.next()).await.unwrap() {
        let msg = item.unwrap();
        assert!(
            !matches!(&msg, Message::System(s) if s.subtype == "session_state_changed"),
            "hidden session_state_changed must not leak"
        );
        if let Some(text) = msg.text() {
            texts.push(text.to_owned());
        }
    }

    assert!(approval_seen.load(Ordering::SeqCst));
    assert_eq!(texts, ["first", "follow-up"]);
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn default_query_with_hook_keeps_stdin_open_without_session_state_and_ignores_shells() {
    let hook_called = Arc::new(AtomicUsize::new(0));
    let hook_counter = Arc::clone(&hook_called);

    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({"hooks_applied": true})).await;
        let prompt = peer.read_frame().await.expect("prompt");
        let uuid = prompt["uuid"].as_str().expect("uuid").to_owned();

        // A background shell does not keep default bidirectional query open,
        // but an active local_agent does.
        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "sh-1",
            "task_type": "local_bash"
        }))
        .await;
        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "ag-1",
            "task_type": "local_agent"
        }))
        .await;
        peer.write_frame(&result_frame("initial", &[&uuid])).await;

        let hook_request = |id: &str| {
            json!({
                "type": "control_request",
                "request_id": id,
                "request": {
                    "subtype": "hook_callback",
                    "callback_id": "hook_0",
                    "input": {"hook_event_name": "PreToolUse", "tool_name": "Read"}
                }
            })
        };
        peer.write_frame(&hook_request("hk-1")).await;
        let reply = peer.read_frame().await.expect("hook reply before EOF");
        assert_eq!(reply["response"]["subtype"], "success");
        assert_eq!(reply["response"]["request_id"], "hk-1");

        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "ag-1",
            "status": "completed"
        }))
        .await;
        // The terminal event wakes the parent. A control request in the
        // follow-up turn must still be answered before closing stdin.
        tokio::time::sleep(Duration::from_millis(10)).await;
        peer.write_frame(&hook_request("hk-2")).await;
        let reply = peer
            .read_frame()
            .await
            .expect("follow-up hook reply before EOF");
        assert_eq!(reply["response"]["subtype"], "success");
        assert_eq!(reply["response"]["request_id"], "hk-2");
        peer.write_frame(&result_frame("continued", &[])).await;
        // Shell sh-1 never completes and must not hold the connection.
        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let options = ClaudeOptions::builder()
        .custom_transport(transport)
        .idle_timeout(Duration::from_millis(400))
        .hook(HookEvent::PreToolUse, None, move |_| {
            hook_counter.fetch_add(1, Ordering::SeqCst);
            async { HookOutput::default() }
        })
        .build();

    let mut stream = timeout(LIMIT, query("go", options)).await.unwrap().unwrap();
    let mut results = Vec::new();
    while let Some(item) = timeout(LIMIT, stream.next()).await.unwrap() {
        let msg = item.unwrap();
        if let Message::Result(r) = msg {
            results.push(r.result.unwrap());
        }
    }
    assert_eq!(hook_called.load(Ordering::SeqCst), 2);
    assert_eq!(results, ["initial", "continued"]);
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn follow_up_approval_can_outlast_the_gap_even_after_an_early_idle() {
    for early_idle in [false, true] {
        let (transport, peer_done) =
            transport_with(move |mut peer| async move {
                peer.accept_initialize(json!({})).await;
                let prompt = peer.read_frame().await.unwrap();
                peer.write_frame(&json!({
                "type":"system","subtype":"task_started","task_id":"agent","task_type":"local_agent"
            })).await;
                peer.write_frame(&result_frame("first", &[prompt["uuid"].as_str().unwrap()]))
                    .await;
                if early_idle {
                    peer.write_frame(&hidden_state("idle")).await;
                }
                peer.write_frame(&json!({
                "type":"system","subtype":"task_notification","task_id":"agent","status":"completed"
            })).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                peer.send_permission_and_expect_allow("slow", "Read").await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                peer.write_frame(&result_frame("continued", &[])).await;
                assert!(peer.read_frame().await.is_none());
            });
        let options = ClaudeOptions::builder()
            .custom_transport(transport)
            .can_use_tool(|_| async {
                tokio::time::sleep(Duration::from_secs(4)).await;
                PermissionDecision::allow()
            })
            .background_wait_ceiling(Duration::from_secs(2))
            .build();
        let mut output = query("delegate", options).await.unwrap();
        let mut results = Vec::new();
        while let Some(item) = timeout(Duration::from_secs(10), output.next())
            .await
            .unwrap()
        {
            if let Message::Result(result) = item.unwrap() {
                results.push(result.result.unwrap());
            }
        }
        assert_eq!(results, ["first", "continued"]);
        peer_done.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn stateless_follow_up_ceiling_starts_when_the_last_agent_finishes() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let prompt = peer.read_frame().await.unwrap();
        peer.write_frame(&json!({
            "type":"system", "subtype":"task_started", "task_id":"workflow", "task_type":"local_workflow"
        })).await;
        peer.write_frame(&result_frame("first", &[prompt["uuid"].as_str().unwrap()]))
            .await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        peer.write_frame(&json!({
            "type":"system", "subtype":"task_updated", "task_id":"workflow", "patch":{"status":"completed"}
        })).await;
        let end = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(500)).await;
        peer.send_permission_and_expect_allow("after-agent", "Read")
            .await;
        assert!(peer.read_frame().await.is_none());
        assert_eq!(end.elapsed(), Duration::from_secs(2));
    });
    let options = ClaudeOptions::builder()
        .custom_transport(transport)
        .can_use_tool(|_| async { PermissionDecision::allow() })
        .background_wait_ceiling(Duration::from_secs(2))
        .build();
    let mut output = query_stream(stream::iter(["start"]), options)
        .await
        .unwrap();
    while let Some(item) = timeout(Duration::from_secs(12), output.next())
        .await
        .unwrap()
    {
        item.unwrap();
    }
    peer_done.await.unwrap();
}

#[tokio::test]
async fn long_lived_client_first_result_still_stops_at_first_result() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let prompt = peer.read_frame().await.expect("prompt");
        let uuid = prompt["uuid"].as_str().expect("uuid").to_owned();

        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "ag-1",
            "task_type": "local_agent"
        }))
        .await;
        peer.write_frame(&result_frame("first", &[&uuid])).await;

        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .idle_timeout(Duration::from_millis(400))
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .build(),
    )
    .await
    .unwrap();

    client.send_message("A").await.unwrap();
    let mut resp = client.receive_response();
    let mut msgs = Vec::new();
    while let Some(item) = timeout(LIMIT, resp.next()).await.unwrap() {
        msgs.push(item.unwrap());
    }
    assert!(
        matches!(msgs.last(), Some(Message::Result(r)) if r.result.as_deref() == Some("first"))
    );
    drop(resp);
    client.close().await.unwrap();
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn discarded_and_cancelled_command_lifecycle_finish_finite_query() {
    for (discard_before_result, state) in [
        (true, "discarded"),
        (false, "discarded"),
        (false, "cancelled"),
    ] {
        let (transport, peer_done) = transport_with(move |mut peer| async move {
            peer.accept_initialize(json!({})).await;
            let a = peer.read_frame().await.expect("prompt A");
            let b = peer.read_frame().await.expect("prompt B");
            let id_a = a["uuid"].as_str().unwrap().to_owned();
            let id_b = b["uuid"].as_str().unwrap().to_owned();

            let lifecycle = json!({
                "type": "command_lifecycle",
                "command_uuid": id_b,
                "state": state,
            });
            if discard_before_result {
                peer.write_frame(&lifecycle).await;
                peer.write_frame(&result_frame("only-a", &[&id_a])).await;
            } else {
                peer.write_frame(&result_frame("only-a", &[&id_a])).await;
                peer.write_frame(&lifecycle).await;
            }
            assert!(peer.read_frame().await.is_none());
            peer.shutdown().await;
        });

        let options = ClaudeOptions::builder()
            .custom_transport(transport)
            .idle_timeout(Duration::from_millis(250))
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .build();

        let mut stream = query_stream(stream::iter(["A", "B"]), options)
            .await
            .unwrap();
        let mut results = Vec::new();
        while let Some(item) = timeout(LIMIT, stream.next()).await.unwrap() {
            let msg = item.unwrap();
            if let Message::Result(r) = msg {
                results.push(r.result.unwrap());
            }
        }
        assert_eq!(results, ["only-a"]);
        timeout(LIMIT, peer_done).await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn single_discarded_prompt_without_result_finishes_cleanly() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&json!({
            "type": "command_lifecycle",
            "command_uuid": id_a,
            "state": "discarded",
        }))
        .await;
        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let options = ClaudeOptions::builder()
        .custom_transport(transport)
        .idle_timeout(Duration::from_millis(250))
        .build();
    let mut stream = query("A", options).await.unwrap();
    let mut count = 0;
    while let Some(item) = timeout(LIMIT, stream.next()).await.unwrap() {
        item.unwrap();
        count += 1;
    }
    assert_eq!(count, 1);
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn protocol_error_is_delivered_while_waiting_for_next_input() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&result_frame("A-ok", &[&id_a])).await;
        peer.write_raw(b"{not-valid-json\n").await;
        peer.shutdown().await;
    });

    let options = ClaudeOptions::builder()
        .custom_transport(transport)
        .idle_timeout(Duration::from_millis(160))
        .can_use_tool(|_| async { PermissionDecision::allow() })
        .build();

    let input = stream::iter([UserMessage::from("A")]).chain(stream::pending());
    let mut out = query(QueryInput::stream(input), options).await.unwrap();

    let first = timeout(LIMIT, out.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(first.text(), Some("A-ok"));

    let err = timeout(Duration::from_millis(400), out.next())
        .await
        .expect("protocol error must not be blocked while input is pending")
        .expect("expected error item")
        .unwrap_err();
    assert!(
        matches!(err, Error::Json { .. }),
        "got unexpected error: {err:?}"
    );
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn visible_events_and_eof_are_delivered_while_input_is_pending() {
    // 1. Visible event delivered while input is pending, then input sends B and finishes.
    let (tx, rx) = oneshot::channel::<UserMessage>();
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&result_frame("A-ok", &[&id_a])).await;
        peer.write_frame(&json!({"type": "system", "subtype": "status", "status": "notice"}))
            .await;
        let b = peer.read_frame().await.expect("prompt B");
        let id_b = b["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&result_frame("B-ok", &[&id_b])).await;
        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let input = stream::iter([UserMessage::from("A")])
        .chain(stream::once(async move { rx.await.unwrap() }));
    let mut out = query(
        QueryInput::stream(input),
        ClaudeOptions::builder()
            .custom_transport(transport)
            .idle_timeout(Duration::from_millis(200))
            .build(),
    )
    .await
    .unwrap();

    assert_eq!(
        timeout(LIMIT, out.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .text(),
        Some("A-ok")
    );
    let notice = timeout(LIMIT, out.next()).await.unwrap().unwrap().unwrap();
    assert!(matches!(notice, Message::System(s) if s.subtype == "status"));
    tx.send(UserMessage::from("B")).unwrap();
    assert_eq!(
        timeout(LIMIT, out.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .text(),
        Some("B-ok")
    );
    assert!(timeout(LIMIT, out.next()).await.unwrap().is_none());
    timeout(LIMIT, peer_done).await.unwrap().unwrap();

    // 2. Clean peer EOF while input is pending ends the stream instead of hanging.
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&result_frame("A-ok", &[&id_a])).await;
        peer.shutdown().await;
    });
    let input = stream::iter([UserMessage::from("A")]).chain(stream::pending());
    let mut out = query(
        QueryInput::stream(input),
        ClaudeOptions::builder()
            .custom_transport(transport)
            .idle_timeout(Duration::from_millis(200))
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(
        timeout(LIMIT, out.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .text(),
        Some("A-ok")
    );
    assert!(timeout(LIMIT, out.next()).await.unwrap().is_none());
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn empty_stream_handles_idle_and_resumed_deferred_tool_runs() {
    // 1. Empty stream with no active run closes cleanly without InvalidOption.
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });
    let mut out = query(
        QueryInput::stream(stream::empty::<UserMessage>()),
        ClaudeOptions::builder().custom_transport(transport).build(),
    )
    .await
    .unwrap();
    assert!(timeout(LIMIT, out.next()).await.unwrap().is_none());
    timeout(LIMIT, peer_done).await.unwrap().unwrap();

    // 2. Empty stream with resumes_deferred_tool waits for the resumed run and keeps stdin open.
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({"resumes_deferred_tool": true}))
            .await;
        peer.write_frame(&hidden_state("running")).await;
        peer.send_permission_and_expect_allow("resumed-perm", "Bash")
            .await;
        peer.write_frame(&json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "s1",
            "result": "resumed-ok"
        }))
        .await;
        peer.write_frame(&hidden_state("idle")).await;
        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });
    let mut out = query(
        QueryInput::stream(stream::empty::<UserMessage>()),
        ClaudeOptions::builder()
            .custom_transport(transport)
            .idle_timeout(Duration::from_millis(400))
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .build(),
    )
    .await
    .unwrap();
    let msg = timeout(LIMIT, out.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(msg.text(), Some("resumed-ok"));
    assert!(timeout(LIMIT, out.next()).await.unwrap().is_none());
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn wait_preserves_b_init_and_result_and_hidden_events_do_not_terminate_early() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();

        // Hidden running state before A's result must not end receive_response().
        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&result_frame("A", &[&id_a])).await;

        let b = peer.read_frame().await.expect("prompt B");
        let id_b = b["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&json!({"type": "system", "subtype": "init", "session_id": "s1"}))
            .await;
        peer.write_frame(&hidden_state("idle")).await;
        peer.write_frame(&result_frame("B", &[&id_b])).await;

        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .wait_for_background_agents(true)
            .idle_timeout(Duration::from_millis(400))
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .build(),
    )
    .await
    .unwrap();

    client.send_message("A").await.unwrap();
    let mut resp_a = client.receive_response();
    let first = timeout(LIMIT, resp_a.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first.text(), Some("A"));

    // Send B while A's response stream is still open and waiting on "running".
    client.send_message("B").await.unwrap();
    assert!(
        timeout(LIMIT, resp_a.next()).await.unwrap().is_none(),
        "A's response must stop before consuming B's init and result"
    );
    drop(resp_a);

    let mut resp_b = client.receive_response();
    let mut b_msgs = Vec::new();
    while let Some(item) = timeout(LIMIT, resp_b.next()).await.unwrap() {
        b_msgs.push(item.unwrap());
    }
    assert_eq!(b_msgs.len(), 2);
    assert!(matches!(&b_msgs[0], Message::System(s) if s.subtype == "init"));
    assert_eq!(b_msgs[1].text(), Some("B"));
    drop(resp_b);

    client.close().await.unwrap();
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn concurrent_send_wakes_parked_waiter_before_b_init() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&result_frame("A", &[&id_a])).await;

        let b = peer.read_frame().await.expect("prompt B");
        let id_b = b["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&json!({"type": "system", "subtype": "init", "session_id": "s1"}))
            .await;
        peer.write_frame(&result_frame("B", &[&id_b])).await;
        peer.write_frame(&hidden_state("idle")).await;

        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .wait_for_background_agents(true)
            .idle_timeout(Duration::from_millis(500))
            .build(),
    )
    .await
    .unwrap();

    client.send_message("A").await.unwrap();
    let mut resp_a = client.receive_response();
    assert_eq!(
        timeout(LIMIT, resp_a.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .text(),
        Some("A")
    );

    let sender = client.clone();
    let send_b = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        sender.send_message("B").await.unwrap();
    });

    assert!(timeout(LIMIT, resp_a.next()).await.unwrap().is_none());
    send_b.await.unwrap();
    drop(resp_a);

    let mut resp_b = client.receive_response();
    let mut b_msgs = Vec::new();
    while let Some(item) = timeout(LIMIT, resp_b.next()).await.unwrap() {
        b_msgs.push(item.unwrap());
    }
    assert_eq!(b_msgs.len(), 2);
    assert!(matches!(&b_msgs[0], Message::System(s) if s.subtype == "init"));
    assert_eq!(b_msgs[1].text(), Some("B"));
    drop(resp_b);

    client.close().await.unwrap();
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn distinguishes_background_follow_up_from_queued_user_prompt() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();
        let b = peer.read_frame().await.expect("prompt B");
        let id_b = b["uuid"].as_str().unwrap().to_owned();

        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&result_frame("A", &[&id_a])).await;

        // Before B runs, a background follow-up turn finishes and briefly emits idle.
        peer.write_frame(&json!({"type": "system", "subtype": "init", "session_id": "s1"}))
            .await;
        peer.write_frame(&json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "s1",
            "origin": {"kind": "task-notification"},
            "user_message_uuids": [],
            "result": "bg-follow-up"
        }))
        .await;
        peer.write_frame(&hidden_state("idle")).await;

        // Then B's own turn runs and finishes.
        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&json!({"type": "system", "subtype": "init", "session_id": "s1"}))
            .await;
        peer.write_frame(&result_frame("B", &[&id_b])).await;
        peer.write_frame(&hidden_state("idle")).await;

        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .wait_for_background_agents(true)
            .idle_timeout(Duration::from_millis(400))
            .build(),
    )
    .await
    .unwrap();

    client.send_message("A").await.unwrap();
    client.send_message("B").await.unwrap();

    // A stops at A's result because B is already queued.
    let mut resp_a = client.receive_response();
    let mut a_texts = Vec::new();
    while let Some(item) = timeout(LIMIT, resp_a.next()).await.unwrap() {
        if let Some(t) = item.unwrap().text() {
            a_texts.push(t.to_owned());
        }
    }
    assert_eq!(a_texts, ["A"]);
    drop(resp_a);

    // B's response must NOT terminate on the background follow-up result or its leftover idle;
    // it continues until B's own result and final idle.
    let mut resp_b = client.receive_response();
    let mut b_texts = Vec::new();
    while let Some(item) = timeout(LIMIT, resp_b.next()).await.unwrap() {
        if let Some(t) = item.unwrap().text() {
            b_texts.push(t.to_owned());
        }
    }
    assert_eq!(b_texts, ["bg-follow-up", "B"]);
    drop(resp_b);

    client.close().await.unwrap();
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn wait_surfaces_errors_and_eof_without_blocking() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();
        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&result_frame("A", &[&id_a])).await;
        peer.write_raw(b"corrupt\n").await;
        peer.shutdown().await;
    });

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .wait_for_background_agents(true)
            .idle_timeout(Duration::from_millis(400))
            .build(),
    )
    .await
    .unwrap();

    client.send_message("A").await.unwrap();
    let mut resp = client.receive_response();
    assert_eq!(
        timeout(LIMIT, resp.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .text(),
        Some("A")
    );
    let err = timeout(LIMIT, resp.next())
        .await
        .unwrap()
        .expect("expected error")
        .unwrap_err();
    assert!(matches!(err, Error::Json { .. }));
    drop(resp);
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test]
async fn list_background_tasks_excludes_foreground_task_started() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let a = peer.read_frame().await.expect("prompt A");
        let id_a = a["uuid"].as_str().unwrap().to_owned();

        peer.write_frame(&json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [{"task_id": "bg-1", "task_type": "local_bash", "description": "watcher"}]
        }))
        .await;
        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "fg-1",
            "task_type": "local_agent",
            "description": "foreground subagent"
        }))
        .await;
        peer.write_frame(&result_frame("A", &[&id_a])).await;
        peer.write_frame(&json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "fg-1",
            "status": "completed"
        }))
        .await;

        assert!(peer.read_frame().await.is_none());
        peer.shutdown().await;
    });

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .wait_for_background_agents(true)
            .idle_timeout(Duration::from_millis(400))
            .build(),
    )
    .await
    .unwrap();

    client.send_message("A").await.unwrap();
    let mut resp = client.receive_response();

    // First message: background_tasks_changed -> snapshot has bg-1.
    let first = timeout(LIMIT, resp.next()).await.unwrap().unwrap().unwrap();
    assert!(matches!(first, Message::System(s) if s.subtype == "background_tasks_changed"));
    assert_eq!(
        client
            .list_background_tasks()
            .iter()
            .map(|t| t.task_id.as_str())
            .collect::<Vec<_>>(),
        ["bg-1"]
    );

    // Second message: foreground task_started -> must NOT appear in list_background_tasks(),
    // yet wait logic still waits for fg-1's task_notification after A's result.
    let second = timeout(LIMIT, resp.next()).await.unwrap().unwrap().unwrap();
    assert!(matches!(second, Message::System(s) if s.subtype == "task_started"));
    assert_eq!(
        client
            .list_background_tasks()
            .iter()
            .map(|t| t.task_id.as_str())
            .collect::<Vec<_>>(),
        ["bg-1"]
    );

    let third = timeout(LIMIT, resp.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(third.text(), Some("A"));

    let fourth = timeout(LIMIT, resp.next()).await.unwrap().unwrap().unwrap();
    assert!(matches!(fourth, Message::System(s) if s.subtype == "task_notification"));
    assert!(timeout(LIMIT, resp.next()).await.unwrap().is_none());
    drop(resp);

    client.close().await.unwrap();
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn snapshot_only_agents_cannot_suspend_the_ceiling_or_hide_a_live_agent() {
    for (all, started, expected_secs) in [(false, false, 0), (true, false, 2), (false, true, 8)] {
        let (transport, peer_done) = transport_with(move |mut peer| async move {
            peer.accept_initialize(json!({})).await;
            let prompt = peer.read_frame().await.unwrap();
            peer.write_frame(&hidden_state("running")).await;
            if started {
                peer.write_frame(&json!({
                    "type":"system","subtype":"task_started","task_id":"live","task_type":"local_agent"
                })).await;
            }
            peer.write_frame(&json!({
                "type":"system","subtype":"background_tasks_changed",
                "tasks":[{"task_id":"observer","task_type":"local_agent"}]
            }))
            .await;
            peer.write_frame(&result_frame("first", &[prompt["uuid"].as_str().unwrap()]))
                .await;
            peer.write_frame(&hidden_state("idle")).await;
            if started {
                tokio::time::sleep(Duration::from_secs(8)).await;
                peer.write_frame(&json!({
                    "type":"system","subtype":"task_notification","task_id":"live","status":"completed"
                })).await;
            }
            assert!(peer.read_frame().await.is_none());
        });
        let options = ClaudeOptions::builder()
            .custom_transport(transport)
            .background_wait_ceiling(Duration::from_secs(2));
        let options = if all {
            options.wait_for_background_tasks(true)
        } else {
            options.wait_for_background_agents(true)
        };
        let client = ClaudeClient::connect(options.build()).await.unwrap();
        client.send_message("go").await.unwrap();
        let mut output = client.receive_response();
        let start = tokio::time::Instant::now();
        let mut results = Vec::new();
        while let Some(item) = timeout(Duration::from_secs(12), output.next())
            .await
            .unwrap()
        {
            if let Message::Result(result) = item.unwrap() {
                results.push(result.result.unwrap());
            }
        }
        assert_eq!(results, ["first"]);
        assert_eq!(start.elapsed(), Duration::from_secs(expected_secs));
        assert_eq!(client.list_background_tasks()[0].task_id, "observer");
        client.close().await.unwrap();
        peer_done.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn untyped_task_cannot_suspend_the_gap_even_if_ambient() {
    for (idle, ambient) in [
        (true, None),
        (false, None),
        (true, Some(true)),
        (false, Some(true)),
    ] {
        let (transport, peer_done) = transport_with(move |mut peer| async move {
            peer.accept_initialize(json!({})).await;
            let prompt = peer.read_frame().await.unwrap();
            peer.write_frame(&hidden_state("running")).await;
            let mut task = json!({"type":"system","subtype":"task_started","task_id":"unknown"});
            if let Some(value) = ambient {
                task["ambient"] = value.into();
            }
            peer.write_frame(&task).await;
            peer.write_frame(&result_frame("ready", &[prompt["uuid"].as_str().unwrap()]))
                .await;
            if idle {
                peer.write_frame(&hidden_state("idle")).await;
            }
            assert!(peer.read_frame().await.is_none());
        });
        let client = ClaudeClient::connect(
            ClaudeOptions::builder()
                .custom_transport(transport)
                .wait_for_background_agents(true)
                .background_wait_ceiling(Duration::from_secs(2))
                .build(),
        )
        .await
        .unwrap();
        client.send_message("start").await.unwrap();
        let mut response = client.receive_response();
        assert!(
            matches!(response.next().await, Some(Ok(Message::System(s))) if s.task_id() == Some("unknown"))
        );
        assert_eq!(
            response.next().await.unwrap().unwrap().text(),
            Some("ready")
        );
        let start = tokio::time::Instant::now();
        assert!(timeout(LIMIT, response.next()).await.unwrap().is_none());
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(if idle { 0 } else { 2 })
        );
        client.close().await.unwrap();
        peer_done.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn per_task_stop_preserves_a_workflow_until_individually_stopped() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        let init = peer.accept_initialize(json!({})).await;
        assert_eq!(init["request"]["perTaskStopAffordance"], true);
        let first = peer.read_frame().await.unwrap();
        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&json!({
            "type":"system","subtype":"task_started","task_id":"work","task_type":"local_workflow"
        }))
        .await;
        let interrupt = peer.read_frame().await.unwrap();
        assert_eq!(interrupt["request"], json!({"subtype":"interrupt"}));
        peer.write_frame(&json!({"type":"control_response","response":{
            "subtype":"success","request_id":interrupt["request_id"],
            "response":{"still_queued":[],"cancelled":[first["uuid"]]}
        }}))
        .await;
        peer.write_frame(&hidden_state("idle")).await;
        let next = peer.read_frame().await.unwrap();
        peer.write_frame(&result_frame("second", &[next["uuid"].as_str().unwrap()]))
            .await;
        let stop = peer.read_frame().await.unwrap();
        assert_eq!(
            stop["request"],
            json!({"subtype":"stop_task","task_id":"work"})
        );
        peer.write_frame(&json!({"type":"control_response","response":{
            "subtype":"success","request_id":stop["request_id"],"response":{}
        }}))
        .await;
        peer.write_frame(&json!({
            "type":"system","subtype":"task_notification","task_id":"work","status":"stopped"
        }))
        .await;
        assert!(peer.read_frame().await.is_none());
    });
    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .per_task_stop_affordance(true)
            .wait_for_background_agents(true)
            .background_wait_ceiling(Duration::from_secs(1))
            .build(),
    )
    .await
    .unwrap();
    client.send_message("first").await.unwrap();
    let mut first = client.receive_response();
    assert!(
        matches!(first.next().await, Some(Ok(Message::System(s))) if s.subtype == "task_started")
    );
    client.interrupt().await.unwrap();
    assert!(timeout(LIMIT, first.next()).await.unwrap().is_none());
    client.send_message("second").await.unwrap();
    let mut second = client.receive_response();
    assert_eq!(second.next().await.unwrap().unwrap().text(), Some("second"));
    assert!(timeout(LIMIT, second.next()).await.is_err());
    client.stop_task("work").await.unwrap();
    assert!(
        matches!(second.next().await, Some(Ok(Message::System(s))) if s.task_id() == Some("work"))
    );
    assert!(timeout(LIMIT, second.next()).await.unwrap().is_none());
    client.close().await.unwrap();
    peer_done.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn interrupted_result_finishes_in_either_ack_order_and_respects_stop_policy() {
    for (ack_first, preserve) in [(false, false), (true, false), (false, true), (true, true)] {
        let (transport, peer_done) = transport_with(move |mut peer| async move {
            peer.accept_initialize(json!({})).await;
            let first = peer.read_frame().await.unwrap();
            peer.write_frame(&hidden_state("running")).await;
            peer.write_frame(&json!({
                "type":"system","subtype":"task_started","task_id":"work","task_type":"local_agent"
            }))
            .await;
            let interrupt = peer.read_frame().await.unwrap();
            let ack = json!({"type":"control_response","response":{
                "subtype":"success","request_id":interrupt["request_id"],"response":{}
            }});
            let result = result_frame("stopped", &[first["uuid"].as_str().unwrap()]);
            let (a, b) = if ack_first {
                (ack, result)
            } else {
                (result, ack)
            };
            peer.write_frame(&a).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            peer.write_frame(&b).await;
            peer.write_frame(&hidden_state("idle")).await;
            let next = peer.read_frame().await.unwrap();
            peer.write_frame(&result_frame("next", &[next["uuid"].as_str().unwrap()]))
                .await;
            if preserve {
                tokio::time::sleep(Duration::from_secs(5)).await;
                peer.write_frame(&json!({"type":"system","subtype":"task_notification","task_id":"work","status":"completed"})).await;
            }
            assert!(peer.read_frame().await.is_none());
        });
        let client = ClaudeClient::connect(
            ClaudeOptions::builder()
                .custom_transport(transport)
                .per_task_stop_affordance(preserve)
                .background_wait_ceiling(Duration::from_secs(2))
                .wait_for_background_agents(true)
                .build(),
        )
        .await
        .unwrap();
        client.send_message("first").await.unwrap();
        let mut turn = client.receive_response();
        assert!(
            matches!(turn.next().await, Some(Ok(Message::System(s))) if s.subtype == "task_started")
        );
        let drain = async {
            assert_eq!(turn.next().await.unwrap().unwrap().text(), Some("stopped"));
            assert!(turn.next().await.is_none());
        };
        let (ack, ()) = timeout(LIMIT, async { tokio::join!(client.interrupt(), drain) })
            .await
            .unwrap();
        ack.unwrap();
        client.send_message("next").await.unwrap();
        let mut next = client.receive_response();
        assert_eq!(next.next().await.unwrap().unwrap().text(), Some("next"));
        if preserve {
            assert!(timeout(LIMIT, next.next()).await.is_err());
            assert!(
                matches!(next.next().await, Some(Ok(Message::System(s))) if s.task_id() == Some("work"))
            );
        }
        assert!(timeout(LIMIT, next.next()).await.unwrap().is_none());
        client.close().await.unwrap();
        peer_done.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn interrupt_ack_after_reader_drops_retires_only_the_old_agents() {
    let (release, ready) = oneshot::channel();
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let prompt = peer.read_frame().await.unwrap();
        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&json!({"type":"system", "subtype":"task_started",
            "task_type":"local_agent", "task_id":"old"}))
            .await;
        let interrupt = peer.read_frame().await.unwrap();
        peer.write_frame(&result_frame(
            "interrupted",
            &[prompt["uuid"].as_str().unwrap()],
        ))
        .await;
        ready.await.unwrap();
        peer.write_frame(&json!({"type":"control_response","response":{
            "subtype":"success","request_id":interrupt["request_id"],"response":{}
        }}))
        .await;
        let next = peer.read_frame().await.unwrap();
        peer.write_frame(&hidden_state("idle")).await;
        peer.write_frame(&json!({"type":"system", "subtype":"task_started",
            "task_type":"local_agent", "task_id":"new"}))
            .await;
        peer.write_frame(&result_frame("next", &[next["uuid"].as_str().unwrap()]))
            .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        peer.write_frame(&json!({"type":"system","subtype":"task_notification",
            "task_id":"new","status":"completed"}))
            .await;
        assert!(peer.read_frame().await.is_none());
    });
    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .wait_for_background_agents(true)
            .background_wait_ceiling(Duration::from_secs(2))
            .build(),
    )
    .await
    .unwrap();
    client.send_message("first").await.unwrap();
    let mut first = client.receive_response();
    assert!(matches!(first.next().await,Some(Ok(Message::System(s))) if s.task_id()==Some("old")));
    let read = async move {
        assert_eq!(
            first.next().await.unwrap().unwrap().text(),
            Some("interrupted")
        );
        drop(first);
        release.send(()).unwrap();
    };
    let (ack, ()) = tokio::join!(client.interrupt(), read);
    ack.unwrap();
    client.send_message("second").await.unwrap();
    let mut next = client.receive_response();
    assert!(matches!(next.next().await,Some(Ok(Message::System(s))) if s.task_id()==Some("new")));
    assert_eq!(next.next().await.unwrap().unwrap().text(), Some("next"));
    assert!(timeout(LIMIT, next.next()).await.is_err());
    assert!(matches!(next.next().await,Some(Ok(Message::System(s))) if s.task_id()==Some("new")));
    assert!(timeout(LIMIT, next.next()).await.unwrap().is_none());
    client.close().await.unwrap();
    peer_done.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn interrupt_between_turns_accepts_idle_once_even_before_ack() {
    for (idle_first, drain_first) in [(true, true), (false, true), (false, false)] {
        let (transport, peer_done) = transport_with(move |mut peer| async move {
            peer.accept_initialize(json!({})).await;
            let id = peer.read_frame().await.unwrap()["uuid"]
                .as_str()
                .unwrap()
                .to_owned();
            peer.write_frame(&hidden_state("running")).await;
            peer.write_frame(&json!({
                "type":"system","subtype":"task_started","task_id":"silent-stop","task_type":"local_agent"
            })).await;
            peer.write_frame(&result_frame("first", &[&id])).await;
            let request = peer.read_frame().await.unwrap();
            assert_eq!(request["request"]["subtype"], "interrupt");
            if idle_first {
                peer.write_frame(&hidden_state("idle")).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            peer.write_frame(&json!({"type":"control_response","response":{
                "subtype":"success","request_id":request["request_id"],"response":{}
            }}))
            .await;
            if !idle_first {
                peer.write_frame(&hidden_state("idle")).await;
            }
            let next = peer.read_frame().await.unwrap();
            peer.write_frame(&result_frame("second", &[next["uuid"].as_str().unwrap()]))
                .await;
            assert!(peer.read_frame().await.is_none());
        });
        let client = ClaudeClient::connect(
            ClaudeOptions::builder()
                .custom_transport(transport)
                .wait_for_background_agents(true)
                .build(),
        )
        .await
        .unwrap();
        client.send_message("first").await.unwrap();
        let mut first = client.receive_response();
        assert!(
            matches!(first.next().await, Some(Ok(Message::System(s))) if s.subtype == "task_started")
        );
        assert_eq!(first.next().await.unwrap().unwrap().text(), Some("first"));
        drop(first);
        if drain_first {
            let mut drain = client.receive_response();
            let (ack, idle) = timeout(LIMIT, async {
                tokio::join!(client.interrupt(), drain.next())
            })
            .await
            .unwrap();
            ack.unwrap();
            assert!(idle.is_none());
        } else {
            client.interrupt().await.unwrap();
        }
        client.send_message("second").await.unwrap();
        let mut second = client.receive_response();
        assert_eq!(second.next().await.unwrap().unwrap().text(), Some("second"));
        assert!(timeout(LIMIT, second.next()).await.unwrap().is_none());
        client.close().await.unwrap();
        peer_done.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_prompt_allows_late_result_and_respects_queue_receipt() {
    for (queued, late_result) in [(false, false), (false, true), (true, true)] {
        let (transport, peer_done) = transport_with(move |mut peer| async move {
            peer.accept_initialize(json!({})).await;
            let prompt = peer.read_frame().await.unwrap();
            let id = prompt["uuid"].as_str().unwrap();
            let request = peer.read_frame().await.unwrap();
            let survivors = if queued { vec![id] } else { vec![] };
            peer.write_frame(&json!({"type":"control_response","response":{
                "subtype":"success","request_id":request["request_id"],"response":{"still_queued":survivors}
            }})).await;
            peer.write_frame(&hidden_state("idle")).await;
            if late_result {
                tokio::time::sleep(Duration::from_secs(if queued { 7 } else { 1 })).await;
                peer.write_frame(&result_frame("late", &[id])).await;
            }
            assert!(peer.read_frame().await.is_none());
        });
        let client =
            ClaudeClient::connect(ClaudeOptions::builder().custom_transport(transport).build())
                .await
                .unwrap();
        client.send_message("work").await.unwrap();
        client.interrupt().await.unwrap();
        let mut response = client.receive_response();
        let first = timeout(Duration::from_secs(8), response.next())
            .await
            .unwrap();
        if late_result {
            assert_eq!(first.unwrap().unwrap().text(), Some("late"));
            assert!(response.next().await.is_none());
        } else {
            assert!(first.is_none());
        }
        client.close().await.unwrap();
        peer_done.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn ceiling_pauses_during_agent_decision_and_turn_then_bounds_idle_grace() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let prompt = peer.read_frame().await.unwrap();
        peer.write_frame(&hidden_state("running")).await;
        peer.write_frame(&result_frame("first", &[prompt["uuid"].as_str().unwrap()]))
            .await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        peer.write_frame(&json!({"type":"system","subtype":"task_started","task_id":"ag","task_type":"local_agent"})).await;
        tokio::time::sleep(Duration::from_secs(14)).await;
        peer.write_frame(&json!({"type":"system","subtype":"task_notification","task_id":"ag","status":"completed"})).await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        peer.write_frame(&hidden_state("requires_action")).await;
        tokio::time::sleep(Duration::from_secs(14)).await;
        peer.write_frame(&hidden_state("running")).await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        peer.write_frame(&json!({"type":"system","subtype":"init"}))
            .await;
        tokio::time::sleep(Duration::from_secs(14)).await;
        peer.write_frame(&hidden_state("idle")).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        peer.write_frame(&result_frame("follow-up", &[])).await;
        assert!(peer.read_frame().await.is_none());
    });
    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .wait_for_background_agents(true)
            .background_wait_ceiling(Duration::from_secs(10))
            .build(),
    )
    .await
    .unwrap();
    client.send_message("go").await.unwrap();
    let mut response = client.receive_response();
    let mut texts = Vec::new();
    while let Some(item) = response.next().await {
        if let Some(text) = item.unwrap().text() {
            texts.push(text.to_owned());
        }
    }
    assert_eq!(texts, ["first", "follow-up"]);
    client.close().await.unwrap();
    peer_done.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn ceiling_limits_only_the_gap_and_idle_grace_survives_a_disabled_ceiling() {
    for (open_turn, limit, expected) in [(false, 10, 10), (true, 10, 5), (true, 2, 2), (true, 0, 5)]
    {
        let (transport, peer_done) = transport_with(move |mut peer| async move {
            peer.accept_initialize(json!({})).await;
            let prompt = peer.read_frame().await.unwrap();
            peer.write_frame(&hidden_state("running")).await;
            peer.write_frame(&result_frame("first", &[prompt["uuid"].as_str().unwrap()]))
                .await;
            if open_turn {
                peer.write_frame(&json!({"type":"system","subtype":"init"}))
                    .await;
                peer.write_frame(&hidden_state("idle")).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            peer.write_frame(&json!({"type":"system","subtype":"status"}))
                .await;
            assert!(peer.read_frame().await.is_none());
        });
        let client = ClaudeClient::connect(
            ClaudeOptions::builder()
                .custom_transport(transport)
                .wait_for_background_agents(true)
                .background_wait_ceiling(Duration::from_secs(limit))
                .build(),
        )
        .await
        .unwrap();
        client.send_message("go").await.unwrap();
        let mut response = client.receive_response();
        let now = tokio::time::Instant::now();
        let mut seen = Vec::new();
        while let Some(item) = timeout(Duration::from_secs(12), response.next())
            .await
            .unwrap()
        {
            seen.push(item.unwrap());
        }
        assert_eq!(seen.len(), if open_turn { 3 } else { 2 });
        assert_eq!(now.elapsed(), Duration::from_secs(expected));
        client.close().await.unwrap();
        peer_done.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn query_bounds_running_state_after_result_and_drains_final_frames() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let prompt = peer.read_frame().await.unwrap();
        peer.write_frame(&hidden_state("running")).await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        peer.write_frame(&result_frame("first", &[prompt["uuid"].as_str().unwrap()]))
            .await;
        assert!(peer.read_frame().await.is_none());
        peer.write_frame(&json!({"type":"system","subtype":"status"}))
            .await;
    });
    let mut out = query(
        "first",
        ClaudeOptions::builder()
            .custom_transport(transport)
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .background_wait_ceiling(Duration::from_secs(2))
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(out.next().await.unwrap().unwrap().text(), Some("first"));
    let now = tokio::time::Instant::now();
    assert!(
        matches!(timeout(LIMIT, out.next()).await.unwrap(), Some(Ok(Message::System(s))) if s.subtype == "status")
    );
    assert_eq!(now.elapsed(), Duration::from_secs(2));
    assert!(out.next().await.is_none());
    peer_done.await.unwrap();
}

#[tokio::test]
async fn typed_queries_follow_reinitialization_without_exposing_account_data() {
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({
            "models":[{"value":"sonnet","displayName":"Sonnet","resolvedModel":"resolved",
                "supportsEffort":true,"supportedEffortLevels":["high","xhigh"],"future":1}],
            "commands":[{"name":"check","argumentHint":"file"}],
            "agents":[{"name":"explore","model":"sonnet"}],
            "account":{"apiProvider":"gateway","subscriptionType":"team","email":"private","other":"private"}
        })).await;
        peer.accept_initialize(json!({"models":[],"agents":[{}],"commands":[],"account":null}))
            .await;
        assert!(peer.read_frame().await.is_none());
    });
    let client =
        ClaudeClient::connect(ClaudeOptions::builder().custom_transport(transport).build())
            .await
            .unwrap();
    let model = client.supported_models().unwrap().remove(0);
    assert_eq!(model.resolved_model.as_deref(), Some("resolved"));
    assert_eq!(
        model.supported_effort_levels.unwrap()[1],
        claude_agent_sdk::Effort::XHigh
    );
    assert_eq!(model.extra["future"], 1);
    assert_eq!(
        client.supported_commands().unwrap()[0].argument_hint,
        "file"
    );
    assert_eq!(client.supported_agents().unwrap()[0].name, "explore");
    let account = client.account_info().unwrap().unwrap();
    assert_eq!(account.api_provider.as_deref(), Some("gateway"));
    assert_eq!(account.email.as_deref(), Some("private"));
    assert!(!format!("{account:?}").contains("private"));
    client.reinitialize().await.unwrap();
    assert!(client.supported_models().unwrap().is_empty());
    assert!(client.supported_commands().unwrap().is_empty());
    assert!(matches!(client.supported_agents(), Err(Error::Protocol(_))));
    assert!(client.account_info().unwrap().is_none());
    assert_eq!(client.initialize_response()["models"][0]["value"], "sonnet");
    client.close().await.unwrap();
    peer_done.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn controlled_query_arms_timeout_and_reports_eof_on_concurrent_send() {
    // 1. Concurrent send_message while parked idle arms idle_timeout instead of hanging.
    let (parked_tx, parked_rx) = oneshot::channel::<()>();
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let first = peer.read_frame().await.unwrap();
        peer.write_frame(&result_frame("first", &[first["uuid"].as_str().unwrap()]))
            .await;
        let second = peer.read_frame().await.unwrap();
        assert_eq!(second["message"]["content"], "two");
        // Hold stdout open without replying until the client times out and drops.
        let _ = peer.read_frame().await;
    });
    let opts = ClaudeOptions::builder()
        .custom_transport(transport)
        .idle_timeout(Duration::from_millis(200))
        .build();
    let mut run = claude_agent_sdk::query_controlled("one", opts)
        .await
        .unwrap();
    assert_eq!(run.next().await.unwrap().unwrap().text(), Some("first"));
    let control = run.client();
    let sender = tokio::spawn(async move {
        parked_rx.await.unwrap();
        // Wait well past idle_timeout while idle to confirm no spurious timeout fires.
        tokio::time::sleep(Duration::from_millis(500)).await;
        control.send_message("two").await.unwrap();
    });
    parked_tx.send(()).unwrap();
    let start = tokio::time::Instant::now();
    let err = run.next().await.unwrap().unwrap_err();
    assert!(matches!(
        err,
        Error::Timeout {
            operation: "receive_response",
            duration
        } if duration == Duration::from_millis(200)
    ));
    assert_eq!(start.elapsed(), Duration::from_millis(700));
    sender.await.unwrap();
    drop(run);
    peer_done.await.unwrap();

    // 2. Concurrent send_message followed by clean EOF reports MissingResult instead of None.
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let first = peer.read_frame().await.unwrap();
        peer.write_frame(&result_frame("first", &[first["uuid"].as_str().unwrap()]))
            .await;
        let second = peer.read_frame().await.unwrap();
        assert_eq!(second["message"]["content"], "two");
        peer.shutdown().await;
    });
    let opts = ClaudeOptions::builder()
        .custom_transport(transport)
        .idle_timeout(Duration::from_secs(1))
        .build();
    let mut run = claude_agent_sdk::query_controlled("one", opts)
        .await
        .unwrap();
    assert_eq!(run.next().await.unwrap().unwrap().text(), Some("first"));
    let control = run.client();
    let (item, send_res) = tokio::join!(run.next(), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        control.send_message("two").await
    });
    send_res.unwrap();
    assert!(matches!(item, Some(Err(Error::MissingResult))));
    drop(run);
    peer_done.await.unwrap();

    // 3. Failed concurrent send_message rolls back pending state and does not trigger spurious timeout.
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let first = peer.read_frame().await.unwrap();
        peer.write_frame(&result_frame("first", &[first["uuid"].as_str().unwrap()]))
            .await;
        let second = peer.read_frame().await.unwrap();
        assert_eq!(second["message"]["content"], "ok");
        peer.write_frame(&result_frame("ok", &[second["uuid"].as_str().unwrap()]))
            .await;
        assert!(peer.read_frame().await.is_none());
    });
    let opts = ClaudeOptions::builder()
        .custom_transport(transport)
        .max_message_bytes(256)
        .idle_timeout(Duration::from_millis(100))
        .build();
    let mut run = claude_agent_sdk::query_controlled("one", opts)
        .await
        .unwrap();
    assert_eq!(run.next().await.unwrap().unwrap().text(), Some("first"));
    let control = run.client();
    let (item, ()) = tokio::join!(run.next(), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(matches!(
            control.send_message("x".repeat(512)).await,
            Err(Error::MessageTooLarge { limit: 256 })
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        control.send_message("ok").await.unwrap();
    });
    assert_eq!(item.unwrap().unwrap().text(), Some("ok"));
    run.close().await.unwrap();
    peer_done.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn concurrent_sends_do_not_extend_idle_timeout() {
    // Both QueryInput::stream and concurrent ControlledQuery sends must not reset idle_timeout.
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<UserMessage>();
    let (transport, peer_done) = transport_with(|mut peer| async move {
        peer.accept_initialize(json!({})).await;
        let first = peer.read_frame().await.unwrap();
        assert_eq!(first["message"]["content"], "p1");
        let second = peer.read_frame().await.unwrap();
        assert_eq!(second["message"]["content"], "p2");
        let third = peer.read_frame().await.unwrap();
        assert_eq!(third["message"]["content"], "p3");
        let _ = peer.read_frame().await;
    });
    let input = stream::unfold(
        rx,
        |mut rx| async move { rx.recv().await.map(|msg| (msg, rx)) },
    );
    let opts = ClaudeOptions::builder()
        .custom_transport(transport)
        .idle_timeout(Duration::from_millis(200))
        .build();
    let mut run = claude_agent_sdk::query_controlled(QueryInput::stream(input), opts)
        .await
        .unwrap();
    let control = run.client();
    tx.send(UserMessage::from("p1")).unwrap();
    let start = tokio::time::Instant::now();
    let (item, ()) = tokio::join!(run.next(), async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        tx.send(UserMessage::from("p2")).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        control.send_message("p3").await.unwrap();
    });
    assert!(matches!(
        item,
        Some(Err(Error::Timeout {
            operation: "receive_response",
            duration
        })) if duration == Duration::from_millis(200)
    ));
    assert_eq!(start.elapsed(), Duration::from_millis(200));
    drop(control);
    drop(run);
    peer_done.await.unwrap();
}
