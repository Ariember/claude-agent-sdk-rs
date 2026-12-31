use std::{
    io,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;
use crate::ClaudeOptions;

fn add_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "a": { "type": "integer" },
            "b": { "type": "integer" }
        },
        "required": ["a", "b"],
        "additionalProperties": false
    })
}

fn empty_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

#[test]
fn rejects_empty_server_or_tool_names_duplicates_and_bad_schemas() {
    for (name, version) in [
        ("", "1.0.0"),
        ("  ", "1.0.0"),
        ("math", ""),
        ("math", " \t "),
    ] {
        assert!(matches!(
            McpServer::new(name, version),
            Err(Error::InvalidOption(_))
        ));
    }
    for name in ["", "   ", "bad name", "invalid/path", &"a".repeat(129)] {
        let result = McpServer::new("math", "1.0.0").unwrap().tool(
            name,
            "desc",
            empty_object_schema(),
            |_| async { Ok(McpToolResult::text("ok")) },
        );
        assert!(matches!(result, Err(Error::InvalidOption(_))));
    }

    let duplicate = McpServer::new("math", "1.0.0")
        .unwrap()
        .tool("add", "first", add_schema(), |_| async {
            Ok(McpToolResult::text("1"))
        })
        .unwrap()
        .tool("add", "second", add_schema(), |_| async {
            Ok(McpToolResult::text("2"))
        });
    assert!(matches!(duplicate, Err(Error::InvalidOption(_))));

    // Root schema must be type: "object".
    let non_object_root = McpServer::new("math", "1.0.0").unwrap().tool(
        "bad",
        "bad root",
        json!({"type": "string"}),
        |_| async { Ok(McpToolResult::text("never")) },
    );
    assert!(non_object_root.is_err());

    // Malformed JSON Schema keyword and external $ref both fail compilation.
    let invalid_schema = McpServer::new("math", "1.0.0").unwrap().tool(
        "bad",
        "invalid schema",
        json!({"type": "object", "required": "not-an-array"}),
        |_| async { Ok(McpToolResult::text("never")) },
    );
    assert!(matches!(invalid_schema, Err(Error::InvalidOption(_))));

    let remote_ref = McpServer::new("math", "1.0.0").unwrap().tool(
        "remote",
        "external ref",
        json!({"type": "object", "$ref": "https://example.invalid/secret.json"}),
        |_| async { Ok(McpToolResult::text("never")) },
    );
    assert!(matches!(remote_ref, Err(Error::InvalidOption(_))));
    assert!(!format!("{remote_ref:?}").contains("secret.json"));
}

#[test]
fn tool_result_constructors_serialize_in_mcp_format() {
    assert_eq!(
        serde_json::to_value(McpToolResult::text("hello")).unwrap(),
        json!({
            "content": [{ "type": "text", "text": "hello" }]
        })
    );
    assert_eq!(
        serde_json::to_value(McpToolResult::error("denied")).unwrap(),
        json!({
            "content": [{ "type": "text", "text": "denied" }],
            "isError": true
        })
    );
    assert_eq!(
        serde_json::to_value(
            McpToolResult::image("AQID", "image/png")
                .with_content(McpContent::text("caption"))
                .with_is_error(true)
        )
        .unwrap(),
        json!({
            "content": [
                { "type": "image", "data": "AQID", "mimeType": "image/png" },
                { "type": "text", "text": "caption" }
            ],
            "isError": true
        })
    );
}

