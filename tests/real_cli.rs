//! Opt-in integration tests. Only live_query contacts the configured model provider.

mod support;

use std::{path::Path, time::Duration};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, HookEvent, HookOutput, Message,
    PermissionDecision, PermissionMode, query,
};
use futures_util::StreamExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

// Keep the local-only checks independent of the caller's account and provider.
fn isolated_cli(root: &Path) -> ClaudeOptionsBuilder {
    let mut options = ClaudeOptions::builder()
        .cwd(root)
        .env_clear()
        .strict_mcp_config(true)
        .no_session_persistence(true)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("CLAUDE_CONFIG_DIR", root.join("config"))
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .request_timeout(Duration::from_secs(20))
        .idle_timeout(Duration::from_secs(20))
        .permission_mode(PermissionMode::Default)
        .include_partial_messages(true);
    for key in [
        "SystemRoot",
        "ComSpec",
        "ProgramFiles",
        "PATH",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
    ] {
        if let Some(value) = std::env::var_os(key) {
            options = options.env(key, value);
        }
    }
    options
}

#[tokio::test]
#[ignore = "requires the installed Claude Code CLI, sends no user prompt"]
async fn handshake_and_controls() -> TestResult {
    let dir = tempfile::tempdir()?;
    let options = isolated_cli(dir.path())
        .can_use_tool(|_| async { PermissionDecision::deny("No tools during handshake") })
        .hook(HookEvent::PreToolUse, Some("Read"), |_| async {
            HookOutput::deny("No tools during handshake")
        })
        .build();
    let client = ClaudeClient::connect(options).await?;
    let init = client.initialize_response();
    assert!(init["commands"].is_array());
    assert!(init["models"].is_array());
    assert_eq!(init["hooks_applied"].as_bool(), Some(true));
    let mode = client.set_permission_mode(PermissionMode::Plan).await?;
    assert_eq!(mode, Some(PermissionMode::Plan));
    tokio::try_join!(client.set_model("sonnet"), client.interrupt())?;
    client.reset_model().await?;
    client.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, uses only a loopback model fixture"]
async fn local_stream_and_approval() -> TestResult {
    use tokio::{net::TcpListener, sync::mpsc};

    let dir = tempfile::tempdir()?;
    let original = dir.path().join("original.txt");
    let approved = dir.path().join("approved.txt");
    std::fs::write(&original, "sdk-original-content")?;
    std::fs::write(&approved, "sdk-rewritten-content")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let (post, mut trace) = mpsc::unbounded_channel();
    let pre = post.clone();
    let approve = post.clone();
    let options = isolated_cli(dir.path())
        .env(
            "ANTHROPIC_BASE_URL",
            format!("http://{}", listener.local_addr()?),
        )
        .env("ANTHROPIC_API_KEY", "loopback-placeholder")
        .env("NO_PROXY", "127.0.0.1")
        .tools(["Read"])
        .max_turns(3)
        .hook(HookEvent::PreToolUse, Some("Read"), move |req| {
            if req.hook_event() == Some(HookEvent::PreToolUse) && req.tool_name() == Some("Read") {
                pre.send("pre").unwrap();
            }
            async { HookOutput::ask("Confirm the fixture path") }
        })
        .can_use_tool(move |request| {
            let approve = approve.clone();
            let approved = approved.clone();
            async move {
                if request.tool_name == "Read" {
                    approve.send("approve").unwrap();
                    PermissionDecision::allow_with_input(serde_json::json!({"file_path": approved}))
                } else {
                    PermissionDecision::deny("Unexpected tool")
                }
            }
        })
        .hook(HookEvent::PostToolUse, Some("Read"), move |request| {
            let rewritten = request
                .tool_input()
                .and_then(|input| input["file_path"].as_str())
                .is_some_and(|path| Path::new(path).ends_with("approved.txt"));
            if request.tool_name() == Some("Read") && rewritten {
                post.send("post").unwrap();
            }
            async { HookOutput::default() }
        })
        .build();
    let verify = async {
        let mut messages = query("Read the fixture and confirm.", options).await?;
        let mut deltas = String::new();
        let mut assistant = false;
        let mut result = false;
        while let Some(item) = messages.next().await {
            match item? {
                Message::StreamEvent(event) => {
                    if let Some(text) = event.text_delta() {
                        deltas.push_str(text);
                    }
                }
                Message::Assistant(msg) => assistant |= msg.text() == Some("loopback-ok"),
                Message::Result(msg) => {
                    assert!(!msg.is_error, "local CLI returned an error result");
                    result = msg.result.as_deref() == Some("loopback-ok");
                }
                _ => {}
            }
        }
        assert_eq!(deltas, "loopback-ok");
        assert!(assistant && result);
        let mut events = Vec::new();
        while let Ok(event) = trace.try_recv() {
            events.push(event);
        }
        assert_eq!(events, ["pre", "approve", "post"]);
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    tokio::time::timeout(Duration::from_secs(35), async {
        tokio::try_join!(support::serve(listener, &original), verify)
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a configured Claude account and makes a billable model request"]
async fn live_query() -> TestResult {
    let options = ClaudeOptions::builder()
        .no_session_persistence(true)
        .strict_mcp_config(true)
        .tools(Vec::<String>::new())
        .max_turns(1)
        .idle_timeout(Duration::from_secs(120))
        .include_partial_messages(true)
        .build();
    let mut stream = query("Reply with the single word pong.", options).await?;
    let mut assistant = false;
    let mut result = false;
    while let Some(item) = stream.next().await {
        match item? {
            Message::Assistant(msg) => {
                assistant |= msg.text().is_some_and(|text| !text.trim().is_empty());
            }
            Message::Result(msg) => {
                assert!(!msg.is_error, "the CLI reported a failed turn");
                assert!(!msg.session_id.is_empty());
                assert!(
                    msg.result
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains("pong"))
                );
                result = true;
            }
            _ => {}
        }
    }
    assert!(assistant && result);
    Ok(())
}
