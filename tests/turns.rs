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

#[tokio::test]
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

        peer.write_frame(&json!({
            "type": "control_request",
            "request_id": "hk-1",
            "request": {
                "subtype": "hook_callback",
                "callback_id": "hook_0",
                "input": {"hook_event_name": "PreToolUse", "tool_name": "Read"}
            }
        }))
        .await;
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
        // Shell sh-1 is never completed; query must still close stdin once ag-1 finishes.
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
    assert_eq!(hook_called.load(Ordering::SeqCst), 1);
    assert_eq!(results, ["initial"]);
    timeout(LIMIT, peer_done).await.unwrap().unwrap();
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
