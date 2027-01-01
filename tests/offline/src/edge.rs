//! Fault injection for process, framing and multiplexing tests.

use std::{
    env,
    fs::File,
    io::{self, Write},
    path::PathBuf,
    process, thread,
    time::Duration,
};

use serde_json::{Value, json};

use super::{parse_control_request, read_frame, send_control_response, write_frame};

pub fn run() -> bool {
    let Ok(scenario) = env::var("MOCK_EDGE") else {
        return false;
    };
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let init = read_frame(&mut input).expect("initialize");
    let (id, subtype, _) = parse_control_request(&init);
    assert_eq!(subtype, "initialize");

    // A real OS lock, released even by a forced kill. Tests never probe a reused PID.
    let lock_path = env::var_os("MOCK_LOCK").map(PathBuf::from);
    let _lock = lock_path.as_ref().map(|path| {
        let file = File::options().read(true).write(true).open(path).unwrap();
        file.try_lock().unwrap();
        file
    });

    match scenario.as_str() {
        "early-exit" => process::exit(27),
        "ignore-init" => {
            thread::sleep(Duration::from_secs(15));
            return true;
        }
        "stdio" => {
            assert_eq!(
                std::fs::canonicalize(".").unwrap(),
                std::fs::canonicalize(env::var_os("EXPECTED_CWD").unwrap()).unwrap()
            );
            assert!(env::var_os("PATH").is_none());
            let mut stderr = io::stderr().lock();
            stderr.write_all(&vec![b'e'; 256 * 1024]).unwrap();
            stderr.write_all(b"\r\nready\n").unwrap();
            stderr.flush().unwrap();
        }
        _ => {}
    }
    send_control_response(
        &mut output,
        id,
        json!({
            "hooks_applied":scenario != "no-hooks", "mock":true, "pid":process::id(),
        }),
    );

    match scenario.as_str() {
        "sdk-identity" => {
            assert_eq!(env::var("CLAUDE_CODE_ENTRYPOINT").unwrap(), "sdk-cli");
            assert_eq!(
                env::var("CLAUDE_AGENT_SDK_CLIENT_APP").unwrap(),
                concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"))
            );
            assert!(env::var_os("CLAUDE_AGENT_SDK_DERIVED_CLIENT_APP").is_none());
            assert!(env::args().any(|arg| arg == "--tools=default"));
            while read_frame(&mut input).is_some() {}
        }
        "mirror" | "mirror-at-exit" | "restore" | "wrong-project" => {
            let args: Vec<_> = env::args().collect();
            assert!(args.iter().any(|s| s == "--session-mirror"));
            let config = PathBuf::from(env::var_os("CLAUDE_CONFIG_DIR").unwrap());
            let project = config
                .join("projects")
                .join(env::var_os("MOCK_PROJECT").unwrap());
            let id = env::var("MOCK_SESSION_ID").unwrap();
            let main = project.join(format!("{id}.jsonl"));
            let agent = project.join(&id).join("subagents").join("agent-demo.jsonl");
            if scenario == "mirror-at-exit" {
                read_frame(&mut input).unwrap();
                write_frame(
                    &mut output,
                    &json!({"type":"result","subtype":"success","session_id":id,"is_error":false}),
                );
                assert!(read_frame(&mut input).is_none());
                write_frame(
                    &mut output,
                    &json!({"type":"transcript_mirror","filePath":main,"entries":[{"type":"tag","tag":"last"}]}),
                );
            } else if scenario == "restore" {
                assert!(args.contains(&format!("--resume={id}")));
                assert!(!args.iter().any(|s| s == "--continue"));
                assert_eq!(std::fs::read_to_string(&main).unwrap().lines().count(), 3);
                let row: Value =
                    serde_json::from_str(&std::fs::read_to_string(agent).unwrap()).unwrap();
                assert_eq!(row["uuid"], "nested");
                std::fs::write(
                    env::var_os("MOCK_MARKER").unwrap(),
                    config.to_str().unwrap(),
                )
                .unwrap();
            } else {
                read_frame(&mut input).unwrap();
                let path = if scenario == "wrong-project" {
                    config.join("x.jsonl")
                } else {
                    main.clone()
                };
                for (file, entries) in [
                    (
                        path,
                        json!([{"uuid":"a","message":{"content":"private"}},{"type":"tag","tag":"v1"}]),
                    ),
                    (main, json!([{"uuid":"a"},{"type":"tag","tag":"v2"}])),
                    (agent, json!([{"uuid":"nested"}])),
                ] {
                    write_frame(
                        &mut output,
                        &json!({"type":"transcript_mirror","filePath":file,"entries":entries}),
                    );
                }
                write_frame(
                    &mut output,
                    &json!({
                        "type":"result","subtype":"success","session_id":id,"is_error":false,"result":"persisted"
                    }),
                );
            }
            while read_frame(&mut input).is_some() {}
        }
        "permissions-unattended" => {
            let args: Vec<_> = env::args().collect();
            assert!(args.iter().any(|arg| arg == "--permission-prompts=none"));
            assert!(args.iter().any(|arg| arg == "--permission-mode=auto"));
            assert_eq!(
                init["request"]["toolAliases"],
                json!({"Read":"mcp__demo__read"})
            );
            read_frame(&mut input).unwrap();
            // A peer which prompts anyway must not reach the approval callback.
            super::send_control_request(
                &mut output,
                "approve",
                json!({"subtype":"can_use_tool","tool_name":"Read","input":{}, "tool_use_id":"call_1"}),
            );
            let reply = super::expect_control_response(&mut input, "approve");
            assert_eq!(reply["toolUseID"], "call_1");
            assert_eq!(reply["behavior"], "deny");
            assert_eq!(reply["decisionClassification"], "config");
            assert!(reply["message"].as_str().is_some_and(|s| !s.is_empty()));
            write_frame(
                &mut output,
                &json!({"type":"result","subtype":"success","session_id":"mock","is_error":false,"result":"denied"}),
            );
        }
        "permissions-update" => {
            read_frame(&mut input).unwrap();
            for id in ["persist", "invalid"] {
                super::send_control_request(
                    &mut output,
                    id,
                    json!({
                        "subtype":"can_use_tool", "tool_name":"Read", "input":{"path":"README.md"}, "tool_use_id":id
                    }),
                );
                if id == "persist" {
                    assert_eq!(
                        super::expect_control_response(&mut input, id),
                        json!({
                            "behavior":"allow", "updatedInput":{"path":"README.md"},
                            "decisionClassification":"user_permanent", "toolUseID":"persist",
                            "updatedPermissions":[{"type":"addRules","rules":[{"toolName":"Read","ruleContent":"README.md"}],"behavior":"allow","destination":"localSettings"}]
                        })
                    );
                } else {
                    let reply = read_frame(&mut input).unwrap();
                    assert_eq!(reply["response"]["subtype"], "error");
                    assert_eq!(reply["response"]["request_id"], id);
                    assert_eq!(
                        reply["response"]["error"],
                        "permission rule update must include at least one rule"
                    );
                }
            }
            write_frame(
                &mut output,
                &json!({"type":"result","subtype":"success","session_id":"mock","is_error":false,"result":"permissions-ok"}),
            );
        }
        "burst" => {
            for count in [64, 1] {
                let mut ids = Vec::new();
                for _ in 0..count {
                    ids.push(read_frame(&mut input).unwrap()["uuid"].take());
                }
                write_frame(
                    &mut output,
                    &json!({
                        "type":"result","subtype":"success","session_id":"mock","is_error":false,
                        "user_message_uuids":ids, "result":count.to_string()
                    }),
                );
            }
            assert!(read_frame(&mut input).is_none());
        }
        "batch" => {
            let a = read_frame(&mut input).unwrap();
            let b = read_frame(&mut input).unwrap();
            assert_eq!(a["uuid"], "known");
            assert_eq!(a["client_composed"], true);
            assert_eq!(b["client_composed"], true);
            assert_eq!(b["message"]["content"], "@file");
            assert!(b["uuid"].as_str().is_some_and(|id| !id.is_empty()));
            write_frame(
                &mut output,
                &json!({
                    "type":"result","subtype":"success","session_id":"mock","is_error":false,
                    "user_message_uuids":[a["uuid"], b["uuid"]],"result":"combined"
                }),
            );
            assert!(read_frame(&mut input).is_none());
        }
        "background" => {
            assert_eq!(
                env::var("CLAUDE_CODE_SDK_READS_SESSION_STATE").unwrap(),
                "1"
            );
            let user = read_frame(&mut input).unwrap();
            for event in [
                json!({"type":"system","subtype":"session_state_changed","sdk_host_only":true,"state":"running"}),
                json!({"type":"system","subtype":"task_started","task_id":"a","task_type":"local_agent","description":"a"}),
                json!({"type":"system","subtype":"task_started","task_id":"b","task_type":"local_workflow","description":"b"}),
                json!({"type":"result","subtype":"success","session_id":"mock","is_error":false,"result":"first","user_message_uuid":user["uuid"]}),
            ] {
                write_frame(&mut output, &event);
            }
            super::send_control_request(
                &mut output,
                "after",
                json!({"subtype":"can_use_tool","tool_name":"Read","input":{}}),
            );
            assert_eq!(
                super::expect_control_response(&mut input, "after")["behavior"],
                "allow"
            );
            for event in [
                json!({"type":"system","subtype":"task_notification","task_id":"a","status":"completed","summary":"done","output_file":"a"}),
                json!({"type":"system","subtype":"task_updated","task_id":"b","patch":{"status":"killed"}}),
                json!({"type":"system","subtype":"init"}),
                json!({"type":"system","subtype":"session_state_changed","sdk_host_only":true,"state":"idle"}),
                json!({"type":"result","subtype":"success","session_id":"mock","is_error":false,"origin":{"kind":"task-notification"},"result":"follow-up"}),
            ] {
                write_frame(&mut output, &event);
            }
            assert!(read_frame(&mut input).is_none());
        }
        "agents" => {
            let agent = env::args()
                .find_map(|s| s.strip_prefix("--agent=").map(str::to_owned))
                .unwrap();
            assert_eq!(
                init["request"]["agents"][&agent]["prompt"],
                format!("instructions-{agent}")
            );
            assert!(env::args().all(|s| !s.contains("instructions-")));
            let user = read_frame(&mut input).unwrap();
            let prompt = &user["message"]["content"];
            super::send_control_request(
                &mut output,
                "approval",
                json!({
                    "subtype":"can_use_tool", "tool_name":"Read", "input":{"agent":agent, "prompt":prompt}
                }),
            );
            assert_eq!(
                super::expect_control_response(&mut input, "approval")["behavior"],
                "allow"
            );
            if prompt == "fail" {
                process::exit(42);
            }
            write_frame(
                &mut output,
                &json!({
                    "type":"system","subtype":"status","agent":agent,
                }),
            );
            write_frame(
                &mut output,
                &json!({
                    "type":"result","subtype":"success","session_id":"mock","is_error":false,"result":prompt,
                }),
            );
        }
        "pressure" => {
            read_frame(&mut input).unwrap();
            for n in 1..=2 {
                write_frame(
                    &mut output,
                    &json!({"type":"system","subtype":"status","n":n}),
                );
            }
            let interrupt = read_frame(&mut input).unwrap();
            let (request_id, subtype, _) = parse_control_request(&interrupt);
            assert_eq!(subtype, "interrupt");
            send_control_response(&mut output, request_id, json!({}));
            for n in 3..=25 {
                write_frame(
                    &mut output,
                    &json!({"type":"system","subtype":"status","n":n}),
                );
            }
        }
        "deadlines" => {
            let hooks = &init["request"]["hooks"]["PreToolUse"];
            assert_eq!(hooks[0]["timeout"], 0.03);
            assert_eq!(hooks[1]["timeout"], 2.0);
            read_frame(&mut input).unwrap();
            let hook = |id: usize| {
                json!({
                    "subtype":"hook_callback", "callback_id":hooks[id]["hookCallbackIds"][0],
                    "input":{"hook_event_name":"PreToolUse","tool_name":"Read","tool_input":{}}
                })
            };
            for (id, request) in [
                ("hook", hook(0)),
                (
                    "approve",
                    json!({"subtype":"can_use_tool","tool_name":"Read","input":{}}),
                ),
                (
                    "mcp",
                    json!({"subtype":"mcp_message","server_name":"test","message":{"id":7}}),
                ),
            ] {
                super::send_control_request(&mut output, id, request);
                let reply = read_frame(&mut input).unwrap();
                assert_eq!(
                    reply["response"],
                    json!({
                        "subtype":"error", "request_id":id, "error":"SDK callback timed out"
                    })
                );
            }
            super::send_control_request(&mut output, "long", hook(1));
            assert_eq!(
                super::expect_control_response(&mut input, "long"),
                json!({})
            );
            write_frame(
                &mut output,
                &json!({
                    "type":"result","session_id":"mock","subtype":"success","is_error":false,
                    "result":"completed"
                }),
            );
        }
        "runtime" => super::runtime::controls(&mut input, &mut output),
        "dynamic" => super::runtime::dynamic(&mut input, &mut output),
        "graceful" | "stubborn" | "no-hooks" => {
            while read_frame(&mut input).is_some() {}
            if scenario == "stubborn" {
                thread::sleep(Duration::from_secs(15));
            } else if let Some(path) = lock_path {
                std::fs::write(path.with_extension("closed"), b"eof").unwrap();
            }
        }
        "parallel" => {
            let pending: Vec<Value> = (0..3).map(|_| read_frame(&mut input).unwrap()).collect();
            write_frame(&mut output, &json!({"type":"system","subtype":"status"}));
            for frame in pending.iter().rev() {
                let (id, subtype, _) = parse_control_request(frame);
                match subtype {
                    "set_model" => write_frame(
                        &mut output,
                        &json!({
                            "type":"control_response", "response":{
                                "subtype":"error", "request_id":id, "error":"private diagnostic"
                            }
                        }),
                    ),
                    "set_permission_mode" => {
                        send_control_response(&mut output, id, json!({"mode":"plan"}))
                    }
                    "interrupt" => send_control_response(&mut output, id, json!({})),
                    _ => panic!("unexpected control request"),
                }
            }
        }
        "late" => {
            let old = read_frame(&mut input).unwrap();
            let current = read_frame(&mut input).unwrap();
            let (old_id, subtype, _) = parse_control_request(&old);
            let (current_id, next, _) = parse_control_request(&current);
            assert_eq!((subtype, next), ("set_model", "set_permission_mode"));
            assert_ne!(old_id, current_id);
            send_control_response(&mut output, old_id, json!({"mode":"plan"}));
            send_control_response(&mut output, current_id, json!({"mode":"acceptEdits"}));
        }
        "reconnect" => {
            let args: Vec<_> = env::args().collect();
            let session = "75b8e30b-599b-44f6-851d-89c8079878e1";
            if args.iter().any(|arg| arg == "--fork-session") {
                let frame = read_frame(&mut input).unwrap();
                let (id, kind, _) = parse_control_request(&frame);
                assert_eq!(kind, "mcp_set_servers");
                send_control_response(
                    &mut output,
                    id,
                    json!({"added":["demo"],"removed":[],"errors":{}}),
                );
                let prompt = read_frame(&mut input).unwrap();
                assert_eq!(prompt["message"]["content"], "initial");
                write_frame(
                    &mut output,
                    &json!({
                        "type":"system", "subtype":"init", "session_id":session
                    }),
                );
                process::exit(29);
            }
            assert!(args.contains(&format!("--resume={session}")));
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.starts_with("--resume-session-at=")
                        || arg.starts_with("--resume-drops-turn=")
                        || arg.starts_with("--session-id="))
            );
            assert_eq!(init["request"]["sdkMcpServers"], json!(["demo"]));
            let prompt = read_frame(&mut input).unwrap();
            assert_eq!(prompt["message"]["content"], "next");
            write_frame(
                &mut output,
                &json!({
                    "type":"result", "subtype":"success", "is_error":false,
                    "session_id":session, "result":"resumed"
                }),
            );
        }
        "pending-exit" => {
            let frame = read_frame(&mut input).unwrap();
            assert_eq!(parse_control_request(&frame).1, "interrupt");
            process::exit(24);
        }
        "overflow" => {
            read_frame(&mut input).unwrap();
            for n in 1..=2 {
                write_frame(
                    &mut output,
                    &json!({"type":"system", "subtype":"status","n":n}),
                );
            }
            while read_frame(&mut input).is_some() {}
        }
        "stdio" | "exit" | "eof" | "malformed" | "turn-error" | "post-result-exit" => {
            let message = read_frame(&mut input).expect("user turn");
            assert_eq!(message["type"], "user");
            let result = json!({
                "type":"result", "session_id":"mock", "subtype":"success", "is_error":false,
                "duration_ms":1,"duration_api_ms":1,"num_turns":1,"result":message["message"]["content"],
            });
            match scenario.as_str() {
                "exit" => {
                    write_frame(&mut output, &json!({"type":"system","subtype":"status"}));
                    process::exit(23);
                }
                "post-result-exit" => {
                    write_frame(&mut output, &result);
                    process::exit(25);
                }
                "stdio" => {
                    write_frame(&mut output, &result);
                    eprint!("last line");
                }
                "malformed" => {
                    output.write_all(b"{invalid-json}\n").unwrap();
                    output.flush().unwrap();
                    while read_frame(&mut input).is_some() {}
                }
                "turn-error" => write_frame(
                    &mut output,
                    &json!({
                        "type":"result","session_id":"mock","subtype":"error_max_turns",
                        "is_error":true,"duration_ms":1,"duration_api_ms":1,"num_turns":1,
                        "errors":["turn limit"]
                    }),
                ),
                "eof" => {}
                _ => unreachable!(),
            }
        }
        _ => panic!("unknown fault injection scenario"),
    }
    true
}
