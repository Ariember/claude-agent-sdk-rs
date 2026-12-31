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
