use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, CustomTransport, Error, HookEvent,
    HookFailure, PermissionDecision, SettingsDelivery,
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
        .can_use_tool(move |req| {
            assert_eq!(req.request_id(), Some("approval"));
            count.fetch_add(1, Ordering::SeqCst);
            async { PermissionDecision::deny("no") }
        })
        .build();
    let connect = tokio::spawn(ClaudeClient::connect(options));
    let (_, mut peer) = rx.recv().await.unwrap();
    let init = peer.read().await;
    peer.ok(&init, json!({"revision":1})).await;
    let client = connect.await.unwrap().unwrap();
    let remote = async {
        let frame = peer.read().await;
        assert_eq!(frame["request"]["skills"], json!(["alpha"]));
        let approval = json!({"type":"control_request","request_id":"approval","request":{"subtype":"can_use_tool","tool_name":"Read","input":{}}});
        peer.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":frame["request_id"],"response":{"revision":2},
            "pending_permission_requests":[approval,approval]
        }}))
        .await;
        assert_eq!(peer.read().await["response"]["request_id"], "approval");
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
        assert_eq!(client.reinitialize().await.unwrap()["revision"], 2);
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
