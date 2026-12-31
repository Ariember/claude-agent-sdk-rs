use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::{ClaudeOptions, CustomTransport, Message, UserMessage, query_stream};

async fn read_json(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
) -> Option<Value> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.unwrap();
    (n > 0).then(|| serde_json::from_str(&line).unwrap())
}

async fn write_json(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, value: &Value) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
}

pub(super) fn script_transport(
    steps: Vec<(Value, Value, bool)>,
) -> (CustomTransport, tokio::task::JoinHandle<()>) {
    let (sdk_side, peer_side) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move {
        let (peer_r, mut peer_w) = tokio::io::split(peer_side);
        let mut reader = BufReader::new(peer_r);
        let init = read_json(&mut reader).await.expect("initialize frame");
        let init_id = init["request_id"].as_str().unwrap().to_owned();
        write_json(
                &mut peer_w,
                &json!({"type":"control_response","response":{"subtype":"success","request_id":init_id,"response":{}}}),
            )
            .await;

        for (expected, reply, is_error) in steps {
            let frame = read_json(&mut reader).await.expect("control request");
            assert_eq!(frame["type"], "control_request");
            assert_eq!(frame["request"], expected);
            let id = frame["request_id"].as_str().unwrap().to_owned();
            let body = if is_error {
                json!({"subtype":"error","request_id":id,"error":reply})
            } else {
                json!({"subtype":"success","request_id":id,"response":reply})
            };
            write_json(
                &mut peer_w,
                &json!({"type":"control_response","response":body}),
            )
            .await;
        }
        assert!(read_json(&mut reader).await.is_none());
    });

    let slot = std::sync::Mutex::new(Some(sdk_side));
    let transport = CustomTransport::new(move |_| {
        let stream = slot.lock().unwrap().take().expect("single connect");
        Ok(tokio::io::split(stream))
    });
    (transport, task)
}

#[tokio::test]
async fn display_only_budget_only_and_combined_updates_preserve_missing_and_null() {
    let (transport, peer) = script_transport(vec![
        (
            json!({"subtype":"set_max_thinking_tokens","thinking_display":"highlights"}),
            json!("not available"),
            true,
        ),
        (
            json!({"subtype":"set_max_thinking_tokens","thinking_display":null}),
            json!({}),
            false,
        ),
        (
            json!({"subtype":"set_max_thinking_tokens","max_thinking_tokens":null}),
            json!({}),
            false,
        ),
        (
            json!({"subtype":"set_max_thinking_tokens","max_thinking_tokens":2048,"thinking_display":"omitted"}),
            json!({}),
            false,
        ),
    ]);
    let client =
        ClaudeClient::connect(ClaudeOptions::builder().custom_transport(transport).build())
            .await
            .unwrap();
    assert!(
        client
            .set_thinking_display(Some(crate::ThinkingDisplay::Highlights))
            .await
            .is_err()
    );
    client.set_thinking_display(None).await.unwrap();
    client.set_max_thinking_tokens(None).await.unwrap();
    client
        .set_max_thinking_tokens_with_display(Some(2048), Some(crate::ThinkingDisplay::Omitted))
        .await
        .unwrap();
    client.close().await.unwrap();
    peer.await.unwrap();
}

