//! A scripted Messages endpoint for the opt-in installed-CLI tests.
//! Only the model is simulated. The CLI itself reads and writes SDK frames.

use std::io;

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

pub enum Reply {
    Tool(&'static str, Value),
    Text(&'static str),
}

fn events(model: &str, step: usize, reply: Reply) -> String {
    let (block, delta, stop) = match reply {
        Reply::Tool(name, input) => (
            json!({"type":"tool_use","id":format!("toolu_test_{step}"),"name":name,"input":{}}),
            json!({"type":"input_json_delta","partial_json":input.to_string()}),
            "tool_use",
        ),
        Reply::Text(text) => (
            json!({"type":"text","text":""}),
            json!({"type":"text_delta","text":text}),
            "end_turn",
        ),
    };
    let mut stream = String::new();
    for item in [
        json!({"type":"message_start","message":{
            "type":"message","id":format!("msg_test_{step}"),"role":"assistant","model":model,"content":[],
            "stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":20,"output_tokens":1}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_delta","index":0,"delta":delta}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},
            "usage":{"output_tokens":12}}),
        json!({"type":"message_stop"}),
    ] {
        stream.push_str(&format!(
            "event: {}\ndata: {item}\n\n",
            item["type"].as_str().unwrap()
        ));
    }
    stream
}

// Read only the request target and body. Never log headers or prompt data.
async fn request(socket: &mut TcpStream) -> io::Result<Option<Value>> {
    let mut input = BufReader::new(socket);
    let mut line = String::new();
    input.read_line(&mut line).await?;
    let messages = line
        .split_whitespace()
        .nth(1)
        .is_some_and(|path| path.split('?').next() == Some("/v1/messages"));
    let mut size = 0;
    loop {
        line.clear();
        if input.read_line(&mut line).await? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            size = value
                .trim()
                .parse::<usize>()
                .map_err(|_| io::Error::other("invalid Content-Length"))?;
        }
    }
    if size > 8 * 1024 * 1024 {
        return Err(io::Error::other("unexpectedly large test request"));
    }
    let mut body = vec![0; size];
    input.read_exact(&mut body).await?;
    if !messages {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&body)?))
}

pub async fn serve(
    listener: TcpListener,
    steps: usize,
    mut respond: impl FnMut(usize, &Value) -> Reply,
) -> super::TestResult {
    let mut calls = 0;
    while calls < steps {
        let (mut socket, _) = listener.accept().await?;
        let Some(body) = request(&mut socket).await? else {
            socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
            continue;
        };
        assert!(
            body["stream"] == true,
            "expected a streaming Messages request"
        );
        let model = body["model"].as_str().ok_or("missing model")?;
        let data = events(model, calls, respond(calls, &body));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
            data.len()
        );
        socket.write_all(response.as_bytes()).await?;
        socket.shutdown().await?;
        calls += 1;
    }
    Ok(())
}
