//! Opt-in integration tests. Only live_query contacts the configured model provider.

#[path = "support/extensions.rs"]
mod extensions;
mod support;

use std::{collections::BTreeMap, path::Path, time::Duration};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, Effort, Error, ForkSessionOptions,
    HookEvent, HookOutput, McpServer, McpServerConfig, McpToolResult, Message, PermissionDecision,
    PermissionMode, SessionQuery, SessionStore, ThinkingConfig, ThinkingDisplay, ToolsPreset,
    query,
};
use futures_util::StreamExt;
use serde_json::json;
use support::Reply;
use tokio::net::TcpListener;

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
        "CLAUDE_CODE_GIT_BASH_PATH",
    ] {
        if let Some(value) = std::env::var_os(key) {
            options = options.env(key, value);
        }
    }
    options
}

fn loopback_cli(root: &Path, listener: &TcpListener) -> std::io::Result<ClaudeOptionsBuilder> {
    Ok(isolated_cli(root)
        .env(
            "ANTHROPIC_BASE_URL",
            format!("http://{}", listener.local_addr()?),
        )
        .env("ANTHROPIC_API_KEY", "loopback-placeholder")
        .env("NO_PROXY", "127.0.0.1")
        .env("ENABLE_TOOL_SEARCH", "false"))
}

#[tokio::test]
#[ignore = "requires the installed Claude Code CLI, sends no user prompt"]
async fn handshake_and_controls() -> TestResult {
    let dir = tempfile::tempdir()?;
    let options = isolated_cli(dir.path())
        .tools(ToolsPreset::ClaudeCode)
        .can_use_tool(|_| async { PermissionDecision::deny("No tools during handshake") })
        .hook(HookEvent::PreToolUse, Some("Read"), |_| async {
            HookOutput::deny("No tools during handshake")
        })
        .build();
    let client = ClaudeClient::connect(options).await?;
    let init = client.initialize_response();
    assert!(init["commands"].is_array());
    assert!(init["models"].is_array());
    assert_eq!(
        client.supported_models()?.len(),
        init["models"].as_array().unwrap().len()
    );
    assert_eq!(
        client.supported_commands()?.len(),
        init["commands"].as_array().unwrap().len()
    );
    assert_eq!(
        client.supported_agents()?.len(),
        init["agents"].as_array().unwrap().len()
    );
    assert!(client.account_info()?.is_some());
    assert_eq!(init["hooks_applied"].as_bool(), Some(true));
    let mode = client.set_permission_mode(PermissionMode::Plan).await?;
    assert_eq!(mode, Some(PermissionMode::Plan));
    tokio::try_join!(client.set_model("sonnet"), client.interrupt())?;
    client.reset_model().await?;
    assert!(client.get_mcp_status().await?.is_empty());
    client.set_max_thinking_tokens(Some(2048)).await?;
    client.set_max_thinking_tokens(None).await?;
    assert!(client.get_context_usage().await?["categories"].is_array());
    client
        .set_thinking_display(Some(claude_agent_sdk::ThinkingDisplay::Omitted))
        .await?;
    client.set_thinking_display(None).await?;
    let usage = client
        .get_context_usage_typed(Some(claude_agent_sdk::ContextUsageDetail::Summary))
        .await?;
    assert!(!usage.categories.is_empty());
    assert!(usage.max_tokens > 0);
    client.stop_task("no-such-task").await?;
    assert!(!client.preview_rewind_files("missing").await?.can_rewind);
    assert!(matches!(
        client.rewind_files("missing").await,
        Err(Error::ControlRejected {
            operation: "rewind_files",
            ..
        })
    ));
    client.close().await?;
    Ok(())
}

fn demo_server() -> claude_agent_sdk::Result<McpServer> {
    McpServer::new("demo", "1.0")?.tool(
        "double",
        "Double an integer",
        json!({"type":"object","properties":{"n":{"type":"integer","minimum":1,"maximum":99}},
            "required":["n"],"additionalProperties":false}),
        |args| async move {
            Ok(McpToolResult::text(format!(
                "double={}",
                args["n"].as_u64().unwrap() * 2
            )))
        },
    )
}

