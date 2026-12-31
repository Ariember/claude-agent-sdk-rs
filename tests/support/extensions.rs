use super::*;
use claude_agent_sdk::{AgentDefinition, SandboxSettings, SettingSource};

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
