mod edge;
mod runtime;

use std::io::{self, BufRead, Write};
use std::process;

use serde_json::{Value, json};

struct State {
    has_permission_prompt_tool: bool,
    has_partial_messages: bool,
    hooks: Value,
    turn: u64,
    model: String,
    mode: String,
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--mcp-stdio") {
        return runtime::stdio_server();
    }
    if edge::run() {
        return;
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    validate_base_args(&args);

    let mut state = State {
        has_permission_prompt_tool: has_option(&args, "--permission-prompt-tool", "stdio"),
        has_partial_messages: has_flag(&args, "--include-partial-messages"),
        hooks: Value::Null,
        turn: 0,
        model: "default".to_owned(),
        mode: "default".to_owned(),
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    // First frame must be the initialize control request.
    let Some(init_frame) = read_frame(&mut reader) else {
        return;
    };
    handle_initialize(&init_frame, &mut state, &mut writer);

    // Main NDJSON loop: process control requests and user turns until stdin EOF.
    while let Some(frame) = read_frame(&mut reader) {
        match frame.get("type").and_then(Value::as_str) {
            Some("control_request") => handle_control_request(&frame, &mut state, &mut writer),
            Some("user") => handle_user_turn(&frame, &mut state, &mut reader, &mut writer),
            _ => fail("unexpected frame type"),
        }
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("mock-claude protocol error: {msg}");
    process::exit(1);
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

fn has_option(args: &[String], flag: &str, expected: &str) -> bool {
    let joined = format!("{flag}={expected}");
    args.iter().any(|arg| arg == &joined)
        || args
            .windows(2)
            .any(|pair| pair[0] == flag && pair[1] == expected)
}

fn validate_base_args(args: &[String]) {
    if !has_flag(args, "--print") {
        fail("missing required flag --print");
    }
    if !has_flag(args, "--verbose") {
        fail("missing required flag --verbose");
    }
    if !has_option(args, "--input-format", "stream-json") {
        fail("missing required option --input-format stream-json");
    }
    if !has_option(args, "--output-format", "stream-json") {
        fail("missing required option --output-format stream-json");
    }
}

fn read_frame<R: BufRead>(reader: &mut R) -> Option<Value> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .unwrap_or_else(|err| fail(&format!("stdin read error: {err}")));
        if n == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed)
            .unwrap_or_else(|err| fail(&format!("invalid JSON line: {err}")));
        return Some(value);
    }
}

fn write_frame<W: Write>(writer: &mut W, value: &Value) {
    serde_json::to_writer(&mut *writer, value)
        .unwrap_or_else(|err| fail(&format!("stdout serialize error: {err}")));
    writer
        .write_all(b"\n")
        .and_then(|_| writer.flush())
        .unwrap_or_else(|err| fail(&format!("stdout flush error: {err}")));
}

fn send_control_response<W: Write>(writer: &mut W, request_id: &str, payload: Value) {
    write_frame(
        writer,
        &json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": payload
            }
        }),
    );
}

fn send_control_request<W: Write>(writer: &mut W, request_id: &str, request: Value) {
    write_frame(
        writer,
        &json!({
            "type": "control_request",
            "request_id": request_id,
            "request": request
        }),
    );
}

fn expect_control_response(reader: &mut impl BufRead, id: &str) -> Value {
    let mut frame = read_frame(reader).expect("expected a control response");
    assert!(frame["type"] == "control_response");
    let reply = &mut frame["response"];
    assert!(reply["request_id"] == id);
    assert!(reply["subtype"] == "success");
    assert!(reply["response"].is_object());
    reply["response"].take()
}

fn send_result<W: Write>(writer: &mut W, state: &State, result_text: &str) {
    write_frame(
        writer,
        &json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "mock",
            "duration_ms": 1,
            "duration_api_ms": 1,
            "num_turns": 1,
            "result": result_text,
            "turn": state.turn,
            "model": state.model,
            "mode": state.mode
        }),
    );
}

fn parse_control_request(frame: &Value) -> (&str, &str, &Value) {
    assert!(frame["type"] == "control_request");
    let id = frame["request_id"].as_str().expect("missing request_id");
    let request = &frame["request"];
    let subtype = request["subtype"]
        .as_str()
        .expect("missing request.subtype");
    (id, subtype, request)
}