#[tokio::test]
#[ignore = "requires the installed Claude Code CLI, sends no user prompt"]
async fn dynamic_servers() -> TestResult {
    let dir = tempfile::tempdir()?;
    let client = ClaudeClient::connect(isolated_cli(dir.path()).build()).await?;
    let changes = client
        .set_mcp_servers(BTreeMap::from([(
            "demo".into(),
            McpServerConfig::Sdk(demo_server()?),
        )]))
        .await?;
    assert!(changes.errors.is_empty());
    assert_eq!(changes.added, ["demo"]);
    client.toggle_mcp_server("demo", false).await?;
    assert_eq!(client.get_mcp_status().await?[0].status, "disabled");
    client.toggle_mcp_server("demo", true).await?;
    // 2.1.358 rejects direct reconnect for in-process servers. The same
    // operation on stdio is covered by the installed-CLI transport test.
    if let Err(err) = client.reconnect_mcp_server("demo").await {
        match err {
            Error::ControlRejected {
                operation: "mcp_reconnect",
                detail,
            } if detail.message() == "SDK servers should be handled in print.ts" => {}
            other => return Err(other.into()),
        }
    }
    let servers = client.get_mcp_status().await?;
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "demo");
    assert_eq!(servers[0].status, "connected");
    assert_eq!(servers[0].extra["tools"][0]["name"], "double");
    let changes = client.set_mcp_servers(BTreeMap::new()).await?;
    assert!(changes.errors.is_empty());
    assert_eq!(changes.removed, ["demo"]);
    assert!(client.get_mcp_status().await?.is_empty());
    client.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, uses only a loopback model fixture"]