#[tokio::test]
async fn handles_initialize_notifications_ping_and_tools_list() {
    let server = McpServer::new("calc", "2.1.0")
        .unwrap()
        .tool("add", "Add two integers", add_schema(), |_| async {
            Ok(McpToolResult::text("0"))
        })
        .unwrap()
        .tool("noop", "No arguments", empty_object_schema(), |_| async {
            Ok(McpToolResult::text("ok"))
        })
        .unwrap();

    // Negotiates a supported protocol version requested by the client.
    let init = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": "init-1",
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "claude-code", "version": "2.1.0" }
            }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        init,
        json!({
            "jsonrpc": "2.0",
            "id": "init-1",
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "calc", "version": "2.1.0" }
            }
        })
    );

    // Falls back to the default supported version when client requests an unknown version.
    let fallback_init = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "protocolVersion": "2099-01-01" }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fallback_init["result"]["protocolVersion"],
        DEFAULT_PROTOCOL_VERSION
    );

    for params in [
        Value::Null,
        json!({}),
        json!({"protocolVersion": 5}),
        json!({"protocolVersion": " "}),
    ] {
        let reply = server
            .handle_message(json!({
                "jsonrpc":"2.0", "id":3, "method":"initialize", "params":params
            }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply["id"], 3);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    // Notifications omit id and return Ok(None).
    assert_eq!(
        server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": 7 }
            }))
            .await
            .unwrap(),
        None
    );

    // Notification with an id is rejected while preserving id.
    let bad_notif = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "notifications/initialized"
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bad_notif["id"], 3);
    assert_eq!(bad_notif["error"]["code"], INVALID_REQUEST);

    // Ping preserves numeric or string id.
    let ping = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "ping"
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ping, json!({ "jsonrpc": "2.0", "id": 7, "result": {} }));

    // tools/list preserves registration order and schemas.
    let list = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": "list-1",
            "method": "tools/list",
            "params": {}
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(list["id"], "list-1");
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "add");
    assert_eq!(tools[0]["description"], "Add two integers");
    assert_eq!(tools[0]["inputSchema"], add_schema());
    assert_eq!(tools[1]["name"], "noop");
}

#[tokio::test]
async fn validates_arguments_before_dispatch_and_redacts_errors() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_add = Arc::clone(&calls);

    let server = McpServer::new("calc", "1.0.0")
        .unwrap()
        .tool("add", "Add two integers", add_schema(), move |args| {
            let calls = Arc::clone(&calls_add);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let a = args["a"].as_i64().unwrap();
                let b = args["b"].as_i64().unwrap();
                Ok(McpToolResult::text((a + b).to_string()))
            }
        })
        .unwrap()
        .tool(
            "zero_arg",
            "Zero arg tool",
            empty_object_schema(),
            |args| async move {
                assert_eq!(args, json!({}));
                Ok(McpToolResult::text("empty-ok"))
            },
        )
        .unwrap()
        .tool(
            "soft_err",
            "Returns tool error",
            empty_object_schema(),
            |_| async { Ok(McpToolResult::error("cannot divide by zero")) },
        )
        .unwrap()
        .tool(
            "hard_err",
            "Returns SDK error",
            empty_object_schema(),
            |_| async { Err(Error::from(io::Error::other("C:/private/secret-token.key"))) },
        )
        .unwrap();

    // Valid arguments execute the handler.
    let ok = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "add",
                "arguments": { "a": 4, "b": 6 },
                "_meta": { "progressToken": 1 }
            }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ok,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "result": {
                "content": [{ "type": "text", "text": "10" }]
            }
        })
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Omitted arguments default to {} for zero-argument tools.
    let zero = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": "z1",
            "method": "tools/call",
            "params": { "name": "zero_arg" }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(zero["result"]["content"][0]["text"], "empty-ok");

    // Invalid arguments must NOT execute the handler and must NOT leak secret values.
    for bad_args in [
        json!({ "a": "secret-val", "b": 2 }),
        json!({ "a": 1 }),
        json!({ "a": 1, "b": 2, "secret-extra": true }),
        json!(["secret-array"]),
        Value::Null,
    ] {
        let reply = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": { "name": "add", "arguments": bad_args }
            }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply["id"], 11);
        if bad_args.is_object() {
            assert_eq!(reply["result"]["isError"], true);
            assert!(
                reply["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("schema")
            );
        } else {
            assert_eq!(reply["error"]["code"], INVALID_PARAMS);
        }
        let serialized = reply.to_string();
        assert!(!serialized.contains("secret-"));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Unknown tool returns -32602 without echoing the tool name.
    let unknown = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": { "name": "secret-missing-tool", "arguments": {} }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unknown["id"], 12);
    assert_eq!(unknown["error"]["code"], INVALID_PARAMS);
    assert!(!unknown.to_string().contains("secret-missing-tool"));

    // Tool-level error result passes through as a normal JSON-RPC result with isError: true.
    let soft = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": { "name": "soft_err", "arguments": {} }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        soft,
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "result": {
                "content": [{ "type": "text", "text": "cannot divide by zero" }],
                "isError": true
            }
        })
    );

    // Internal handler Err(_) returns -32603, preserves id, and redacts error details.
    let hard = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": "err-14",
            "method": "tools/call",
            "params": { "name": "hard_err", "arguments": {} }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hard["id"], "err-14");
    assert_eq!(hard["error"]["code"], INTERNAL_ERROR);
    assert!(!hard.to_string().contains("secret-token"));
    assert!(!hard.to_string().contains("C:/private"));
}

