use super::*;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};

use crate::{
    ClaudeOptions, CustomTransport, ElicitationAction, ElicitationMode, ElicitationResult,
    HookEvent, HookOutput, McpOrgMaxPermission, McpToolAnnotations, McpToolOptions,
    McpToolPermissionPolicy, McpToolResult, PermissionDecision,
};

async fn read_json(reader: &mut BufReader<tokio::io::ReadHalf<DuplexStream>>) -> Option<Value> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.unwrap();
    if n == 0 {
        return None;
    }
    Some(serde_json::from_str(&line).unwrap())
}

async fn write_json(writer: &mut tokio::io::WriteHalf<DuplexStream>, value: &Value) {
    let mut line = serde_json::to_string(value).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

fn pair_transport() -> (CustomTransport, DuplexStream) {
    let (client_stream, peer_stream) = duplex(16 * 1024);
    let slot = std::sync::Mutex::new(Some(client_stream));
    let transport = CustomTransport::new(move |_| {
        let stream = slot
            .lock()
            .unwrap()
            .take()
            .ok_or(Error::InvalidOption("single-use test transport"))?;
        Ok(tokio::io::split(stream))
    });
    (transport, peer_stream)
}

#[tokio::test]
async fn end_to_end_permissions_elicitation_mcp_metadata_and_dynamic_tool_policies() {
    let (transport, peer) = pair_transport();
    let (peer_read, mut peer_write) = tokio::io::split(peer);
    let mut peer_read = BufReader::new(peer_read);
    let (ready_for_set_tx, ready_for_set_rx) = tokio::sync::oneshot::channel();

    let peer_task = tokio::spawn(async move {
        // 1. Verify initialize carries askWhenAutoModeCannotCheck and sdkMcpServerConfigs.
        let init = read_json(&mut peer_read).await.unwrap();
        let init_id = init["request_id"].as_str().unwrap().to_owned();
        assert_eq!(init["request"]["subtype"], "initialize");
        assert_eq!(init["request"]["askWhenAutoModeCannotCheck"], true);
        assert_eq!(init["request"]["sdkMcpServers"], json!(["vault"]));
        assert_eq!(
            init["request"]["sdkMcpServerConfigs"]["vault"]["tools"],
            json!([
                { "name": "lookup", "permission_policy": "always_ask" },
                { "name": "purge", "permission_policy": "always_deny" }
            ])
        );
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_response",
                "response": { "subtype": "success", "request_id": init_id, "response": {} }
            }),
        )
        .await;

        // 2. Auto-mode fallback can_use_tool carries auto_mode_unchecked.
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_request",
                "request_id": "perm_1",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "mcp__vault__lookup",
                    "input": { "key": "k1" },
                    "tool_use_id": "tu_1",
                    "title": "Approve vault lookup",
                    "display_name": "Vault lookup",
                    "description": "Auto mode safety check unavailable",
                    "auto_mode_unchecked": true
                }
            }),
        )
        .await;
        let perm_reply = read_json(&mut peer_read).await.unwrap();
        assert_eq!(perm_reply["response"]["request_id"], "perm_1");
        assert_eq!(perm_reply["response"]["subtype"], "success");
        assert_eq!(perm_reply["response"]["response"]["behavior"], "allow");

        // 3. Elicitation hook answers when matched; unhandled elicitation invokes on_elicitation.
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_request",
                "request_id": "hook_el_1",
                "request": {
                    "subtype": "hook_callback",
                    "callback_id": "hook_0",
                    "input": {
                        "hook_event_name": "Elicitation",
                        "mcp_server_name": "vault",
                        "message": "Auto-answer"
                    }
                }
            }),
        )
        .await;
        let hook_reply = read_json(&mut peer_read).await.unwrap();
        assert_eq!(
            hook_reply["response"]["response"]["hookSpecificOutput"]["action"],
            "accept"
        );

        write_json(
            &mut peer_write,
            &json!({
                "type": "control_request",
                "request_id": "el_2",
                "request": {
                    "subtype": "elicitation",
                    "mcp_server_name": "vault",
                    "message": "Confirm MFA code",
                    "mode": "form",
                    "requested_schema": {
                        "type": "object",
                        "properties": { "code": { "type": "string" } }
                    }
                }
            }),
        )
        .await;
        let el_reply = read_json(&mut peer_read).await.unwrap();
        assert_eq!(el_reply["response"]["request_id"], "el_2");
        assert_eq!(
            el_reply["response"]["response"],
            json!({ "action": "accept", "content": { "code": "123456" } })
        );

        // 4. Verify in-process MCP tools/list metadata and tools/call structuredContent.
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_request",
                "request_id": "mcp_list",
                "request": {
                    "subtype": "mcp_message",
                    "server_name": "vault",
                    "message": { "jsonrpc": "2.0", "id": 1, "method": "tools/list" }
                }
            }),
        )
        .await;
        let list_reply = read_json(&mut peer_read).await.unwrap();
        let tool0 = &list_reply["response"]["response"]["mcp_response"]["result"]["tools"][0];
        assert_eq!(tool0["annotations"]["readOnlyHint"], true);
        assert_eq!(tool0["_meta"]["anthropic/searchHint"], "read vault key");
        assert_eq!(tool0["_meta"]["anthropic/alwaysLoad"], true);

        write_json(
            &mut peer_write,
            &json!({
                "type": "control_request",
                "request_id": "mcp_call",
                "request": {
                    "subtype": "mcp_message",
                    "server_name": "vault",
                    "message": {
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": { "name": "lookup", "arguments": { "key": "k1" } }
                    }
                }
            }),
        )
        .await;
        let call_reply = read_json(&mut peer_read).await.unwrap();
        let mcp_res = &call_reply["response"]["response"]["mcp_response"]["result"];
        assert_eq!(
            mcp_res["structuredContent"],
            json!({ "found": true, "key": "k1" })
        );
        let _ = ready_for_set_tx.send(());

        // 5a. set_mcp_servers with ExistingSdk re-sends registered per-tool policies,
        // and remote Http carries always_allow + org_max_permission.
        let set1 = read_json(&mut peer_read).await.unwrap();
        let set1_id = set1["request_id"].as_str().unwrap().to_owned();
        assert_eq!(set1["request"]["subtype"], "mcp_set_servers");
        assert_eq!(
            set1["request"]["servers"]["vault"],
            json!({
                "type": "sdk",
                "name": "vault",
                "tools": [
                    { "name": "lookup", "permission_policy": "always_ask" },
                    { "name": "purge", "permission_policy": "always_deny" }
                ]
            })
        );
        assert_eq!(
            set1["request"]["servers"]["remote"]["tools"],
            json!([
                { "name": "fetch", "permission_policy": "always_allow", "org_max_permission": "ask" }
            ])
        );
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": set1_id,
                    "response": { "added": ["remote"], "removed": [], "errors": {} }
                }
            }),
        )
        .await;

        // 5b. Rejected policy replacement rolls back stored policies.
        let set2 = read_json(&mut peer_read).await.unwrap();
        let set2_id = set2["request_id"].as_str().unwrap().to_owned();
        assert_eq!(
            set2["request"]["servers"]["vault"]["tools"],
            json!([{ "name": "lookup", "permission_policy": "always_deny" }])
        );
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": set2_id,
                    "error": "rejected"
                }
            }),
        )
        .await;

        // 5c. ExistingSdk after rollback still sends original policies.
        let set3 = read_json(&mut peer_read).await.unwrap();
        let set3_id = set3["request_id"].as_str().unwrap().to_owned();
        assert_eq!(
            set3["request"]["servers"]["vault"]["tools"],
            json!([
                { "name": "lookup", "permission_policy": "always_ask" },
                { "name": "purge", "permission_policy": "always_deny" }
            ])
        );
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": set3_id,
                    "response": { "added": [], "removed": ["remote"], "errors": {} }
                }
            }),
        )
        .await;

        // 5d. Explicit empty tool policies clears rules on wire (`"tools": []`),
        // and subsequent ExistingSdk omits `"tools"`.
        let set4 = read_json(&mut peer_read).await.unwrap();
        let set4_id = set4["request_id"].as_str().unwrap().to_owned();
        assert_eq!(
            set4["request"]["servers"]["vault"],
            json!({ "type": "sdk", "name": "vault", "tools": [] })
        );
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": set4_id,
                    "response": { "added": [], "removed": [], "errors": {} }
                }
            }),
        )
        .await;

        let set5 = read_json(&mut peer_read).await.unwrap();
        let set5_id = set5["request_id"].as_str().unwrap().to_owned();
        assert_eq!(
            set5["request"]["servers"]["vault"],
            json!({ "type": "sdk", "name": "vault" })
        );
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": set5_id,
                    "response": { "added": [], "removed": [], "errors": {} }
                }
            }),
        )
        .await;

        assert!(read_json(&mut peer_read).await.is_none());
    });

    let vault = McpServer::new("vault", "1.0.0")
        .unwrap()
        .always_load(true)
        .tool_with_options(
            "lookup",
            "Lookup a vault key",
            json!({
                "type": "object",
                "properties": { "key": { "type": "string" } },
                "required": ["key"]
            }),
            McpToolOptions::new()
                .with_annotations(McpToolAnnotations::new().with_read_only(true))
                .with_search_hint("read vault key")
                .with_output_schema(json!({
                    "type": "object",
                    "properties": {
                        "found": { "type": "boolean" },
                        "key": { "type": "string" }
                    },
                    "required": ["found", "key"]
                }))
                .with_permission_policy(McpToolPermissionPolicy::AlwaysAsk),
            |args| async move {
                let key = args["key"].as_str().unwrap().to_owned();
                Ok(McpToolResult::text("found")
                    .with_structured_content(json!({ "found": true, "key": key })))
            },
        )
        .unwrap()
        .tool_with_options(
            "purge",
            "Purge all vault keys",
            json!({ "type": "object", "properties": {} }),
            McpToolOptions::new().with_permission_policy(McpToolPermissionPolicy::AlwaysDeny),
            |_| async { Ok(McpToolResult::text("never")) },
        )
        .unwrap();

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .request_timeout(Duration::from_secs(5))
            .ask_when_auto_mode_cannot_check(true)
            .sdk_mcp_server(vault)
            .can_use_tool(|req| async move {
                assert!(req.auto_mode_unchecked);
                assert_eq!(req.title.as_deref(), Some("Approve vault lookup"));
                PermissionDecision::allow()
            })
            .hook(HookEvent::Elicitation, Some("vault"), |_| async {
                HookOutput::elicitation(ElicitationResult::accept())
            })
            .on_elicitation(|req| async move {
                assert_eq!(req.server_name(), "vault");
                assert_eq!(req.mode, Some(ElicitationMode::Form));
                ElicitationResult::accept_with_content(json!({ "code": "123456" }))
            })
            .build(),
    )
    .await
    .unwrap();

    ready_for_set_rx.await.unwrap();

    let remote = McpServerConfig::Http {
        url: "https://example.invalid/mcp".into(),
        headers: BTreeMap::new(),
    }
    .with_tool_policies([McpServerToolPolicy::always_allow("fetch")
        .with_org_max_permission(McpOrgMaxPermission::Ask)]);

    let res1 = client
        .set_mcp_servers(BTreeMap::from([
            ("vault".into(), McpServerConfig::ExistingSdk),
            ("remote".into(), remote),
        ]))
        .await
        .unwrap();
    assert_eq!(res1.added, ["remote"]);

    // Rejected policy replacement rolls back.
    let rejected = client
        .set_mcp_servers(BTreeMap::from([(
            "vault".into(),
            McpServerConfig::ExistingSdk
                .with_tool_policies([McpServerToolPolicy::always_deny("lookup")]),
        )]))
        .await;
    assert!(matches!(rejected, Err(Error::ControlRejected { .. })));

    // Original policies still re-sent after rollback.
    let res3 = client
        .set_mcp_servers(BTreeMap::from([(
            "vault".into(),
            McpServerConfig::ExistingSdk,
        )]))
        .await
        .unwrap();
    assert_eq!(res3.removed, ["remote"]);

    // Clear policies explicitly, then verify next ExistingSdk omits `tools`.
    let _ = client
        .set_mcp_servers(BTreeMap::from([(
            "vault".into(),
            McpServerConfig::ExistingSdk.with_tool_policies([]),
        )]))
        .await
        .unwrap();
    let _ = client
        .set_mcp_servers(BTreeMap::from([(
            "vault".into(),
            McpServerConfig::ExistingSdk,
        )]))
        .await
        .unwrap();

    client.close().await.unwrap();
    peer_task.await.unwrap();
}