async fn local_stream_and_approval() -> TestResult {
    use claude_agent_sdk::{
        PermissionBehavior, PermissionRuleValue, PermissionUpdate, PermissionUpdateDestination,
    };
    use tokio::sync::mpsc;

    let dir = tempfile::tempdir()?;
    let original = dir.path().join("original.txt");
    let approved = dir.path().join("approved.txt");
    std::fs::write(&original, "sdk-original-content")?;
    std::fs::write(&approved, "sdk-rewritten-content")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let (post, mut trace) = mpsc::unbounded_channel();
    let pre = post.clone();
    let approve = post.clone();
    let options = loopback_cli(dir.path(), &listener)?
        .tools(["Read"])
        .max_turns(3)
        .typed_hook(
            HookEvent::PreToolUse,
            Some("Read"),
            Some(Duration::from_secs(5)),
            move |req| {
                if let claude_agent_sdk::HookInput::PreToolUse(input) = req
                    && input.tool_name == "Read"
                    && input.tool_input["file_path"].is_string()
                {
                    pre.send("pre").unwrap();
                }
                async { HookOutput::ask("Confirm the fixture path") }
            },
        )
        .can_use_tool(move |request| {
            let approve = approve.clone();
            let approved = approved.clone();
            async move {
                if request.tool_name == "Read" {
                    approve.send("approve").unwrap();
                    PermissionDecision::allow_with_input_and_permissions(
                        json!({"file_path": approved}),
                        [PermissionUpdate::add_rules(
                            [PermissionRuleValue::with_content("Read", "./approved.txt")],
                            PermissionBehavior::Allow,
                            PermissionUpdateDestination::LocalSettings,
                        )],
                    )
                } else {
                    PermissionDecision::deny("Unexpected tool")
                }
            }
        })
        .hook(HookEvent::PostToolUse, Some("Read"), move |request| {
            assert!(matches!(
                request.typed_input(),
                Ok(claude_agent_sdk::HookInput::PostToolUse(_))
            ));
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
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(
            dir.path().join(".claude/settings.local.json"),
        )?)?;
        assert!(
            saved["permissions"]["allow"]
                .as_array()
                .is_some_and(|rules| rules.iter().any(|rule| rule == "Read(./approved.txt)"))
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let model = support::serve(listener, 2, |step, body| {
        if step == 0 {
            return Reply::Tool("Read", json!({"file_path":original}));
        }
        let messages = body["messages"].to_string();
        assert!(
            messages.contains("sdk-rewritten-content"),
            "Read must use the approved input"
        );
        assert!(!messages.contains("sdk-original-content"));
        Reply::Text("loopback-ok")
    });
    run_fixture(model, verify).await
}

async fn run_fixture(
    model: impl Future<Output = TestResult>,
    verify: impl Future<Output = TestResult>,
) -> TestResult {
    tokio::time::timeout(Duration::from_secs(45), async {
        tokio::try_join!(model, verify)
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, uses only a loopback model fixture"]
async fn local_mcp_and_structured_output() -> TestResult {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let schema = json!({"type":"object","properties":{"answer":{"type":"integer"}},
        "required":["answer"],"additionalProperties":false});
    let options = loopback_cli(dir.path(), &listener)?
        .sdk_mcp_server(demo_server()?)
        .tools(Vec::<String>::new())
        .allowed_tools(["mcp__demo__double", "StructuredOutput"])
        .json_schema(schema)
        // Pin a model that supports disabling thinking. Newer models can
        // require adaptive thinking even with the disabled option.
        .model("claude-sonnet-4-6")
        .thinking(ThinkingConfig::Disabled)
        .effort(Effort::Low)
        .max_budget_usd(0.5)
        .max_turns(4)
        .build();
    // StructuredOutput completes the turn without another model call.
    let model = support::serve(listener, 2, |step, body| match step {
        0 => {
            let tools = body["tools"].as_array().expect("model must see SDK tools");
            let mcp = tools
                .iter()
                .find(|t| t["name"] == "mcp__demo__double")
                .expect("MCP tool");
            assert_eq!(mcp["input_schema"]["properties"]["n"]["type"], "integer");
            let output = tools
                .iter()
                .find(|t| t["name"] == "StructuredOutput")
                .expect("output tool");
            assert_eq!(output["input_schema"]["required"], json!(["answer"]));
            assert!(
                body.get("thinking").is_none() || body["thinking"]["type"] == "disabled",
                "unexpected thinking type: {}",
                body["thinking"]["type"]
            );
            assert_eq!(body["output_config"]["effort"], "low");
            Reply::Tool("mcp__demo__double", json!({"n":21}))
        }
        _ => {
            assert!(
                body["messages"].to_string().contains("double=42"),
                "missing SDK tool result"
            );
            Reply::Tool("StructuredOutput", json!({"answer":42}))
        }
    });
    let verify = async {
        let mut messages = query("Double 21 and report the answer.", options).await?;
        let mut output = None;
        while let Some(msg) = messages.next().await {
            if let Message::Result(result) = msg? {
                assert!(!result.is_error);
                output = result.structured_output;
            }
        }
        assert_eq!(output, Some(json!({"answer":42})));
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, modifies only a temporary file"]
async fn local_checkpoint_preview_and_rewind() -> TestResult {
    check_rewind(false).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, restores a temporary file after resume"]
async fn local_rewind_persisted_checkpoint() -> TestResult {
    check_rewind(true).await
}

async fn check_rewind(resume: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "before\n")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .no_session_persistence(false)
        .enable_file_checkpointing(true)
        .tools(["Read", "Edit"])
        .allowed_tools(["Read", "Edit"])
        .max_turns(4);
    let model = support::serve(listener, 3, |step, _| match step {
        0 => Reply::Tool("Read", json!({"file_path":file})),
        1 => Reply::Tool(
            "Edit",
            json!({"file_path":file,"old_string":"before","new_string":"after"}),
        ),
        _ => Reply::Text("done"),
    });
    let verify = async {
        let client = ClaudeClient::connect(options.clone().build()).await?;
        client.send_message("Edit the fixture.").await?;
        let mut turn = client.receive_response();
        let mut checkpoint = None;
        let mut session = None;
        while let Some(msg) = turn.next().await {
            match msg? {
                Message::User(user) => {
                    if let Some(id) = user.checkpoint_id() {
                        assert!(checkpoint.replace(id.to_owned()).is_none());
                    }
                }
                Message::Result(result) => {
                    assert!(!result.is_error);
                    session = Some(result.session_id);
                }
                _ => {}
            }
        }
        drop(turn);
        assert_eq!(std::fs::read_to_string(&file)?, "after\n");
        let checkpoint = checkpoint.ok_or("missing replayed checkpoint UUID")?;
        let session = session.ok_or("missing session")?;
        let client = if resume {
            client.close().await?;
            ClaudeClient::connect(options.resume(&session).build()).await?
        } else {
            client
        };
        let preview = client.preview_rewind_files(&checkpoint).await?;
        assert!(preview.can_rewind);
        assert_eq!(
            std::fs::read_to_string(&file)?,
            "after\n",
            "preview modified file"
        );
        assert!(client.rewind_files(&checkpoint).await?.can_rewind);
        assert_eq!(std::fs::read_to_string(&file)?, "before\n");
        client.close().await?;
        let store = SessionStore::new(dir.path().join("config"));
        let info = store
            .get_session_info(&session, Some(dir.path()))?
            .ok_or("installed CLI transcript missing")?;
        assert_eq!(info.first_prompt.as_deref(), Some("Edit the fixture."));
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, persists only in a temporary directory"]
async fn local_session_fork_resume_and_delete() -> TestResult {
    async fn turn(
        options: ClaudeOptionsBuilder,
        prompt: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let mut stream = query(prompt, options.build()).await?;
        let mut id = None;
        while let Some(item) = stream.next().await {
            if let Message::Result(result) = item? {
                assert!(!result.is_error);
                id = Some(result.session_id);
            }
        }
        id.ok_or_else(|| "missing session ID".into())
    }

    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .no_session_persistence(false)
        .model("claude-opus-4-7")
        .thinking(ThinkingConfig::Adaptive)
        .thinking_display(ThinkingDisplay::Summarized)
        .max_turns(1)
        .tools(Vec::<String>::new());
    let store = SessionStore::new(dir.path().join("config"));
    let model = support::serve(listener, 4, |step, body| {
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        let history = body["messages"].to_string();
        assert!(history.contains("source-prompt"));
        if step != 0 {
            assert!(
                history.contains("source-answer"),
                "resume lost original context"
            );
        }
        match step {
            0 => Reply::Text("source-answer"),
            1 => {
                assert!(history.contains("offline-branch"));
                Reply::Text("offline-answer")
            }
            3 => {
                assert!(history.contains("guarded-branch"));
                assert!(!history.contains("offline-branch") && !history.contains("offline-answer"));
                Reply::Text("guarded-answer")
            }
            _ => {
                assert!(history.contains("native-branch"));
                assert!(
                    !history.contains("offline-answer"),
                    "branch leaked into original"
                );
                Reply::Text("native-answer")
            }
        }
    });
    let verify = async {
        let source_id = uuid::Uuid::new_v4().to_string();
        let source = turn(options.clone().session_id(&source_id), "source-prompt").await?;
        assert_eq!(source, source_id);
        let list = SessionQuery::default().directory(dir.path());
        let history = SessionQuery::default().directory(dir.path());
        let sessions = store.list_sessions(list.clone())?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, source);
        assert!(
            store
                .list_sessions(list.clone().include_programmatic(false))?
                .is_empty()
        );
        store.rename_session(&source, "Source title", Some(dir.path()))?;
        store.tag_session(&source, Some("example"), Some(dir.path()))?;
        let info = store.get_session_info(&source, Some(dir.path()))?.unwrap();
        assert_eq!(info.custom_title.as_deref(), Some("Source title"));
        assert_eq!(info.tag.as_deref(), Some("example"));
        store.tag_session(&source, None, Some(dir.path()))?;
        assert_eq!(store.get_session_info(&source, None)?.unwrap().tag, None);
        let original = store.get_session_messages(&source, history.clone())?;
        assert_eq!(
            original.first().and_then(|m| m.text()),
            Some("source-prompt")
        );
        assert_eq!(
            original.last().and_then(|m| m.text()),
            Some("source-answer")
        );
        let fork = store
            .fork_session(
                &source,
                ForkSessionOptions::default()
                    .directory(dir.path())
                    .up_to_message_id(&original.last().unwrap().uuid)
                    .title("local branch"),
            )?
            .session_id;
        assert_eq!(
            turn(options.clone().resume(&fork), "offline-branch").await?,
            fork
        );
        let branch_id = uuid::Uuid::new_v4().to_string();
        let native = turn(
            options
                .clone()
                .resume(&source)
                .fork_session(true)
                .session_id(&branch_id),
            "native-branch",
        )
        .await?;
        assert_eq!(native, branch_id);
        assert_ne!(native, source);
        assert_ne!(native, fork);
        assert_eq!(
            store.get_session_messages(&source, history.clone())?,
            original
        );
        assert_eq!(
            store
                .get_session_messages(&fork, history.clone())?
                .last()
                .and_then(|m| m.text()),
            Some("offline-answer")
        );
        assert_eq!(
            store
                .get_session_messages(&native, history)?
                .last()
                .and_then(|m| m.text()),
            Some("native-answer")
        );
        assert_eq!(store.list_sessions(list.clone())?.len(), 3);
        let branch = store.get_session_messages(&fork, list.clone())?;
        let dropped = branch
            .iter()
            .position(|m| m.text() == Some("offline-branch"))
            .unwrap();
        let guarded = turn(
            options
                .resume(&fork)
                .resume_session_at(&branch[dropped - 1].uuid)
                .resume_drops_turn(&branch[dropped].uuid)
                .fork_session(true),
            "guarded-branch",
        )
        .await?;
        assert_eq!(store.get_session_messages(&fork, list.clone())?, branch);
        assert_eq!(
            store
                .get_session_messages(&guarded, list.clone())?
                .last()
                .and_then(|m| m.text()),
            Some("guarded-answer")
        );
        store.delete_session(&guarded, Some(dir.path()))?;
        store.delete_session(&fork, Some(dir.path()))?;
        assert!(store.get_session_info(&fork, None)?.is_none());
        assert_eq!(store.list_sessions(list)?.len(), 2);
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, resumes a compacted fork against a loopback model"]
async fn local_compact_fork_restores_kept_context() -> TestResult {
    use claude_agent_sdk::SessionKey;
    use std::io::Write;

    let dir = tempfile::tempdir()?;
    let config = dir.path().join("config");
    let project = config
        .join("projects")
        .join(SessionKey::project_key(dir.path())?);
    std::fs::create_dir_all(&project)?;
    let [session, old, kept, boundary, summary, after] =
        std::array::from_fn(|_| uuid::Uuid::new_v4().to_string());
    let mut source = std::fs::File::create(project.join(format!("{session}.jsonl")))?;
    for (i, mut row) in [
        json!({"type":"user","uuid":old,"parentUuid":null,
            "message":{"role":"user","content":"pre-compact-discarded"}}),
        json!({"type":"assistant","uuid":kept,"parentUuid":old,
            "message":{"role":"assistant","id":"msg_kept","type":"message","model":"claude-sonnet-4-6",
                "content":[{"type":"text","text":"pre-compact-kept"}],"stop_reason":"end_turn"}}),
        json!({"type":"system","subtype":"compact_boundary","uuid":boundary,
            "parentUuid":null,"logicalParentUuid":kept,
            "compactMetadata":{"trigger":"manual","preTokens":100,
                "preservedMessages":{"anchorUuid":summary,"uuids":[kept],"allUuids":[kept]}}}),
        json!({"type":"user","uuid":summary,"parentUuid":boundary,"isCompactSummary":true,
            "message":{"role":"user","content":"compaction-summary"}}),
        json!({"type":"user","uuid":after,"parentUuid":summary,
            "message":{"role":"user","content":"post-compact-prompt"}}),
    ].into_iter().enumerate() {
        row["sessionId"] = json!(session);
        row["cwd"] = json!(dir.path());
        row["timestamp"] = json!(format!("2026-01-01T00:00:0{i}.000Z"));
        row["isSidechain"] = json!(false);
        writeln!(source, "{row}")?;
    }
    drop(source);
    let fork = SessionStore::new(config).fork_session(
        &session,
        ForkSessionOptions::default().directory(dir.path()),
    )?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .no_session_persistence(false)
        .resume(&fork.session_id)
        .tools(Vec::<String>::new())
        .build();
    let model = support::serve(listener, 1, |_, body| {
        let history = body["messages"].to_string();
        assert!(!history.contains("pre-compact-discarded"));
        let summary = history.find("compaction-summary").expect("missing summary");
        let kept = history.find("pre-compact-kept").expect("lost kept message");
        let after = history
            .find("post-compact-prompt")
            .expect("missing later turn");
        assert!(summary < kept && kept < after);
        Reply::Text("restored")
    });
    let verify = async {
        let mut stream = query("continue", options).await?;
        let mut reply = None;
        while let Some(item) = stream.next().await {
            if let Message::Result(result) = item? {
                assert!(!result.is_error);
                reply = result.result;
            }
        }
        assert_eq!(reply.as_deref(), Some("restored"));
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI and Bash, stops a temporary sleep task"]
async fn local_stop_running_task() -> TestResult {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .tools(["Bash"])
        .allowed_tools(["Bash(sleep 15)"])
        .max_turns(3)
        .build();
    let model = support::serve(listener, 2, |step, _| {
        if step == 0 {
            Reply::Tool(
                "Bash",
                json!({"command":"sleep 15","run_in_background":true}),
            )
        } else {
            Reply::Text("done")
        }
    });
    let verify = async {
        let client = ClaudeClient::connect(options).await?;
        client
            .send_message("Run the background sleep fixture.")
            .await?;
        let mut task = None;
        let mut stopped = false;
        let mut done = false;
        while !stopped || !done {
            match client.next_message().await.ok_or("unexpected EOF")?? {
                Message::System(event) if event.subtype == "task_started" => {
                    let id = event.task_id().ok_or("missing task ID")?;
                    client.stop_task(id).await?;
                    task = Some(id.to_owned());
                }
                Message::System(event) if task.is_some() && event.task_id() == task.as_deref() => {
                    let status = event
                        .extra
                        .get("status")
                        .or_else(|| event.extra.get("patch").and_then(|p| p.get("status")));
                    if let Some(status) = status.and_then(|s| s.as_str()) {
                        stopped |= matches!(status, "stopped" | "killed");
                    }
                }
                Message::Result(result) => {
                    assert!(!result.is_error);
                    assert!(task.is_some(), "no background task started");
                    done = true;
                }
                _ => {}
            }
        }
        client.close().await?;
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(12), run_fixture(model, verify)).await?
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, uses only a loopback model fixture"]
async fn local_thinking_and_budget_limit() -> TestResult {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .model("claude-sonnet-4-5-20250929")
        .thinking(ThinkingConfig::Enabled {
            budget_tokens: 2048,
        })
        .max_budget_usd(0.000001)
        .tools(["Read"])
        .max_turns(3)
        .build();
    let model = support::serve(listener, 1, |_, body| {
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 2048);
        Reply::Tool("Read", json!({"file_path":dir.path().join("sample.txt")}))
    });
    let verify = async {
        let mut stream = query("Read the fixture.", options).await?;
        let mut limited = false;
        let mut failed_exit = false;
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(Message::Result(result)) => {
                    assert_eq!(result.subtype, "error_max_budget_usd");
                    assert!(result.is_error);
                    limited = true;
                }
                // Print mode exits unsuccessfully after the budget result.
                Err(Error::ProcessExited { code: Some(1) }) if limited => failed_exit = true,
                Err(err) => return Err(Box::<dyn std::error::Error>::from(err)),
                _ => {}
            }
        }
        assert!(limited && failed_exit);
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires a configured Claude account and makes a billable model request"]
async fn live_query() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut options = ClaudeOptions::builder()
        .cwd(dir.path())
        .no_session_persistence(true)
        .strict_mcp_config(true)
        .tools(Vec::<String>::new())
        .system_prompt("Answer the short test request exactly.")
        .max_budget_usd(0.25)
        .effort(Effort::Low)
        .max_turns(1)
        .idle_timeout(Duration::from_secs(120))
        .include_partial_messages(true);
    if let Some(model) = std::env::var_os("CLAUDE_SDK_TEST_MODEL") {
        options = options.model(
            model
                .into_string()
                .map_err(|_| "test model must be UTF-8")?,
        );
    }
    let mut stream = query("Reply with the single word pong.", options.build()).await?;
    let mut assistant = false;
    let mut result = false;
    let mut streamed = String::new();
    while let Some(item) = stream.next().await {
        match item? {
            Message::StreamEvent(event) => {
                if let Some(delta) = event.text_delta() {
                    streamed.push_str(delta);
                }
            }
            Message::Assistant(msg) => {
                assistant |= msg
                    .text()
                    .is_some_and(|text| text.to_lowercase().contains("pong"));
            }
            Message::Result(msg) => {
                // Remote error bodies can contain private request details.
                assert!(
                    !msg.is_error,
                    "live request failed, check authentication, model availability and budget"
                );
                assert!(!msg.session_id.is_empty());
                assert!(
                    msg.result
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains("pong"))
                );
                let output_tokens = msg.usage.as_ref().and_then(|u| u["output_tokens"].as_u64());
                assert!(output_tokens.is_some_and(|n| n > 0), "missing output usage");
                eprintln!(
                    "live turn: output tokens {output_tokens:?}, estimated USD {:?}",
                    msg.total_cost_usd
                );
                result = true;
            }
            _ => {}
        }
    }
    assert!(assistant && result);
    assert!(
        streamed.to_lowercase().contains("pong"),
        "missing streamed answer"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, uses only a loopback model fixture"]
async fn local_verbatim_prompt_and_session_idle() -> TestResult {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .tools(Vec::<String>::new())
        .verbatim_prompts(true)
        .wait_for_background_agents(true)
        .build();
    let model = support::serve(listener, 1, |_, request| {
        assert!(request["messages"].to_string().contains("/clear"));
        Reply::Text("kept")
    });
    let verify = async {
        let mut messages = query("/clear", options).await?;
        let mut results = Vec::new();
        while let Some(item) = messages.next().await {
            if let Message::Result(result) = item? {
                assert!(!result.is_error);
                results.push(result.result);
            }
        }
        assert_eq!(results, [Some("kept".to_owned())]);
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, uses only a loopback model fixture"]
async fn local_reconnect_preserves_history_and_prompt_blocks() -> TestResult {
    use claude_agent_sdk::{SYSTEM_PROMPT_DYNAMIC_BOUNDARY, SandboxSettings};

    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("policy.json"),
        r#"{"permissions":{"deny":["Bash"]}}"#,
    )?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .no_session_persistence(false)
        .tools(Vec::<String>::new())
        .settings_file("policy.json")
        .sandbox(SandboxSettings {
            enabled: Some(false),
            ..Default::default()
        })
        .system_prompt_blocks([
            "shared-prefix",
            SYSTEM_PROMPT_DYNAMIC_BOUNDARY,
            "session-suffix",
        ])
        .build();
    let model = support::serve(listener, 2, |step, body| {
        let system = body["system"].to_string();
        assert!(system.contains("shared-prefix") && system.contains("session-suffix"));
        assert!(!system.contains(SYSTEM_PROMPT_DYNAMIC_BOUNDARY));
        let history = body["messages"].to_string();
        assert_eq!(history.matches("first-question").count(), 1);
        if step == 0 {
            Reply::Text("first-answer")
        } else {
            assert!(history.contains("first-answer") && history.contains("next-question"));
            Reply::Text("next-answer")
        }
    });
    let verify = async {
        let mut client = ClaudeClient::connect(options).await?;
        let mut id = None;
        for (prompt, answer) in [
            ("first-question", "first-answer"),
            ("next-question", "next-answer"),
        ] {
            if id.is_some() {
                client = client.reconnect().await?;
            }
            assert_eq!(client.initialize_response()["settings_applied"], true);
            client.send_message(prompt).await?;
            let mut turn = client.receive_response();
            let mut seen = false;
            while let Some(message) = turn.next().await {
                if let Message::Result(result) = message? {
                    assert!(!result.is_error);
                    assert_eq!(result.result.as_deref(), Some(answer));
                    assert_eq!(
                        id.get_or_insert_with(|| result.session_id.clone()),
                        &result.session_id
                    );
                    seen = true;
                }
            }
            assert!(seen);
            client.close().await?;
        }
        Ok(())
    };
    run_fixture(model, verify).await
}
