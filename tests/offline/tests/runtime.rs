//! Cross-process checks for the live control surface.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, Error, McpServer, McpServerConfig, McpToolResult, Message,
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn mock(scenario: &str) -> claude_agent_sdk::Result<ClaudeClient> {
    ClaudeClient::connect(
        ClaudeOptions::builder()
            .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
            .env("MOCK_EDGE", scenario)
            .request_timeout(Duration::from_secs(5))
            .build(),
    )
    .await
}

#[tokio::test]
async fn runtime_frames_are_checked_and_diagnostics_are_redacted() -> TestResult {
    let client = mock("runtime").await?;
    assert!(matches!(
        client.stop_task(" ").await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        client.rewind_files("").await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        client.reconnect_mcp_server("").await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        client.toggle_mcp_server(" ", true).await,
        Err(Error::InvalidOption(_))
    ));
    assert_eq!(
        client.get_settings().await?["effective"]["effortLevel"],
        "low"
    );
    assert!(matches!(
        client.apply_flag_settings(json!([])).await,
        Err(Error::InvalidOption(_))
    ));
    client
        .apply_flag_settings(json!({"effortLevel":"high"}))
        .await?;
    let warning = client
        .set_mcp_permission_mode_override(
            "payments",
            Some(claude_agent_sdk::McpPermissionMode::Default),
        )
        .await?;
    assert_eq!(warning.unwrap().message(), "unknown server");
    assert!(
        client
            .set_mcp_permission_mode_override("payments", None)
            .await?
            .is_none()
    );
    assert!(!client.background_tasks(Some("tool-1")).await?);
    assert!(client.background_tasks(None).await?);
    let servers = client.get_mcp_status().await?;
    assert_eq!(servers[0].status, "failed");
    assert_eq!(
        servers[0].error.as_ref().unwrap().message(),
        "private diagnostic"
    );
    assert!(!format!("{servers:?}").contains("private"));
    client.toggle_mcp_server("docs", false).await?;
    client.reconnect_mcp_server("docs").await?;
    assert_eq!(client.get_context_usage().await?["totalTokens"], 123);
    client.stop_task("task-A").await?;
    client.set_max_thinking_tokens(Some(4096)).await?;
    client.set_max_thinking_tokens(None).await?;
    let preview = client.preview_rewind_files("u1").await?;
    assert!(preview.can_rewind);
    assert_eq!(preview.files_changed.unwrap(), ["a.rs"]);
    assert_eq!((preview.insertions, preview.deletions), (Some(5), Some(2)));
    assert!(client.rewind_files("u1").await?.can_rewind);
    let error = client.rewind_files("u2").await.unwrap_err();
    assert!(!format!("{error:?} {error}").contains("private"));
    assert!(
        matches!(error, Error::ControlRejected {operation:"rewind_files", detail}
        if detail.message() == "private failure")
    );
    assert!(matches!(
        client.get_mcp_status().await,
        Err(Error::Protocol(_))
    ));
    assert!(matches!(
        client.preview_rewind_files("u3").await,
        Err(Error::Protocol(_))
    ));
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn server_changes_handle_early_callbacks_partial_failure_rejection_and_cancel() -> TestResult
{
    let client = mock("dynamic").await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let demo = McpServer::new("demo", "1")?.tool(
        "double",
        "Double an integer",
        json!({"type":"object","properties":{"n":{"type":"integer","minimum":1}},"required":["n"]}),
        move |args| {
            counter.fetch_add(1, Ordering::SeqCst);
            async move {
                Ok(McpToolResult::text(
                    (args["n"].as_u64().unwrap() * 2).to_string(),
                ))
            }
        },
    )?;
    let bad = McpServerConfig::Sdk(McpServer::new("bad", "1")?);
    let docs = McpServerConfig::Http {
        url: "https://example.invalid".into(),
        headers: BTreeMap::new(),
    };
    for (name, config) in [
        (" ", docs.clone()),
        ("unknown", McpServerConfig::ExistingSdk),
        ("mismatched", bad.clone()),
        (
            "broken",
            McpServerConfig::Stdio {
                command: " ".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
        ),
        (
            "broken",
            McpServerConfig::Http {
                url: "".into(),
                headers: BTreeMap::new(),
            },
        ),
    ] {
        let invalid = BTreeMap::from([(name.into(), config)]);
        assert!(matches!(
            client.set_mcp_servers(invalid).await,
            Err(Error::InvalidOption(_))
        ));
    }
    let events = McpServerConfig::Sse {
        url: "https://example.invalid/events".into(),
        headers: BTreeMap::from([("X-Test".into(), "demo".into())]),
    };
    let initial = BTreeMap::from([
        ("demo".into(), McpServerConfig::Sdk(demo)),
        ("bad".into(), bad.clone()),
        ("docs".into(), docs),
        ("events".into(), events),
    ]);
    let result = client.set_mcp_servers(initial).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.added, ["demo", "docs", "events"]);
    assert_eq!(result.errors["bad"].message(), "private failure");
    assert!(!format!("{result:?}").contains("private"));
    let next = BTreeMap::from([
        ("demo".into(), McpServerConfig::ExistingSdk),
        ("bad".into(), bad),
    ]);
    assert!(matches!(
        client.set_mcp_servers(next.clone()).await,
        Err(Error::Protocol(_))
    ));
    assert!(matches!(
        client.set_mcp_servers(next.clone()).await,
        Err(Error::ControlRejected { .. })
    ));
    tokio::select! {
        response = client.set_mcp_servers(next.clone()) => panic!("unexpected response {response:?}"),
        event = client.next_message() => {
            assert!(matches!(event, Some(Ok(Message::System(sys))) if sys.subtype == "update_started"));
        }
    }
    let retry = client.set_mcp_servers(next.clone()).await?;
    assert_eq!(retry.added, ["bad"]);
    assert_eq!(retry.removed, ["docs", "events"]);
    let clear = client.set_mcp_servers(BTreeMap::new()).await?;
    assert_eq!(clear.removed, ["demo", "bad"]);
    assert!(matches!(
        client.set_mcp_servers(next).await,
        Err(Error::InvalidOption(_))
    ));
    client.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, runs a local stdio MCP server without a prompt"]
async fn reconnect_stdio_server() -> TestResult {
    let dir = tempfile::tempdir()?;
    let options = local_cli(&dir);
    let client = ClaudeClient::connect(options.build()).await?;
    let server = McpServerConfig::Stdio {
        command: env!("CARGO_BIN_EXE_mock-claude").into(),
        args: vec!["--mcp-stdio".into()],
        env: BTreeMap::new(),
    };
    let changes = client
        .set_mcp_servers(BTreeMap::from([("fixture".into(), server)]))
        .await?;
    assert!(changes.errors.is_empty());
    assert_eq!(changes.added, ["fixture"]);
    let first = client.get_mcp_status().await?;
    assert_eq!(first[0].status, "connected");
    assert_eq!(first[0].extra["tools"][0]["name"], "report");
    client.reconnect_mcp_server("fixture").await?;
    let second = client.get_mcp_status().await?;
    assert_eq!(second[0].status, "connected");
    assert_ne!(
        first[0].extra["serverInfo"]["version"],
        second[0].extra["serverInfo"]["version"]
    );
    let removed = client.set_mcp_servers(BTreeMap::new()).await?;
    assert_eq!(removed.removed, ["fixture"]);
    assert!(client.get_mcp_status().await?.is_empty());
    client.close().await?;
    Ok(())
}

fn local_cli(dir: &tempfile::TempDir) -> claude_agent_sdk::ClaudeOptionsBuilder {
    let mut options = ClaudeOptions::builder()
        .env_clear()
        .cwd(dir.path())
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env("CLAUDE_CONFIG_DIR", dir.path().join("config"))
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .strict_mcp_config(true)
        .no_session_persistence(true)
        .request_timeout(Duration::from_secs(20));
    for key in [
        "SystemRoot",
        "ComSpec",
        "PATH",
        "ProgramFiles",
        "TMP",
        "TEMP",
        "TMPDIR",
    ] {
        if let Some(value) = std::env::var_os(key) {
            options = options.env(key, value);
        }
    }
    options
}

#[tokio::test]
#[ignore = "requires the installed CLI and uses only local stdio fixtures"]
async fn prewarm_with_startup_servers_and_live_settings() -> TestResult {
    startup_servers(claude_agent_sdk::McpServersDelivery::File).await
}

#[tokio::test]
#[ignore = "requires the installed CLI and uses only local stdio fixtures"]
async fn prewarm_with_initialize_servers() -> TestResult {
    startup_servers(claude_agent_sdk::McpServersDelivery::Initialize).await
}

async fn startup_servers(delivery: claude_agent_sdk::McpServersDelivery) -> TestResult {
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("mcp config.json");
    let mock = env!("CARGO_BIN_EXE_mock-claude");
    std::fs::write(
        &config,
        json!({"mcpServers":{"file":{"command":mock,"args":["--mcp-stdio"]}}}).to_string(),
    )?;
    let options = local_cli(&dir)
        .mcp_servers_delivery(delivery)
        .mcp_config_file(config)
        .external_mcp_server(
            "external",
            McpServerConfig::Stdio {
                command: mock.into(),
                args: vec!["--mcp-stdio".into()],
                env: BTreeMap::new(),
            }
            .with_timeout(Duration::from_secs(15))
            .with_always_load(true),
        )
        .sdk_mcp_server(McpServer::new("sdk", "1")?)
        .build();
    let warm = claude_agent_sdk::prewarm(options).await?;
    let pid = warm.process_id();
    let client = warm.into_client();
    assert_eq!(pid, client.process_id());
    if delivery == claude_agent_sdk::McpServersDelivery::Initialize {
        assert_eq!(client.initialize_response()["mcp_servers_applied"], true);
    }
    client
        .apply_flag_settings(json!({"effortLevel":"high"}))
        .await?;
    assert_eq!(
        client.get_settings().await?["effective"]["effortLevel"],
        "high"
    );
    // initialize acknowledges startup before external stdio handshakes finish.
    let servers = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let servers = client.get_mcp_status().await?;
            if !servers.iter().any(|server| server.status == "pending") {
                return Ok::<_, Error>(servers);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    for name in ["external", "file", "sdk"] {
        assert!(
            servers
                .iter()
                .any(|s| s.name == name && s.status == "connected"),
            "{servers:?}"
        );
    }
    assert!(
        client
            .set_mcp_permission_mode_override(
                "external",
                Some(claude_agent_sdk::McpPermissionMode::Default)
            )
            .await?
            .is_none()
    );
    client.close().await?;
    Ok(())
}
