//! Verify the update target on the wire and rejection of malformed grants.
use claude_agent_sdk::{
    ClaudeOptions, PermissionBehavior, PermissionDecision, PermissionDecisionClassification,
    PermissionMode, PermissionPrompts, PermissionRuleValue, PermissionUpdate,
    PermissionUpdateDestination, query,
};
use futures_util::TryStreamExt;

#[tokio::test]
async fn unattended_prompts_deny_without_calling_host() -> Result<(), Box<dyn std::error::Error>> {
    let opts = ClaudeOptions::builder()
        .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
        .env("MOCK_EDGE", "permissions-unattended")
        .permission_mode(PermissionMode::Auto)
        .permission_prompts(PermissionPrompts::None)
        .can_use_tool(|_| async { panic!("unattended callback") })
        .tool_aliases([("Read", "mcp__demo__read")])
        .build();
    let messages = query("probe", opts).await?.try_collect::<Vec<_>>().await?;
    assert_eq!(messages[0].text(), Some("denied"));
    Ok(())
}

#[tokio::test]
async fn permissions_are_persisted_by_the_cli_only() -> Result<(), Box<dyn std::error::Error>> {
    let workspace = tempfile::tempdir()?;
    let opts = ClaudeOptions::builder()
        .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
        .cwd(workspace.path())
        .env("CLAUDE_CONFIG_DIR", workspace.path())
        .env("MOCK_EDGE", "permissions-update")
        .can_use_tool(|req| async move {
            let rules = (req.tool_use_id.as_deref() == Some("persist"))
                .then(|| PermissionRuleValue::with_content("Read", "README.md"));
            PermissionDecision::allow_with_permissions([PermissionUpdate::add_rules(
                rules,
                PermissionBehavior::Allow,
                PermissionUpdateDestination::LocalSettings,
            )])
            .with_classification(PermissionDecisionClassification::UserPermanent)
        })
        .build();
    let messages = query("ok", opts).await?.try_collect::<Vec<_>>().await?;
    assert_eq!(messages[0].text(), Some("permissions-ok"));
    assert_eq!(std::fs::read_dir(workspace.path())?.count(), 0);
    Ok(())
}