#[tokio::test]
async fn handles_jsonrpc_envelope_and_method_errors() {
    let server = McpServer::new("calc", "1.0.0").unwrap();

    let non_obj = server
        .handle_message(json!("secret-payload"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(non_obj["id"], Value::Null);
    assert_eq!(non_obj["error"]["code"], INVALID_REQUEST);
    assert!(!non_obj.to_string().contains("secret-payload"));

    let bad_version = server
        .handle_message(json!({ "jsonrpc": "1.0", "id": 5, "method": "ping" }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bad_version["id"], 5);
    assert_eq!(bad_version["error"]["code"], INVALID_REQUEST);

    for id in [Value::Null, json!(false), json!(1.5), json!([])] {
        let bad_id = server
            .handle_message(json!({ "jsonrpc": "2.0", "id": id, "method": "ping" }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bad_id["id"], Value::Null);
        assert_eq!(bad_id["error"]["code"], INVALID_REQUEST);
    }

    let missing_method = server
        .handle_message(json!({ "jsonrpc": "2.0", "id": "m1" }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(missing_method["id"], "m1");
    assert_eq!(missing_method["error"]["code"], INVALID_REQUEST);

    let unknown_method = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "secret/unsupported"
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unknown_method["id"], 99);
    assert_eq!(unknown_method["error"]["code"], METHOD_NOT_FOUND);
    assert!(!unknown_method.to_string().contains("secret/unsupported"));
}

#[tokio::test]
async fn builder_sdk_mcp_server_coexists_with_raw_mcp_server() {
    let server = McpServer::new("typed", "1.0.0")
        .unwrap()
        .tool(
            "echo",
            "Echo text",
            json!({
                "type": "object",
                "properties": { "msg": { "type": "string" } },
                "required": ["msg"]
            }),
            |args| async move { Ok(McpToolResult::text(args["msg"].as_str().unwrap())) },
        )
        .unwrap();

    let options = ClaudeOptions::builder()
        .sdk_mcp_server(server)
        .mcp_server("raw", |msg| async move {
            Ok(Some(json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": { "raw": true }
            })))
        })
        .build();

    options.validate().unwrap();
    assert!(options.handlers.servers.contains_key("typed"));
    assert!(options.handlers.servers.contains_key("raw"));
    let args = options.args();
    let mcp_config = args
        .windows(2)
        .find_map(|pair| (pair[0] == "--mcp-config").then_some(pair[1].as_str()))
        .unwrap();
    let parsed: Value = serde_json::from_str(mcp_config).unwrap();
    assert_eq!(
        parsed["mcpServers"]["typed"],
        json!({ "type": "sdk", "name": "typed" })
    );
    assert_eq!(
        parsed["mcpServers"]["raw"],
        json!({ "type": "sdk", "name": "raw" })
    );

    let typed_reply = (options.handlers.servers["typed"])(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "echo", "arguments": { "msg": "hi" } }
    }))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(typed_reply["result"]["content"][0]["text"], "hi");

    let raw_reply = (options.handlers.servers["raw"])(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "ping"
    }))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(raw_reply["result"]["raw"], true);
}

