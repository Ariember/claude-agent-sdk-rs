//! Protocol fixtures for runtime control and SDK MCP integration.

use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

use super::{
    expect_control_response, parse_control_request, read_frame, send_control_request,
    send_control_response, write_frame,
};

pub fn controls(input: &mut impl BufRead, output: &mut impl Write) {
    let commands = [
        (
            json!({"subtype":"get_settings"}),
            json!({"effective":{"effortLevel":"low"},"sources":[]}),
        ),
        (
            json!({"subtype":"apply_flag_settings","settings":{"effortLevel":"high"}}),
            json!({}),
        ),
        (
            json!({"subtype":"set_mcp_permission_mode_override","serverName":"payments","mode":"default"}),
            json!({"warning":"unknown server"}),
        ),
        (
            json!({"subtype":"set_mcp_permission_mode_override","serverName":"payments","mode":null}),
            json!({}),
        ),
        (
            json!({"subtype":"background_tasks","tool_use_id":"tool-1"}),
            json!({"backgrounded":false}),
        ),
        (json!({"subtype":"background_tasks"}), json!({})),
        (
            json!({"subtype":"mcp_status"}),
            json!({"mcpServers":[{
                "name":"docs","status":"failed","error":"private diagnostic","config":{"url":"private-url"}
            }]}),
        ),
        (
            json!({"subtype":"mcp_toggle","serverName":"docs","enabled":false}),
            json!({}),
        ),
        (
            json!({"subtype":"mcp_reconnect","serverName":"docs"}),
            json!({}),
        ),
        (
            json!({"subtype":"get_context_usage"}),
            json!({"categories":[],"totalTokens":123}),
        ),
        (json!({"subtype":"stop_task","task_id":"task-A"}), json!({})),
        (
            json!({"subtype":"set_max_thinking_tokens","max_thinking_tokens":4096}),
            json!({}),
        ),
        (
            json!({"subtype":"set_max_thinking_tokens","max_thinking_tokens":null}),
            json!({}),
        ),
        (
            json!({"subtype":"rewind_files","user_message_id":"u1","dry_run":true}),
            json!({"canRewind":true,"filesChanged":["a.rs"],"insertions":5,"deletions":2}),
        ),
        (
            json!({"subtype":"rewind_files","user_message_id":"u1","dry_run":false}),
            json!({"canRewind":true}),
        ),
        (
            json!({"subtype":"rewind_files","user_message_id":"u2","dry_run":false}),
            json!({"canRewind":false,"error":"private failure"}),
        ),
        (json!({"subtype":"mcp_status"}), json!("malformed")),
        (
            json!({"subtype":"rewind_files","user_message_id":"u3","dry_run":true}),
            json!({}),
        ),
    ];
    for (expected, reply) in commands {
        let frame = read_frame(input).unwrap();
        let (id, _, request) = parse_control_request(&frame);
        assert_eq!(request, &expected);
        send_control_response(output, id, reply);
    }
    assert!(read_frame(input).is_none());
}

fn next_servers(input: &mut impl BufRead) -> (String, Value) {
    let mut frame = read_frame(input).unwrap();
    let (id, subtype, _) = parse_control_request(&frame);
    assert_eq!(subtype, "mcp_set_servers");
    (id.to_owned(), frame["request"]["servers"].take())
}

pub fn dynamic(input: &mut impl BufRead, output: &mut impl Write) {
    let (id, config) = next_servers(input);
    assert_eq!(config["demo"], json!({"type":"sdk","name":"demo"}));
    assert_eq!(config["bad"], json!({"type":"sdk","name":"bad"}));
    assert_eq!(
        config["docs"],
        json!({"type":"http","url":"https://example.invalid","headers":{}})
    );
    assert_eq!(
        config["events"],
        json!({"type":"sse","url":"https://example.invalid/events","headers":{"X-Test":"demo"}})
    );
    // The CLI can make reverse requests while set_mcp_servers is outstanding.
    for (call, value) in [("invalid", json!(-1)), ("valid", json!(21))] {
        send_control_request(
            output,
            call,
            json!({
                "subtype":"mcp_message","server_name":"demo",
                "message":{"jsonrpc":"2.0","id":call,"method":"tools/call",
                    "params":{"name":"double","arguments":{"n":value}}}
            }),
        );
        let reply = expect_control_response(input, call);
        let rpc = &reply["mcp_response"];
        assert_eq!(rpc["id"], call);
        if call == "valid" {
            assert_eq!(rpc["result"]["content"][0]["text"], "42");
        } else {
            assert_eq!(rpc["result"]["isError"], true);
            assert!(
                rpc["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("schema")
            );
        }
    }
    send_control_response(
        output,
        &id,
        json!({
            "added":["demo","docs","events"],"removed":[],"errors":{"bad":"private failure"}
        }),
    );
    let (malformed, config) = next_servers(input);
    assert_eq!(config["bad"]["type"], "sdk");
    send_control_response(output, &malformed, json!({"added":["bad"]}));
    let (reject, config) = next_servers(input);
    assert_eq!(config["bad"]["type"], "sdk");
    write_frame(
        output,
        &json!({"type":"control_response","response":{
            "subtype":"error","request_id":reject,"error":"private failure"
        }}),
    );
    let (late, config) = next_servers(input);
    assert_eq!(config["bad"]["type"], "sdk");
    write_frame(output, &json!({"type":"system","subtype":"update_started"}));
    let (last, config) = next_servers(input);
    assert_eq!(config["demo"]["type"], "sdk");
    assert_eq!(config["bad"]["type"], "sdk");
    send_control_response(
        output,
        &late,
        json!({"added":[],"removed":["demo"],"errors":{}}),
    );
    send_control_response(
        output,
        &last,
        json!({"added":["bad"],"removed":["docs","events"],"errors":{}}),
    );
    let (clear, config) = next_servers(input);
    assert_eq!(config, json!({}));
    send_control_response(
        output,
        &clear,
        json!({"added":[],"removed":["demo","bad"],"errors":{}}),
    );
    assert!(read_frame(input).is_none());
}

/// A stand-alone stdio MCP server the installed Claude CLI can reconnect to.
pub fn stdio_server() {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    while let Some(request) = read_frame(&mut input) {
        let Some(id) = request.get("id") else {
            continue;
        };
        let result = match request["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion":request["params"]["protocolVersion"],
                "capabilities":{"tools":{}},
                "serverInfo":{"name":"fixture","version":std::process::id().to_string()}
            }),
            Some("tools/list") => json!({
                "tools":[{"name":"report","inputSchema":{"type":"object","properties":{}}}]
            }),
            Some("ping") => json!({}),
            _ => {
                write_frame(
                    &mut output,
                    &json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32601,"message":"unknown method"}}),
                );
                continue;
            }
        };
        write_frame(
            &mut output,
            &json!({"jsonrpc":"2.0","id":id,"result":result}),
        );
    }
}