fn handle_initialize(frame: &Value, state: &mut State, writer: &mut impl Write) {
    let (id, subtype, request) = parse_control_request(frame);
    assert!(subtype == "initialize");
    state.hooks = request.get("hooks").expect("missing hooks field").clone();
    assert!(state.hooks.is_null() || state.hooks.is_object());
    let mut response = json!({ "hooks_applied": true, "mock": true });
    let mut args = std::env::args().skip(1);
    if let Some(path) = args.next().filter(|arg| arg.ends_with("cli.js")) {
        assert_eq!(std::fs::read_to_string(path).unwrap(), "rust-argv-fixture");
        response["execPath"] = json!(std::env::current_exe().unwrap());
        response["argv"] = json!(args.collect::<Vec<_>>());
    }
    send_control_response(writer, id, response);
}

fn handle_control_request<W: Write>(frame: &Value, state: &mut State, writer: &mut W) {
    let (request_id, subtype, request) = parse_control_request(frame);
    match subtype {
        "set_model" => {
            let model = match request.get("model") {
                Some(Value::String(m)) => m.clone(),
                Some(Value::Null) => "default".to_owned(),
                _ => fail("invalid set_model value"),
            };
            state.model = model;
            send_control_response(writer, request_id, json!({ "model": state.model }));
        }
        "set_permission_mode" => {
            let mode = request
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or_else(|| fail("set_permission_mode missing mode string"))
                .to_owned();
            state.mode = mode;
            send_control_response(writer, request_id, json!({ "mode": state.mode }));
        }
        "interrupt" => {
            send_control_response(writer, request_id, json!({}));
        }
        _ => fail("unsupported control_request subtype"),
    }
}

fn extract_user_prompt(frame: &Value) -> String {
    if frame.get("parent_tool_use_id") != Some(&Value::Null) {
        fail("user frame must have parent_tool_use_id = null");
    }
    if frame.get("session_id").and_then(Value::as_str) != Some("default") {
        fail("user frame must have session_id = \"default\"");
    }
    let msg = frame
        .get("message")
        .and_then(Value::as_object)
        .unwrap_or_else(|| fail("user frame missing message object"));
    if msg.get("role").and_then(Value::as_str) != Some("user") {
        fail("user.message.role must be \"user\"");
    }
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .find_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block.get("text").and_then(Value::as_str).map(str::to_owned)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| fail("user.message.content array contains no text block")),
        _ => fail("invalid user.message.content"),
    }
}

fn handle_user_turn<R: BufRead, W: Write>(
    frame: &Value,
    state: &mut State,
    reader: &mut R,
    writer: &mut W,
) {
    let prompt = extract_user_prompt(frame);
    state.turn += 1;

    match prompt.as_str() {
        "stream" => run_stream_scenario(state, writer),
        "permissions" => run_permissions_scenario(state, reader, writer),
        "hooks" => run_hooks_scenario(state, reader, writer),
        "interrupt" => run_interrupt_scenario(state, reader, writer),
        "mcp" => run_mcp_scenario(state, reader, writer),
        _ => send_result(writer, state, &format!("echo:{prompt}")),
    }
}

fn run_stream_scenario<W: Write>(state: &State, writer: &mut W) {
    if !state.has_partial_messages {
        fail("stream scenario requires --include-partial-messages");
    }

    write_frame(
        writer,
        &json!({
            "type": "system",
            "subtype": "init",
            "session_id": "mock",
            "future_field": 42
        }),
    );
    write_frame(
        writer,
        &json!({
            "type": "stream_event",
            "session_id": "mock",
            "uuid": "se-1",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": {
                    "type": "text_delta",
                    "text": "hi"
                }
            }
        }),
    );
    write_frame(
        writer,
        &json!({
            "type": "assistant",
            "session_id": "mock",
            "uuid": "asst-1",
            "message": {
                "id": "msg-1",
                "role": "assistant",
                "model": state.model,
                "stop_reason": "tool_use",
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "demo" } },
                    { "type": "future_block", "x": 7 }
                ]
            }
        }),
    );
    write_frame(
        writer,
        &json!({
            "type": "user",
            "session_id": "mock",
            "uuid": "usr-1",
            "parent_tool_use_id": "t1",
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "content": "ok", "is_error": false }
                ]
            }
        }),
    );
    write_frame(writer, &json!({ "type": "future_message", "data": 123 }));
    send_result(writer, state, "done");
}