#[tokio::test]
async fn supports_annotations_search_hints_instructions_structured_results_and_policies() {
    let output_schema = json!({
        "type": "object",
        "properties": {
            "sum": { "type": "integer" }
        },
        "required": ["sum"],
        "additionalProperties": false
    });

    let server = McpServer::new("analytics", "1.0.0")
        .unwrap()
        .instructions("Use structured_sum for exact totals.")
        .always_load(true)
        .tool_with_options(
            "structured_sum",
            "Compute sum and return structured result",
            add_schema(),
            McpToolOptions::new()
                .with_annotations(
                    McpToolAnnotations::new()
                        .with_title("Structured Sum")
                        .with_read_only(true)
                        .with_destructive(false)
                        .with_idempotent(true)
                        .with_open_world(false),
                )
                .with_search_hint("add integers structured math")
                .with_max_result_size_chars(128_000)
                .with_output_schema(output_schema.clone())
                .with_permission_policy(McpToolPermissionPolicy::AlwaysAsk)
                .with_meta_entry("vendor/version", json!(2)),
            |args| async move {
                let sum = args["a"].as_i64().unwrap() + args["b"].as_i64().unwrap();
                let mut meta = Map::new();
                meta.insert("traceId".into(), json!("t-1"));
                Ok(McpToolResult::text(format!("sum={sum}"))
                    .with_structured_content(json!({ "sum": sum }))
                    .with_content(McpContent::resource_link("https://example.invalid/r", "r"))
                    .with_content(McpContent::audio("AAAA", "audio/wav"))
                    .with_content(McpContent::resource(McpEmbeddedResource::text(
                        "file:///note.txt",
                        "ok",
                    )))
                    .with_meta(meta))
            },
        )
        .unwrap()
        .tool_with_options(
            "deferred_drop",
            "Destructive deferred tool",
            empty_object_schema(),
            McpToolOptions::new()
                .with_always_load(false)
                .with_output_schema(output_schema.clone())
                .with_permission_policy(McpToolPermissionPolicy::AlwaysDeny),
            |_| async { Ok(McpToolResult::error("blocked in handler")) },
        )
        .unwrap()
        .tool_with_options(
            "bad_structured",
            "Returns malformed structured output",
            empty_object_schema(),
            McpToolOptions::new().with_output_schema(output_schema.clone()),
            |_| async { Ok(McpToolResult::structured(json!({ "wrong": "secret-val" }))) },
        )
        .unwrap()
        .tool(
            "non_object_structured",
            "Returns non-object structuredContent",
            empty_object_schema(),
            |_| async { Ok(McpToolResult::structured(json!(["secret-item"]))) },
        )
        .unwrap();

    // Per-tool policies are captured in registration order.
    assert_eq!(
        server.tool_policies(),
        [
            McpServerToolPolicy::always_ask("structured_sum"),
            McpServerToolPolicy::always_deny("deferred_drop"),
        ]
    );

    // Initialize includes instructions.
    let init = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        init["result"]["instructions"],
        "Use structured_sum for exact totals."
    );

    // tools/list emits annotations, outputSchema, and _meta (with per-tool alwaysLoad override).
    let list = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }))
        .await
        .unwrap()
        .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools[0]["annotations"],
        json!({
            "title": "Structured Sum",
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        })
    );
    assert_eq!(tools[0]["outputSchema"], output_schema);
    assert_eq!(
        tools[0]["_meta"],
        json!({
            "anthropic/alwaysLoad": true,
            "anthropic/searchHint": "add integers structured math",
            "anthropic/maxResultSizeChars": 128_000,
            "vendor/version": 2
        })
    );
    assert_eq!(tools[1]["_meta"], json!({ "anthropic/alwaysLoad": false }));
    assert!(tools[1].get("annotations").is_none());

    // Valid structuredContent + rich content blocks pass through.
    let ok = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "structured_sum", "arguments": { "a": 7, "b": 8 } }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ok["result"]["structuredContent"], json!({ "sum": 15 }));
    assert_eq!(ok["result"]["_meta"], json!({ "traceId": "t-1" }));
    assert_eq!(ok["result"]["content"][1]["type"], "resource_link");
    assert_eq!(ok["result"]["content"][2]["type"], "audio");
    assert_eq!(ok["result"]["content"][3]["type"], "resource");

    // Tool-level isError bypasses outputSchema enforcement (matches MCP SDK).
    let tool_err = server
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "deferred_drop", "arguments": {} }
        }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tool_err["result"]["isError"], true);

    // Invalid structuredContent fails with redacted JSON-RPC internal error.
    for tool_name in ["bad_structured", "non_object_structured"] {
        let reply = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": tool_name, "arguments": {} }
            }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply["error"]["code"], INTERNAL_ERROR);
        assert!(!reply.to_string().contains("secret-"));
    }

    // Rejects invalid search_hint, zero max_result_size_chars, and SDK always_allow.
    assert!(matches!(
        McpServer::new("s", "1").unwrap().tool_with_options(
            "t",
            "d",
            empty_object_schema(),
            McpToolOptions::new().with_search_hint("   "),
            |_| async { Ok(McpToolResult::text("ok")) }
        ),
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        McpServer::new("s", "1").unwrap().tool_with_options(
            "t",
            "d",
            empty_object_schema(),
            McpToolOptions::new().with_max_result_size_chars(0),
            |_| async { Ok(McpToolResult::text("ok")) }
        ),
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        McpServer::new("s", "1")
            .unwrap()
            .tool_policy("t", McpToolPermissionPolicy::AlwaysAllow),
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        McpServer::new("s", "1")
            .unwrap()
            .with_tool_policies([McpServerToolPolicy::always_ask("t")
                .with_org_max_permission(McpOrgMaxPermission::Ask)]),
        Err(Error::InvalidOption(_))
    ));
}
