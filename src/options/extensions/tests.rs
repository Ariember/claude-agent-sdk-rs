use super::*;
use crate::{
    AgentMcpServer, AgentMemory, Effort, HookEvent, HookOutput, PermissionMode,
    SandboxFilesystemConfig, SandboxNetworkConfig,
};
use serde_json::json;
use std::time::Duration;

fn args(builder: ClaudeOptionsBuilder) -> Vec<String> {
    let options = builder.build();
    options.validate().unwrap();
    options.args()
}

fn invalid(builder: ClaudeOptionsBuilder) {
    let err = builder.build().validate().unwrap_err();
    assert!(matches!(err, Error::InvalidOption(_)));
    assert!(!format!("{err:?} {err}").contains("private"));
}

#[test]
fn settings_keep_existing_rules_and_do_not_mutate_builder_clones() {
    let base = ClaudeOptions::builder().settings(json!({
        "language":"chinese",
        "sandbox":{
            "network":{"allowedDomains":["a.example"], "allowLocalBinding":false},
            "filesystem":{"denyRead":["a"]}, "excludedCommands":["one"],
            "ripgrep":{"command":"old","args":["-x"]}
        }
    }));
    let configured = base.clone().sandbox(SandboxSettings {
        network: Some(SandboxNetworkConfig {
            allowed_domains: Some(vec!["b.example".into(), "a.example".into()]),
            http_proxy_port: Some(9876),
            ..Default::default()
        }),
        filesystem: Some(SandboxFilesystemConfig {
            deny_read: Some(vec!["b".into()]),
            ..Default::default()
        }),
        allow_unsandboxed_commands: Some(false),
        ripgrep: Some(crate::SandboxRipgrep {
            command: "rg".into(),
            args: vec![],
        }),
        ..SandboxSettings::enabled()
    });
    let expected = json!({
        "language":"chinese", "sandbox":{
            "enabled":true, "failIfUnavailable":true, "autoAllowBashIfSandboxed":false,
            "allowUnsandboxedCommands":false,
            "network":{"allowedDomains":["b.example","a.example"],"allowLocalBinding":false,"httpProxyPort":9876},
            "filesystem":{"denyRead":["a","b"]},"excludedCommands":["one"],"ripgrep":{"command":"rg"}
        }
    });
    let flags = args(configured);
    assert!(flags.contains(&format!("--settings={expected}")));
    assert!(!args(base).iter().any(|arg| arg.contains("b.example")));
}

#[test]
fn exact_skills_and_plugin_paths_are_separate_from_flags() {
    let named = ClaudeOptions::builder()
        .skills(["report", "p:plan", "report"])
        .allowed_tools(["Read", "Skill(report)"])
        .plugin_dir("plugin one")
        .plugin_dir("--option-like.zip")
        .add_dir("a b")
        .session_name("--label");
    let flags = args(named.clone());
    for arg in [
        "--allowedTools=Read,Skill(report),Skill(p:plan)",
        "--setting-sources=user,project",
        "--plugin-dir=plugin one",
        "--plugin-dir=--option-like.zip",
        "--add-dir=a b",
        "--name=--label",
    ] {
        assert!(flags.iter().any(|s| s == arg));
    }
    let explicit = args(named.setting_sources([]));
    assert!(explicit.contains(&"--setting-sources=".into()));
    assert!(!explicit.iter().any(|arg| arg.contains("user,project")));
    let all = args(
        ClaudeOptions::builder()
            .all_skills()
            .setting_sources([SettingSource::Local]),
    );
    assert!(all.contains(&"--allowedTools=Skill".into()));
    assert!(all.contains(&"--setting-sources=local".into()));
}

#[test]
fn budgets_fallback_models_and_betas_follow_cli_format() {
    let flags = args(
        ClaudeOptions::builder()
            .fallback_model("sonnet,haiku")
            .betas(["context-1m-2025-08-07", "test-beta"])
            .task_budget(12000)
            .max_budget_usd(0.5),
    );
    for arg in [
        "--fallback-model=sonnet,haiku",
        "--betas=context-1m-2025-08-07,test-beta",
        "--task-budget=12000",
        "--max-budget-usd=0.5",
    ] {
        assert!(flags.iter().any(|s| s == arg));
    }
}

