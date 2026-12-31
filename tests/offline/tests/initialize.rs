use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, CustomTransport, ElicitationResult, Error,
    HookEvent, HookFailure, HookOutput, McpServer, McpServerConfig, McpServersDelivery,
    McpToolResult, PermissionDecision, SettingsDelivery, UserDialogResult,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct Peer(BufReader<DuplexStream>);

impl Peer {
    async fn read(&mut self) -> Value {
        let mut line = String::new();
        self.0.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn write(&mut self, frame: Value) {
        self.0
            .get_mut()
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn ok(&mut self, frame: &Value, payload: Value) {
        self.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":frame["request_id"],"response":payload
        }}))
        .await;
    }

    async fn mcp(&mut self, outer: &str, server: &str, message: Value) {
        self.write(json!({"type":"control_request","request_id":outer,
            "request":{"subtype":"mcp_message","server_name":server,"message":message}
        }))
        .await;
    }

    async fn mcp_reply(&mut self) -> (String, Value) {
        let mut frame = self.read().await;
        let reply = &mut frame["response"];
        assert_eq!(reply["subtype"], "success");
        (
            reply["request_id"].as_str().unwrap().to_owned(),
            reply["response"]["mcp_response"].take(),
        )
    }
}

fn fixture() -> (
    ClaudeOptionsBuilder,
    tokio::sync::mpsc::UnboundedReceiver<(Vec<String>, Peer)>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let transport = CustomTransport::new(move |args| {
        let (sdk, remote) = tokio::io::duplex(8192);
        tx.send((args, Peer(BufReader::new(remote)))).unwrap();
        Ok(tokio::io::split(sdk))
    });
    (
        ClaudeOptions::builder()
            .custom_transport(transport)
            .request_timeout(Duration::from_secs(3)),
        rx,
    )
}

#[tokio::test]
async fn external_servers_in_initialize_require_a_launch_receipt() {
    let (base, mut rx) = fixture();
    let options = base
        .external_mcp_server(
            "remote",
            McpServerConfig::Http {
                url: "https://example.invalid/mcp".into(),
                headers: [("X-Test".into(), "inline-only".into())].into(),
            },
        )
        .mcp_servers_delivery(McpServersDelivery::Initialize)
        .build();
    for receipt in [
        json!({}),
        json!({"mcp_servers_applied":false}),
        json!({"mcp_servers_applied":true}),
    ] {
        let connect = tokio::spawn(ClaudeClient::connect(options.clone()));
        let (args, mut peer) = rx.recv().await.unwrap();
        assert!(args.contains(&"--await-initialize".into()));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("inline-only") || arg.starts_with("--mcp-config"))
        );
        let frame = peer.read().await;
        assert_eq!(
            frame["request"]["mcpServers"]["remote"]["headers"]["X-Test"],
            "inline-only"
        );
        peer.ok(&frame, receipt.clone()).await;
        let connected = connect.await.unwrap();
        if receipt["mcp_servers_applied"] == true {
            let client = connected.unwrap();
            let remote = async {
                let next = peer.read().await;
                assert_eq!(
                    next["request"]["mcpServers"],
                    frame["request"]["mcpServers"]
                );
                peer.ok(&next, json!({"mcp_servers_applied":false})).await;
            };
            let (refreshed, ()) = tokio::join!(client.reinitialize(), remote);
            assert_eq!(refreshed.unwrap()["mcp_servers_applied"], false);
        } else {
            assert!(matches!(connected, Err(Error::Protocol(_))));
        }
    }
}