#[tokio::test]
async fn s10_s12_s13_runtime_controls_roundtrip_and_preserve_unknown_fields() {
    let (transport, peer) = script_transport(vec![
        (
            json!({"subtype":"update_settings","source":"userSettings","settings":{"effortLevel":"high"}}),
            json!({}),
            false,
        ),
        (
            json!({"subtype":"get_context_usage","detail":"summary"}),
            json!({"totalTokens":321,"detailMode":"summary"}),
            false,
        ),
        (
            json!({
                "subtype":"reload_plugins",
                "hold_on_cache_impact":true,
                "add_plugins":[{"type":"local","path":"/plugins/a","skipMcpDiscovery":true}],
                "refuse_if_busy":true
            }),
            json!({
                "commands":[{"name":"hello","description":"Hi","argumentHint":"<name>","aliases":["hi"],"builtin":false,"future_cmd":1}],
                "agents":[{"name":"reviewer","description":"Reviews code","model":"sonnet","future_agent":true}],
                "plugins":[{"name":"a","path":"/plugins/a","source":"local","version":"1.2.3","future_plugin":"x"}],
                "mcpServers":[{"name":"srv","status":"connected"}],
                "error_count":0,
                "held":true,
                "cache_impact":{"mcp_servers_added":["plugin:a:s"],"mcp_servers_removed":[],"lsp_tool_change":"adds","future_ci":2},
                "future_reload":"ok"
            }),
            false,
        ),
        (
            json!({"subtype":"reload_skills"}),
            json!({"skills":[{"name":"deploy","description":"Deploy app","argumentHint":"","builtin":false}],"future_skills":true}),
            false,
        ),
        (
            json!({"subtype":"reload_output_styles"}),
            json!({"available_output_styles":["default","concise"],"future_styles":3}),
            false,
        ),
        (
            json!({"subtype":"read_file","path":"src/lib.rs","max_bytes":4096,"encoding":"utf-8"}),
            json!({"contents":"secret-file-body","absPath":"/repo/src/lib.rs","truncated":false,"lossy":false,"future_rf":9}),
            false,
        ),
        (
            json!({"subtype":"read_file","path":"denied.txt"}),
            json!("permission denied for secret path"),
            true,
        ),
        (
            json!({"subtype":"seed_read_state","path":"src/lib.rs","mtime":1710000000123_u64}),
            json!({}),
            false,
        ),
        (
            json!({"subtype":"mcp_read_resource","serverName":"charts","uri":"ui://charts/main"}),
            json!({
                "contents":[{
                    "uri":"ui://charts/main",
                    "mimeType":"text/html",
                    "text":"<html>secret-widget-html</html>",
                    "_meta":{"ui":{"csp":{"default-src":"'none'"}}},
                    "future_item":true
                }],
                "future_res":"preserved"
            }),
            false,
        ),
        (
            json!({"subtype":"mcp_read_resource","serverName":"charts","uri":"ui://charts/bad"}),
            json!({"not_contents":true}),
            false,
        ),
    ]);

    let client = ClaudeClient::connect(
        ClaudeOptions::builder()
            .custom_transport(transport)
            .request_timeout(Duration::from_secs(5))
            .build(),
    )
    .await
    .unwrap();

    // Client-side validation rejects invalid inputs without touching the wire.
    assert!(matches!(
        client
            .update_settings(UpdateSettingsSource::LocalSettings, json!(["not-obj"]))
            .await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        client
            .reload_plugins_with_options(
                ReloadPluginsOptions::default().add_plugin(ReloadPluginConfig::local("   "))
            )
            .await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        client.read_file(" ").await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        client.seed_read_state("", 1).await,
        Err(Error::InvalidOption(_))
    ));
    for bad_uri in ["", "http://example.com", "ui://", " ui://x/y"] {
        assert!(matches!(
            client.read_mcp_resource("charts", bad_uri).await,
            Err(Error::InvalidOption(_))
        ));
    }
    assert!(matches!(
        client.read_mcp_resource(" ", "ui://charts/main").await,
        Err(Error::InvalidOption(_))
    ));

    // update_settings
    client
        .update_settings(
            UpdateSettingsSource::UserSettings,
            json!({"effortLevel": "high"}),
        )
        .await
        .unwrap();

    // get_context_usage_with_detail
    let usage = client
        .get_context_usage_with_detail(ContextUsageDetail::Summary)
        .await
        .unwrap();
    assert_eq!(usage["totalTokens"], 321);

    // reload_plugins_with_options
    let reloaded = client
        .reload_plugins_with_options(
            ReloadPluginsOptions::default()
                .hold_on_cache_impact(true)
                .add_plugin(ReloadPluginConfig::local("/plugins/a").skip_mcp_discovery(true))
                .refuse_if_busy(true),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.commands[0].name, "hello");
    assert_eq!(
        reloaded.commands[0].extra.get("future_cmd"),
        Some(&json!(1))
    );
    assert_eq!(reloaded.agents[0].model.as_deref(), Some("sonnet"));
    assert_eq!(reloaded.plugins[0].version.as_deref(), Some("1.2.3"));
    assert_eq!(reloaded.mcp_servers[0].name, "srv");
    assert_eq!(reloaded.held, Some(true));
    assert_eq!(
        reloaded
            .cache_impact
            .as_ref()
            .unwrap()
            .lsp_tool_change
            .as_deref(),
        Some("adds")
    );
    assert_eq!(reloaded.extra.get("future_reload"), Some(&json!("ok")));

    // reload_skills & reload_output_styles
    let skills = client.reload_skills().await.unwrap();
    assert_eq!(skills.skills[0].name, "deploy");
    assert_eq!(skills.extra.get("future_skills"), Some(&json!(true)));
    let styles = client.reload_output_styles().await.unwrap();
    assert_eq!(styles.available_output_styles, ["default", "concise"]);
    assert_eq!(styles.extra.get("future_styles"), Some(&json!(3)));

    // read_file (success, redacted Debug, and non-swallowed rejection)
    let file = client
        .read_file_with_options(
            "src/lib.rs",
            ReadFileOptions::default()
                .max_bytes(4096)
                .encoding(ReadFileEncoding::Utf8),
        )
        .await
        .unwrap();
    assert_eq!(file.contents, "secret-file-body");
    assert_eq!(file.abs_path, "/repo/src/lib.rs");
    assert_eq!(file.lossy, Some(false));
    assert_eq!(file.extra.get("future_rf"), Some(&json!(9)));
    assert!(!format!("{file:?}").contains("secret-file-body"));

    let denied = client.read_file("denied.txt").await.unwrap_err();
    assert!(matches!(
        denied,
        Error::ControlRejected {
            operation: "read_file",
            ref detail
        } if detail.message().contains("permission denied")
    ));
    assert!(!format!("{denied:?}").contains("secret"));

    // seed_read_state
    client
        .seed_read_state("src/lib.rs", 1710000000123)
        .await
        .unwrap();

    // read_mcp_resource (success, redacted Debug, malformed reply)
    let resource = client
        .read_mcp_resource("charts", "ui://charts/main")
        .await
        .unwrap();
    assert_eq!(resource.contents.len(), 1);
    assert_eq!(resource.contents[0].mime_type.as_deref(), Some("text/html"));
    assert_eq!(
        resource.contents[0].text.as_deref(),
        Some("<html>secret-widget-html</html>")
    );
    assert!(resource.contents[0].meta.is_some());
    assert_eq!(resource.extra.get("future_res"), Some(&json!("preserved")));
    assert!(!format!("{resource:?}").contains("secret-widget-html"));

    assert!(matches!(
        client.read_mcp_resource("charts", "ui://charts/bad").await,
        Err(Error::Protocol(_))
    ));

    client.close().await.unwrap();
    peer.await.unwrap();
}