#[test]
fn sdk_agents_are_sent_over_stdin_in_camel_case() {
    let agent = AgentDefinition {
        model: Some("inherit".into()),
        tools: Some(vec![]),
        disallowed_tools: Some(vec!["Write".into()]),
        memory: Some(AgentMemory::Project),
        skills: Some(vec!["p:plan".into()]),
        initial_prompt: Some("begin".into()),
        max_turns: Some(3),
        background: Some(false),
        effort: Some(Effort::Medium),
        permission_mode: Some(PermissionMode::Plan),
        mcp_servers: Some(vec![AgentMcpServer::Named("test".into())]),
        ..AgentDefinition::new("summary", "private prompt")
    };
    let opts = ClaudeOptions::builder()
        .agents([("review", agent)])
        .agent("review")
        .forward_subagent_text(true)
        .build();
    opts.validate().unwrap();
    let flags = opts.args();
    assert!(!flags.iter().any(|s| s.contains("private")));
    assert!(flags.contains(&"--agent=review".into()));
    assert!(flags.contains(&"--forward-subagent-text".into()));
    assert_eq!(
        json!(opts.extensions.agents),
        json!({"review":{
            "description":"summary", "prompt":"private prompt","model":"inherit",
            "tools":[], "disallowedTools":["Write"],"skills":["p:plan"],"memory":"project",
            "mcpServers":["test"],"initialPrompt":"begin","maxTurns":3,"background":false,
            "effort":"medium","permissionMode":"plan"
        }})
    );
}

#[test]
fn invalid_grants_settings_agents_and_deadlines_are_rejected_before_spawn() {
    let b = ClaudeOptions::builder().env_clear();
    for bad in [
        "*",
        "p:*",
        "/abc",
        "private),Bash(*",
        "a,b",
        "a\r",
        "a\\b",
        " ",
    ] {
        invalid(b.clone().skills([bad]));
    }
    invalid(b.clone().plugin_dir(""));
    invalid(b.clone().add_dir("private\0"));
    invalid(b.clone().settings(json!([])));
    invalid(
        b.clone()
            .settings(json!({"sandbox":{"network":{"allowedDomains":"private"}}})),
    );
    invalid(
        b.clone()
            .settings(json!({"sandbox":{"network":{"httpProxyPort":0}}})),
    );
    invalid(
        b.clone()
            .settings(json!({"sandbox":true}))
            .sandbox(SandboxSettings::enabled()),
    );
    invalid(b.clone().betas(["private\nvalue"]));
    invalid(b.clone().betas(["a,b"]));
    invalid(b.clone().task_budget(0));
    invalid(b.clone().task_budget(u64::MAX));
    invalid(b.clone().fallback_model("private,"));
    invalid(b.clone().agent(" "));
    invalid(
        b.clone()
            .define_agent("a", AgentDefinition::new("", "private")),
    );
    invalid(b.clone().define_agent(
        "a",
        AgentDefinition {
            max_turns: Some(0),
            ..AgentDefinition::new("ok", "private")
        },
    ));
    invalid(b.clone().session_name(""));
    for duration in [Duration::ZERO, Duration::MAX] {
        invalid(b.clone().callback_timeout(duration));
        invalid(b.clone().message_backpressure(duration));
        invalid(
            b.clone()
                .hook_with_timeout(HookEvent::Stop, None, duration, |_| async {
                    HookOutput::default()
                }),
        );
    }
}

#[test]
fn settings_paths_remain_paths_and_cannot_hide_inline_policy() {
    let builder = ClaudeOptions::builder()
        .settings_file("project configs/settings.json")
        .settings_delivery(crate::SettingsDelivery::Initialize);
    let flags = args(builder.clone());
    assert!(flags.contains(&"--settings=project configs/settings.json".into()));
    assert!(!flags.iter().any(|s| s.starts_with("--initialize-fields")));
    invalid(builder.clone().sandbox(SandboxSettings::enabled()));
    invalid(builder.settings(json!({})));
    invalid(ClaudeOptions::builder().settings_file("  {}"));
    invalid(ClaudeOptions::builder().managed_settings(json!([])));
}

#[test]
fn dynamic_sections_require_the_claude_code_preset() {
    let preset = ClaudeOptions::builder().exclude_dynamic_sections(true);
    preset.clone().build().validate().unwrap();
    invalid(preset.clone().minimal_system_prompt());
    invalid(preset.system_prompt("custom"));
}