#[tokio::test]
async fn inner_mcp_ids_are_scoped_to_the_server_and_connection() {
    let (mut base, mut rx) = fixture();
    let (started, mut calls) = tokio::sync::mpsc::unbounded_channel();
    for name in ["demo", "other"] {
        let started = started.clone();
        let server = McpServer::new(name, "1")
            .unwrap()
            .tool(
                "wait",
                "Wait for a test signal",
                json!({"type":"object"}),
                move |_| {
                    let started = started.clone();
                    async move {
                        let (release, ready) = tokio::sync::oneshot::channel();
                        started.send(release).unwrap();
                        ready.await.unwrap();
                        Ok(McpToolResult::text("done"))
                    }
                },
            )
            .unwrap();
        base = base.sdk_mcp_server(server);
    }
    let options = base.build();
    let mut open = async || {
        let connect = tokio::spawn(ClaudeClient::connect(options.clone()));
        let (_, mut peer) = rx.recv().await.unwrap();
        let init = peer.read().await;
        peer.ok(&init, json!({})).await;
        (connect.await.unwrap().unwrap(), peer)
    };
    let (_first, mut a) = open().await;
    let (_second, mut b) = open().await;
    let call = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"wait"}});
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}});
    tokio::time::timeout(Duration::from_secs(5), async {
        a.mcp("original", "demo", call.clone()).await;
        let mut original = calls.recv().await.unwrap();
        a.mcp("duplicate", "demo", call.clone()).await;
        let (outer, reply) = a.mcp_reply().await;
        assert_eq!(outer, "duplicate");
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], -32600);
        assert!(calls.try_recv().is_err());

        a.mcp("server", "other", call.clone()).await;
        let server = calls.recv().await.unwrap();
        b.mcp("connection", "demo", call.clone()).await;
        let connection = calls.recv().await.unwrap();
        let mut text_id = call.clone();
        text_id["id"] = json!("7");
        a.mcp("string", "demo", text_id).await;
        let string = calls.recv().await.unwrap();

        a.mcp("cancel", "demo", cancel.clone()).await;
        a.mcp("again", "demo", cancel).await;
        let mut replies = [
            a.mcp_reply().await,
            a.mcp_reply().await,
            a.mcp_reply().await,
        ];
        replies.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(replies[0].0, "again");
        assert_eq!(replies[1].0, "cancel");
        assert_eq!(replies[0].1, json!({"jsonrpc":"2.0","result":{}}));
        assert_eq!(replies[1].1, replies[0].1);
        assert_eq!(replies[2].0, "original");
        assert_eq!(replies[2].1["id"], 7);
        assert_eq!(replies[2].1["error"]["code"], -32800);
        original.closed().await; // The handler's pending future was dropped.

        for (peer, release, expected, id) in [
            (&mut a, server, "server", json!(7)),
            (&mut b, connection, "connection", json!(7)),
        ] {
            release.send(()).unwrap();
            let (outer, reply) = peer.mcp_reply().await;
            assert_eq!(outer, expected);
            assert_eq!(reply["id"], id);
            assert_eq!(reply["result"]["content"][0]["text"], "done");
        }
        string.send(()).unwrap();
        let (outer, reply) = a.mcp_reply().await;
        assert_eq!(outer, "string");
        assert_eq!(reply["id"], "7");

        for outer in [
            "after-cancel",
            "after-success",
            "outer-cancel",
            "after-outer-cancel",
        ] {
            a.mcp(outer, "demo", call.clone()).await;
            let mut release = calls.recv().await.unwrap();
            if outer == "outer-cancel" {
                a.write(json!({"type":"control_cancel_request","request_id":outer}))
                    .await;
                release.closed().await;
            } else {
                release.send(()).unwrap();
                let (received, reply) = a.mcp_reply().await;
                assert_eq!(received, outer);
                assert_eq!(reply["result"]["content"][0]["text"], "done");
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn initialize_policy_must_be_acknowledged() {
    let (base, mut rx) = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let options = base
        .can_use_tool(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            async { PermissionDecision::deny("failed initialization") }
        })
        .settings(json!({"env":{"TEST":"inline-only"}}))
        .managed_settings(json!({"allowManagedHooksOnly":true}))
        .settings_delivery(SettingsDelivery::Initialize)
        .exclude_dynamic_sections(true)
        .system_prompt_snapshot(false)
        .skills(Vec::<String>::new())
        .hook_with_policy(
            HookEvent::PreToolUse,
            None,
            None,
            HookFailure::Block,
            |_| async { Err(Error::InvalidOption("private")) },
        )
        .build();
    for missing in [
        "hook_on_failure_supported",
        "settings_applied",
        "managed_settings_applied",
        "hooks_applied",
    ] {
        let connect = tokio::spawn(ClaudeClient::connect(options.clone()));
        let (args, mut peer) = rx.recv().await.unwrap();
        assert!(args.contains(&"--await-initialize".into()));
        assert!(args.contains(&"--initialize-fields=settings".into()));
        assert!(args.contains(&"--managed-settings-in-initialize".into()));
        assert!(!args.iter().any(|s| s.contains("inline-only")
            || s.contains("allowManagedHooksOnly")
            || s.starts_with("--system-prompt=")));
        let frame = peer.read().await;
        let init = &frame["request"];
        assert_eq!(init["skills"], json!([]));
        assert_eq!(init["hooks"]["PreToolUse"][0]["onFailure"], "block");
        assert_eq!(init["systemPromptSnapshot"], false);
        assert_eq!(init["excludeDynamicSections"], true);
        assert_eq!(init["settings"]["env"]["TEST"], "inline-only");
        assert_eq!(init["managedSettings"]["allowManagedHooksOnly"], true);
        let mut ack = json!({"hook_on_failure_supported":true,"settings_applied":true,"managed_settings_applied":true,"hooks_applied":true});
        if missing == "hooks_applied" {
            ack[missing] = json!(false);
        } else {
            ack.as_object_mut().unwrap().remove(missing);
        }
        peer.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":frame["request_id"],"response":ack,
            "pending_permission_requests":[{"type":"control_request","request_id":"pending",
                "request":{"subtype":"can_use_tool","tool_name":"Read","input":{}}}]
        }}))
        .await;
        assert!(matches!(connect.await.unwrap(), Err(Error::Protocol(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn hook_errors_and_timeouts_reach_the_cli() {
    let (base, mut rx) = fixture();
    let options = base
        .minimal_system_prompt()
        .hook_with_policy(
            HookEvent::PreToolUse,
            None,
            None,
            HookFailure::Block,
            |_| async { Err(Error::InvalidOption("private")) },
        )
        .hook_with_policy(
            HookEvent::PreToolUse,
            None,
            Some(Duration::from_millis(10)),
            HookFailure::Block,
            |_| std::future::pending(),
        )
        .build();
    let connect = tokio::spawn(ClaudeClient::connect(options));
    let (args, mut peer) = rx.recv().await.unwrap();
    assert!(args.contains(&"--system-prompt=".into()));
    let init = peer.read().await;
    assert!(init["request"].get("skills").is_none());
    assert_eq!(
        init["request"]["hooks"]["PreToolUse"][1]["onFailure"],
        "block"
    );
    peer.ok(
        &init,
        json!({"hook_on_failure_supported":true,"hooks_applied":true}),
    )
    .await;
    let _client = connect.await.unwrap().unwrap();
    for (i, expected) in ["SDK hook failed", "SDK callback timed out"]
        .into_iter()
        .enumerate()
    {
        peer.write(json!({"type":"control_request","request_id":format!("callback-{i}"),"request":{
            "subtype":"hook_callback","callback_id":format!("hook_{i}"),"input":{"hook_event_name":"PreToolUse"}
        }})).await;
        let result = tokio::time::timeout(Duration::from_secs(2), peer.read())
            .await
            .unwrap();
        assert_eq!(result["response"]["subtype"], "error");
        assert_eq!(result["response"]["error"], expected);
    }
}

#[tokio::test]
async fn reinitialize_replays_pending_approvals_once_and_preserves_receipts() {
    let (base, mut rx) = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let options = base
        .skills(["alpha"])
        .hook(HookEvent::PostToolUse, None, |_| async {
            HookOutput::default()
        })
        .can_use_tool(move |req| {
            assert_eq!(req.request_id(), Some("approval"));
            count.fetch_add(1, Ordering::SeqCst);
            async { PermissionDecision::deny("no") }
        })
        .build();
    let connect = tokio::spawn(ClaudeClient::connect(options));
    let (_, mut peer) = rx.recv().await.unwrap();
    let init = peer.read().await;
    peer.ok(&init, json!({"revision":1,"hooks_applied":true}))
        .await;
    let client = connect.await.unwrap().unwrap();
    assert_eq!(client.hooks_applied().unwrap(), Some(true));
    let remote = async {
        let frame = peer.read().await;
        assert_eq!(frame["request"]["skills"], json!(["alpha"]));
        assert!(frame["request"]["hooks"]["PostToolUse"].is_array());
        let approval = json!({"type":"control_request","request_id":"approval","request":{"subtype":"can_use_tool","tool_name":"Read","input":{}}});
        peer.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":frame["request_id"],"response":{"revision":2,"hooks_applied":false},
            "pending_permission_requests":[approval,approval]
        }}))
        .await;
        let reply = peer.read().await;
        assert_eq!(reply["response"]["request_id"], "approval");
        assert_eq!(reply["response"]["response"]["behavior"], "deny");
        peer.write(json!({"type":"system","subtype":"ready"})).await;
        for cancel in [true, false] {
            let request = peer.read().await;
            assert_eq!(request["request"]["subtype"], "interrupt");
            assert_eq!(request["request"].get("cancel_queued").is_some(), cancel);
            peer.ok(
                &request,
                if cancel {
                    json!({"cancelled":["a"],"still_queued":["b"]})
                } else {
                    json!({})
                },
            )
            .await;
        }
    };
    let local = async {
        let latest = client.reinitialize().await.unwrap();
        assert_eq!(latest["revision"], 2);
        assert_eq!(latest["hooks_applied"], false);
        assert_eq!(client.hooks_applied().unwrap(), Some(false));
        assert_eq!(client.initialize_response()["revision"], 1);
        assert!(matches!(client.next_message().await, Some(Ok(_))));
        let receipt = client.interrupt_with_receipt(true).await.unwrap().unwrap();
        assert_eq!(receipt.still_queued, ["b"]);
        assert_eq!(receipt.cancelled.unwrap(), ["a"]);
        assert!(
            client
                .interrupt_with_receipt(false)
                .await
                .unwrap()
                .is_none()
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(remote, local)
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn blocking_hooks_remain_required_before_replaying_approvals() {
    let (base, mut rx) = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let options = base
        .hook_with_policy(
            HookEvent::PreToolUse,
            None,
            None,
            HookFailure::Block,
            |_| async { Ok(HookOutput::default()) },
        )
        .can_use_tool(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { PermissionDecision::deny("blocked") }
        })
        .build();
    for receipt in [
        json!({"hooks_applied":false,"hook_on_failure_supported":true}),
        json!({"hooks_applied":true}),
    ] {
        let connect = tokio::spawn(ClaudeClient::connect(options.clone()));
        let (_, mut peer) = rx.recv().await.unwrap();
        let init = peer.read().await;
        peer.ok(
            &init,
            json!({"hooks_applied":true,"hook_on_failure_supported":true}),
        )
        .await;
        let client = connect.await.unwrap().unwrap();
        let remote = async {
            let frame = peer.read().await;
            peer.write(json!({"type":"control_response","response":{
                "subtype":"success","request_id":frame["request_id"],"response":receipt,
                "pending_permission_requests":[{"type":"control_request","request_id":"pending",
                    "request":{"subtype":"can_use_tool","tool_name":"Read","input":{}}}]
            }}))
            .await;
        };
        let (refreshed, ()) = tokio::join!(client.reinitialize(), remote);
        assert!(matches!(refreshed, Err(Error::Protocol(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn reconnect_reopens_the_transport_and_replays_only_valid_pending_interactions() {
    let (base, mut rx) = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let options = base
        .on_user_dialog(["confirm"], move |dialog| {
            count.fetch_add(1, Ordering::SeqCst);
            assert_eq!(dialog.request_id, "prompt");
            assert_eq!(dialog.dialog_kind, "confirm");
            assert_eq!(dialog.payload["item"], 9);
            assert_eq!(dialog.tool_use_id.as_deref(), Some("call"));
            async {
                UserDialogResult::Completed {
                    result: json!({"answer":"yes"}),
                }
            }
        })
        .on_elicitation(|request| async move {
            assert_eq!(request.request_id(), Some("form"));
            ElicitationResult::cancel()
        })
        .build();
    let connect = tokio::spawn(ClaudeClient::connect(options));
    let (args, mut peer) = rx.recv().await.unwrap();
    let first = peer.read().await;
    assert_eq!(first["request"]["supportedDialogKinds"], json!(["confirm"]));
    peer.ok(&first, json!({"revision":1})).await;
    let old = connect.await.unwrap().unwrap();
    assert!(matches!(
        old.reconnect().await,
        Err(Error::InvalidOption(_))
    ));
    old.send_message("once").await.unwrap();
    assert_eq!(peer.read().await["message"]["content"], "once");
    drop(peer);
    assert!(old.next_message().await.is_none());

    let dialog = json!({"type":"control_request","request_id":"prompt","request":{
        "subtype":"request_user_dialog","dialog_kind":"confirm","payload":{"item":9},"tool_use_id":"call"
    }});
    let form = json!({"type":"control_request","request_id":"form","request":{
        "subtype":"elicitation","mcp_server_name":"remote","message":"Continue?"
    }});
    let remote = async {
        let (_, mut peer) = rx.recv().await.unwrap();
        let init = peer.read().await;
        // A mixed-up list must fail before even the first valid callback runs.
        peer.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":init["request_id"],"response":{},
            "pending_user_dialog_requests":[dialog],"pending_elicitation_requests":[dialog]
        }}))
        .await;
        let (new_args, mut peer) = rx.recv().await.unwrap();
        assert_eq!(new_args, args);
        let init = peer.read().await;
        assert_eq!(init["request"], first["request"]);
        assert_ne!(init["request_id"], first["request_id"]);
        peer.ok(&first, json!({"revision":"stale"})).await;
        peer.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":init["request_id"],"response":{"revision":2},
            "pending_user_dialog_requests":[dialog,dialog],"pending_elicitation_requests":[form,form]
        }})).await;
        let mut replies = [peer.read().await, peer.read().await];
        replies.sort_by(|a, b| {
            a["response"]["request_id"]
                .as_str()
                .cmp(&b["response"]["request_id"].as_str())
        });
        assert_eq!(replies[0]["response"]["request_id"], "form");
        assert_eq!(
            replies[0]["response"]["response"],
            json!({"action":"cancel"})
        );
        assert_eq!(replies[1]["response"]["request_id"], "prompt");
        assert_eq!(
            replies[1]["response"]["response"],
            json!({"behavior":"completed","result":{"answer":"yes"}})
        );
        peer.write(json!({"type":"result","subtype":"success","session_id":"s","is_error":false,"result":"continued"})).await;
    };
    let local = async {
        assert!(matches!(old.reconnect().await, Err(Error::Protocol(_))));
        let client = old.reconnect().await.unwrap();
        assert_eq!(client.initialize_response()["revision"], 2);
        assert_eq!(old.initialize_response()["revision"], 1);
        assert!(matches!(
            old.reconnect().await,
            Err(Error::InvalidOption(_))
        ));
        assert_eq!(
            client.next_message().await.unwrap().unwrap().text(),
            Some("continued")
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(remote, local)
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reinitialize_deduplicates_a_live_dialog_and_leaves_other_hosts_dialogs_open() {
    let (base, mut rx) = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let connect = tokio::spawn(ClaudeClient::connect(
        base.on_user_dialog(["choose"], move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            let gate = gate.clone();
            async move {
                gate.notified().await;
                UserDialogResult::Cancelled
            }
        })
        .build(),
    ));
    let (_, mut peer) = rx.recv().await.unwrap();
    let first = peer.read().await;
    peer.ok(&first, json!({})).await;
    let client = connect.await.unwrap().unwrap();
    let dialog = |kind: &str| {
        json!({"type":"control_request","request_id":kind,
        "request":{"subtype":"request_user_dialog","dialog_kind":kind,"payload":{}}})
    };
    peer.write(dialog("other")).await;
    peer.write(dialog("choose")).await;
    let remote = async {
        let init = peer.read().await;
        assert_eq!(init["request"]["supportedDialogKinds"], json!(["choose"]));
        peer.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":init["request_id"],"response":{},
            "pending_user_dialog_requests":[dialog("choose"),dialog("other")]
        }}))
        .await;
        peer.write(json!({"type":"system","subtype":"ready"})).await;
        let reply = peer.read().await;
        assert_eq!(reply["response"]["request_id"], "choose");
        assert_eq!(
            reply["response"]["response"],
            json!({"behavior":"cancelled"})
        );
    };
    let local = async {
        client.reinitialize().await.unwrap();
        client.next_message().await.unwrap().unwrap();
        release.notify_one();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(remote, local)
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn local_reconnect_uses_the_fork_uuid_without_repeating_the_fork_or_prompt() {
    let options = ClaudeOptions::builder()
        .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
        .env("MOCK_EDGE", "reconnect")
        .env_remove("MOCK_LOCK")
        .resume("22f78d78-098a-47f9-a234-617da3bd53e7")
        .fork_session(true)
        .resume_session_at("10111213-1415-4217-8919-112233445566")
        .resume_drops_turn("10111213-1415-4217-8919-112233445567")
        .request_timeout(Duration::from_secs(5))
        .build();
    let old = ClaudeClient::connect(options).await.unwrap();
    let server = McpServerConfig::Sdk(McpServer::new("demo", "1").unwrap());
    let status = old
        .set_mcp_servers([("demo".to_owned(), server)].into())
        .await
        .unwrap();
    assert!(status.errors.is_empty());
    old.send_message("initial").await.unwrap();
    old.next_message().await.unwrap().unwrap();
    assert!(matches!(
        old.next_message().await,
        Some(Err(Error::ProcessExited { code: Some(29) }))
    ));
    let client = old.reconnect().await.unwrap();
    client.send_message("next").await.unwrap();
    assert_eq!(
        client.next_message().await.unwrap().unwrap().text(),
        Some("resumed")
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn local_reconnect_cannot_fall_back_to_a_fresh_or_unrelated_session() {
    let base = ClaudeOptions::builder()
        .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
        .env("MOCK_EDGE", "graceful")
        .env_remove("MOCK_LOCK");
    for builder in [
        base.clone().continue_conversation(true),
        base.no_session_persistence(true)
            .session_id("10111213-1415-4217-8919-112233445567"),
    ] {
        let old = ClaudeClient::connect(builder.build()).await.unwrap();
        old.close().await.unwrap();
        assert!(matches!(
            old.reconnect().await,
            Err(Error::InvalidOption(_))
        ));
    }
}