#[tokio::test]
async fn unhandled_elicitation_auto_declines_over_live_transport() {
    let (transport, peer) = pair_transport();
    let (peer_read, mut peer_write) = tokio::io::split(peer);
    let mut peer_read = BufReader::new(peer_read);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();

    let peer_task = tokio::spawn(async move {
        let init = read_json(&mut peer_read).await.unwrap();
        let init_id = init["request_id"].as_str().unwrap().to_owned();
        write_json(
            &mut peer_write,
            &json!({
                "type": "control_response",
                "response": { "subtype": "success", "request_id": init_id, "response": {} }
            }),
        )
        .await;

        write_json(
            &mut peer_write,
            &json!({
                "type": "control_request",
                "request_id": "el_auto",
                "request": {
                    "subtype": "elicitation",
                    "mcp_server_name": "oauth",
                    "message": "Open browser",
                    "mode": "url",
                    "url": "https://example.invalid/oauth",
                    "elicitation_id": "el-9"
                }
            }),
        )
        .await;
        let reply = read_json(&mut peer_read).await.unwrap();
        assert_eq!(reply["response"]["request_id"], "el_auto");
        assert_eq!(reply["response"]["subtype"], "success");
        assert_eq!(
            reply["response"]["response"],
            json!({ "action": ElicitationAction::Decline })
        );
        let _ = done_tx.send(());
        assert!(read_json(&mut peer_read).await.is_none());
    });

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .request_timeout(Duration::from_secs(5))
            .build(),
    )
    .await
    .unwrap();

    done_rx.await.unwrap();
    client.close().await.unwrap();
    peer_task.await.unwrap();
}
