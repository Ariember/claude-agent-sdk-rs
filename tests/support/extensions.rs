use super::*;
use claude_agent_sdk::{AgentDefinition, SandboxSettings, SettingSource};

#[tokio::test]
#[ignore = "requires Claude Code with tool aliases and unattended prompts, uses a loopback model"]
async fn local_aliases_with_unattended_prompts() -> TestResult {
    use claude_agent_sdk::PermissionPrompts;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let asked = Arc::new(AtomicBool::new(false));
    let callback = asked.clone();
    let options = loopback_cli(dir.path(), &listener)?
        .tools(Vec::<String>::new())
        .tool_aliases([("Read", "mcp__demo__double")])
        .allowed_tools(["mcp__demo__double"])
        .permission_prompts(PermissionPrompts::None)
        .can_use_tool(move |_| {
            callback.store(true, Ordering::SeqCst);
            async { PermissionDecision::deny("unexpected prompt") }
        })
        .model("claude-sonnet-4-6")
        .max_turns(2);
    let model = support::serve(listener, 4, |step, body| {
        if step % 2 == 0 {
            return Reply::Tool("Read", json!({"n":21}));
        }
        let result = &body["messages"].as_array().unwrap().last().unwrap()["content"][0];
        assert_eq!(result["type"], "tool_result");
        if step == 1 {
            assert!(result["content"].to_string().contains("double=42"));
        } else {
            assert_eq!(result["is_error"], true);
            assert!(!result["content"].to_string().contains("double=42"));
        }
        Reply::Text("finished")
    });
    let verify = async {
        for server in [demo_server()?, demo_server()?.always_ask_tool("double")?] {
            let launch = options.clone().sdk_mcp_server(server).build();
            let mut stream = query("probe", launch).await?;
            let mut finished = false;
            while let Some(item) = stream.next().await {
                if let Message::Result(result) = item? {
                    finished = !result.is_error && result.result.as_deref() == Some("finished");
                }
            }
            assert!(finished);
            assert!(!asked.load(Ordering::SeqCst));
        }
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, uses a temporary plugin and loopback model"]
async fn local_agent_settings() -> TestResult {
    let dir = tempfile::tempdir()?;
    let plugin = dir.path().join("fixture plugin");
    std::fs::create_dir_all(plugin.join(".claude-plugin"))?;
    std::fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"fixture","version":"1.0.0","description":"local test"}"#,
    )?;
    std::fs::create_dir_all(plugin.join("skills/report"))?;
    std::fs::write(
        plugin.join("skills/report/SKILL.md"),
        "---\nname: report\ndescription: Report test results\n---\nProduce a report.",
    )?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(dir.path(), &listener)?
        .model("claude-opus-4-7")
        .fallback_model("sonnet")
        .betas(["context-1m-2025-08-07"])
        .task_budget(12000)
        .tools(["Agent", "Skill"])
        .setting_sources([SettingSource::Project])
        .plugin_dir(plugin)
        .skills(["fixture:report"])
        .sandbox(SandboxSettings {
            enabled: Some(false),
            ..Default::default()
        })
        .define_agent(
            "inspector",
            AgentDefinition::new("Fixture agent", "fixture-system-instruction"),
        )
        .agent("inspector")
        .forward_subagent_text(true)
        .max_turns(1)
        .build();
    let model = support::serve(listener, 1, |_, body| {
        assert!(
            body["system"]
                .to_string()
                .contains("fixture-system-instruction"),
            "missing agent prompt"
        );
        assert_eq!(body["output_config"]["task_budget"]["total"], 12000);
        Reply::Text("agent-ok")
    });
    let verify = async {
        let mut stream = query("respond", options).await?;
        let mut loaded = false;
        let mut result = false;
        while let Some(item) = stream.next().await {
            match item? {
                Message::System(m) if m.subtype == "init" => {
                    let names = m
                        .extra
                        .get("skills")
                        .and_then(|v| v.as_array())
                        .ok_or("missing skills")?;
                    loaded = names.iter().any(|name| name == "fixture:report");
                }
                Message::Result(m) => {
                    result = !m.is_error && m.result.as_deref() == Some("agent-ok")
                }
                _ => {}
            }
        }
        assert!(loaded, "CLI did not load the requested plugin skill");
        assert!(result);
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires the native Claude CLI, restores an external transcript on loopback"]
async fn local_session_store() -> TestResult {
    use claude_agent_sdk::{ExternalSessionStore, InMemorySessionStore, SessionKey};
    use std::sync::Arc;

    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let store = Arc::new(InMemorySessionStore::new());
    let options = loopback_cli(dir.path(), &listener)?
        .no_session_persistence(false)
        .session_store(store.clone())
        .tools(Vec::<String>::new())
        .max_turns(1);
    let model = support::serve(listener, 3, |step, body| {
        let history = body["messages"].to_string();
        assert!(history.contains("external-first"));
        if step > 0 {
            assert!(
                history.contains("external-answer"),
                "original answer missing"
            );
            assert!(history.contains("external-resume"));
        }
        if step == 2 {
            assert!(history.contains("external-continue"));
        }
        Reply::Text("external-answer")
    });
    let verify = async {
        let id = uuid::Uuid::new_v4().to_string();
        let key = SessionKey::new(dir.path(), &id)?;
        let config = dir.path().join("empty-host");
        let host = options.clone().env("CLAUDE_CONFIG_DIR", &config);
        for (i, (opts, prompt)) in [
            (options.session_id(&id), "external-first"),
            (host.clone().resume(&id), "external-resume"),
            (host.continue_conversation(true), "external-continue"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut responses = query(prompt, opts.build()).await?;
            let mut done = false;
            while let Some(item) = responses.next().await {
                if let Message::Result(result) = item? {
                    assert!(!result.is_error);
                    assert_eq!(result.session_id, id);
                    let rows = store.load(&key).await?.ok_or("empty store at result")?;
                    let history = rows.iter().filter(|row| row["type"] == "assistant").count();
                    assert_eq!(history, i + 1);
                    done = true;
                }
            }
            assert!(done);
        }
        assert!(
            !config.join("projects").exists(),
            "resume wrote the caller's config"
        );
        assert_eq!(store.list_sessions(&key.project_key).await?.len(), 1);
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires a native Claude CLI, sends prompts to a loopback model only"]
async fn skill_filter_and_minimal_prompt() -> TestResult {
    let root = tempfile::tempdir()?;
    let plugin = root.path().join("fixture");
    std::fs::create_dir_all(plugin.join(".claude-plugin"))?;
    std::fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"fixture","version":"1.0.0"}"#,
    )?;
    for skill in ["alpha-probe", "beta-probe"] {
        let dir = plugin.join("skills").join(skill);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {skill}\ndescription: description-{skill}\n---\nFixture."),
        )?;
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let options = loopback_cli(root.path(), &listener)?
        .tools(["Skill"])
        .model("claude-opus-4-7")
        .setting_sources([SettingSource::Project])
        .plugin_dir(plugin)
        .settings(json!({"language":"english"}))
        .settings_delivery(claude_agent_sdk::SettingsDelivery::Initialize)
        .max_turns(1);
    let mut minimal = None;
    let model = support::serve(listener, 3, |step, body| {
        let request = body.to_string();
        let length = body["system"].to_string().len();
        if step == 0 {
            minimal = Some(length);
        } else {
            assert!(length > minimal.unwrap(), "expected the full preset");
            assert!(
                request.contains("description-alpha-probe"),
                "missing requested skill"
            );
            assert_eq!(request.contains("description-beta-probe"), step == 1);
        }
        Reply::Text("ok")
    });
    let verify = async {
        for launch in [
            options.clone().minimal_system_prompt(),
            options.clone(),
            options.skills(["fixture:alpha-probe"]),
        ] {
            let mut stream = query("respond", launch.build()).await?;
            let mut success = false;
            while let Some(item) = stream.next().await {
                if let Message::Result(result) = item? {
                    success = !result.is_error;
                }
            }
            assert!(success);
        }
        Ok(())
    };
    run_fixture(model, verify).await
}

#[tokio::test]
#[ignore = "requires Claude Code with --await-claim, sends no user prompt"]
async fn claim_and_reinitialize() -> TestResult {
    use claude_agent_sdk::{ClaimOptions, prewarm_spare};
    let root = tempfile::tempdir()?;
    let project = root.path().join("project");
    std::fs::create_dir_all(&project)?;
    let spare = prewarm_spare(isolated_cli(root.path()).build()).await?;
    let pid = spare.process_id();
    let exited = spare.exited();
    let (warm, claimed) = spare
        .claim_with_receipt(
            &project,
            ClaimOptions {
                permission_mode: Some(PermissionMode::Plan),
                title: Some("fixture".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(!claimed.session_id.is_empty());
    assert!(claimed.initialize.is_some());
    assert!(claimed.sdk_mcp_settled.is_some());
    let client = warm.into_client();
    assert_eq!(client.process_id(), pid);
    assert!(client.reinitialize().await?["commands"].is_array());
    let receipt = client
        .interrupt_with_receipt(true)
        .await?
        .ok_or("missing receipt")?;
    assert!(receipt.still_queued.is_empty());
    assert_eq!(receipt.cancelled.as_deref(), Some([].as_slice()));
    client.close().await?;
    exited.await?;
    Ok(())
}

#[tokio::test]
#[ignore = "uses only a temporary Claude configuration and local files"]
async fn local_settings_and_reload() -> TestResult {
    use claude_agent_sdk::{HookFailure, SettingsDelivery, UpdateSettingsSource};
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("fixture.txt");
    std::fs::write(&file, "local fixture")?;
    let client = ClaudeClient::connect(
        isolated_cli(dir.path())
            .allowed_tools(["Read"])
            .setting_sources([
                SettingSource::User,
                SettingSource::Local,
                SettingSource::Project,
            ])
            .managed_settings(json!({"sandbox":{"network":{"allowManagedDomainsOnly":true}}}))
            .settings_delivery(SettingsDelivery::Initialize)
            .hook_with_policy(
                HookEvent::PreToolUse,
                Some("Read"),
                None,
                HookFailure::Block,
                |_| async { Ok(HookOutput::default()) },
            )
            .build(),
    )
    .await?;
    client.reload_skills().await?;
    client.reload_output_styles().await?;
    client.reload_plugins().await?;
    let path = file.to_str().unwrap();
    assert_eq!(client.read_file(path).await?.contents, "local fixture");
    let modified = std::fs::metadata(&file)?
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)?;
    client
        .seed_read_state(path, modified.as_millis() as u64)
        .await?;
    assert!(matches!(
        client
            .update_settings(
                UpdateSettingsSource::UserSettings,
                json!({"outputStyle":"default"})
            )
            .await,
        Err(Error::InvalidOption(_))
    ));
    client
        .update_settings(
            UpdateSettingsSource::LocalSettings,
            json!({"outputStyle":"default"}),
        )
        .await?;
    let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(
        dir.path().join(".claude/settings.local.json"),
    )?)?;
    assert_eq!(settings["outputStyle"], "default");
    client.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Claude Code with per-tool MCP policies, uses a loopback model"]
async fn local_mcp_tool_policy() -> TestResult {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let approvals = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = McpServer::new("probe", "1.0")?.tool(
        "inspect",
        "Fixture",
        json!({"type":"object","properties":{}}),
        move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { Ok(McpToolResult::text("unexpected execution")) }
        },
    )?;
    let options = loopback_cli(dir.path(), &listener)?
        .tools(Vec::<String>::new())
        .allowed_tools(["mcp__probe__inspect"])
        .model("claude-sonnet-4-6")
        .max_turns(2);
    let model = support::serve(listener, 4, |index, body| {
        if index % 2 == 0 {
            Reply::Tool("mcp__probe__inspect", json!({}))
        } else {
            assert!(
                !body["messages"]
                    .to_string()
                    .contains("unexpected execution")
            );
            Reply::Text("finished")
        }
    });
    let verify = async {
        for (i, policy) in [
            server.clone().always_ask_tool("inspect")?,
            server.always_deny_tool("inspect")?,
        ]
        .into_iter()
        .enumerate()
        {
            let seen = approvals.clone();
            let launch = options
                .clone()
                .sdk_mcp_server(policy)
                .can_use_tool(move |request| {
                    assert_eq!(request.tool_name, "mcp__probe__inspect");
                    seen.fetch_add(1, Ordering::SeqCst);
                    async { PermissionDecision::deny("fixture") }
                });
            let mut stream = query("probe", launch.build()).await?;
            let mut finished = false;
            while let Some(item) = stream.next().await {
                if let Message::Result(result) = item? {
                    finished = result.result.as_deref() == Some("finished");
                }
            }
            assert!(finished);
            assert_eq!(calls.load(Ordering::SeqCst), 0, "policy {i}");
            assert_eq!(approvals.load(Ordering::SeqCst), 1, "policy {i}");
        }
        Ok(())
    };
    run_fixture(model, verify).await
}