#[tokio::test]
async fn result_user_message_uuids_settles_batched_query_stream_prompts() {
    let (sdk_side, peer_side) = tokio::io::duplex(64 * 1024);
    let peer = tokio::spawn(async move {
        let (peer_r, mut peer_w) = tokio::io::split(peer_side);
        let mut reader = BufReader::new(peer_r);
        let init = read_json(&mut reader).await.unwrap();
        let init_id = init["request_id"].as_str().unwrap().to_owned();
        write_json(
                &mut peer_w,
                &json!({"type":"control_response","response":{"subtype":"success","request_id":init_id,"response":{}}}),
            )
            .await;

        let first = read_json(&mut reader).await.unwrap();
        let second = read_json(&mut reader).await.unwrap();
        let id1 = first["uuid"].as_str().unwrap().to_owned();
        let id2 = second["uuid"].as_str().unwrap().to_owned();
        write_json(
            &mut peer_w,
            &json!({
                "type":"result",
                "subtype":"success",
                "is_error":false,
                "session_id":"sess-batch",
                "result":"merged",
                "user_message_uuids":[id1, id2]
            }),
        )
        .await;
        assert!(read_json(&mut reader).await.is_none());
    });

    let slot = std::sync::Mutex::new(Some(sdk_side));
    let transport = CustomTransport::new(move |_| {
        let stream = slot.lock().unwrap().take().expect("single connect");
        Ok(tokio::io::split(stream))
    });

    let mut u1 = UserMessage::from("first");
    u1.uuid = Some("u-1".into());
    let mut u2 = UserMessage::from("second");
    u2.uuid = Some("u-2".into());

    let mut stream = query_stream(
        futures_util::stream::iter([u1, u2]),
        ClaudeOptions::builder()
            .custom_transport(transport)
            .request_timeout(Duration::from_secs(5))
            .build(),
    )
    .await
    .unwrap();

    let item = stream.next().await.unwrap().unwrap();
    let Message::Result(res) = item else {
        panic!("expected ResultMessage");
    };
    assert_eq!(
        res.user_message_uuids,
        Some(vec!["u-1".to_owned(), "u-2".to_owned()])
    );
    assert!(!res.extra.contains_key("user_message_uuids"));
    assert!(stream.next().await.is_none());
    peer.await.unwrap();
}