fn run_permissions_scenario<R: BufRead, W: Write>(state: &State, reader: &mut R, writer: &mut W) {
    if !state.has_permission_prompt_tool {
        fail("permissions scenario requires --permission-prompt-tool stdio");
    }

    let cases = [
        (
            "perm-1",
            "Read",
            "a",
            json!({ "behavior": "allow", "toolUseID": "a", "updatedInput": { "value": 1 } }),
        ),
        (
            "perm-2",
            "Write",
            "b",
            json!({ "behavior": "allow", "toolUseID": "b", "updatedInput": { "value": 2 } }),
        ),
        (
            "perm-3",
            "Bash",
            "c",
            json!({ "behavior": "deny", "toolUseID": "c", "message": "blocked" }),
        ),
    ];

    for (req_id, tool_name, tool_use_id, expected) in cases {
        send_control_request(
            writer,
            req_id,
            json!({
                "subtype": "can_use_tool",
                "tool_name": tool_name,
                "input": { "value": 1 },
                "tool_use_id": tool_use_id
            }),
        );
        let payload = expect_control_response(reader, req_id);
        assert!(
            payload == expected,
            "permission response mismatch for {tool_name}"
        );
    }

    send_result(writer, state, "permissions-ok");
}

fn run_hooks_scenario(state: &State, reader: &mut impl BufRead, writer: &mut impl Write) {
    let cases = [
        (
            "PreToolUse",
            "Bash",
            "h1",
            json!({
                "hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"policy"
            }),
        ),
        (
            "PostToolUse",
            "Read",
            "h2",
            json!({
                "hookEventName":"PostToolUse","additionalContext":"observed"
            }),
        ),
    ];
    for (event, tool, tool_id, expected) in cases {
        let entry = &state.hooks[event][0];
        assert!(entry["matcher"] == tool, "incorrect hook matcher");
        let callback_id = entry["hookCallbackIds"][0]
            .as_str()
            .expect("missing callback ID");
        let req_id = format!("hook-{tool_id}");
        send_control_request(
            writer,
            &req_id,
            json!({
                "subtype":"hook_callback", "callback_id":callback_id, "tool_use_id":tool_id,
                "input":{"hook_event_name":event, "tool_name":tool, "tool_input":{}, "tool_use_id":tool_id}
            }),
        );
        let reply = expect_control_response(reader, &req_id);
        assert!(
            reply["hookSpecificOutput"] == expected,
            "incorrect hook output"
        );
    }
    send_result(writer, state, "hooks-ok");
}

fn run_interrupt_scenario<R: BufRead, W: Write>(state: &State, reader: &mut R, writer: &mut W) {
    if !state.has_permission_prompt_tool {
        fail("interrupt scenario requires --permission-prompt-tool stdio");
    }

    send_control_request(
        writer,
        "slow",
        json!({
            "subtype": "can_use_tool",
            "tool_name": "Read",
            "input": {},
            "tool_use_id": "wait"
        }),
    );

    let frame = read_frame(reader)
        .unwrap_or_else(|| fail("EOF while waiting for interrupt control_request"));
    let (interrupt_id, subtype, _) = parse_control_request(&frame);
    if subtype != "interrupt" {
        fail(&format!(
            "expected interrupt control_request during interrupt scenario, got {subtype}"
        ));
    }

    write_frame(
        writer,
        &json!({
            "type": "control_cancel_request",
            "request_id": "slow"
        }),
    );
    send_control_response(writer, interrupt_id, json!({}));
    send_result(writer, state, "interrupted");
}

fn run_mcp_scenario<R: BufRead, W: Write>(state: &State, reader: &mut R, writer: &mut W) {
    let config = std::env::args()
        .skip_while(|arg| arg != "--mcp-config")
        .nth(1)
        .expect("missing MCP config");
    let config: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(
        config["mcpServers"]["demo"],
        json!({"type":"sdk","name":"demo"})
    );
    send_control_request(
        writer,
        "mcp-1",
        json!({
            "subtype": "mcp_message",
            "server_name": "demo",
            "message": {
                "jsonrpc": "2.0",
                "id": 7,
                "method": "ping"
            }
        }),
    );

    let payload = expect_control_response(reader, "mcp-1");
    let expected = json!({
        "mcp_response": {
            "jsonrpc": "2.0",
            "id": 7,
            "result": {}
        }
    });
    assert!(payload == expected, "MCP response mismatch");

    send_result(writer, state, "mcp-ok");
}
