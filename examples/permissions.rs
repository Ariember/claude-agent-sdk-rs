//! Only offer Read. Limit the demo to the first ten lines of this crate's README.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use claude_agent_sdk::{ClaudeOptions, HookEvent, HookOutput, Message, PermissionDecision, query};
use futures_util::StreamExt;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let readme = root.join("README.md");
    let input = json!({"file_path": readme, "limit": 10});
    let bounded = input.clone();
    let options = ClaudeOptions::builder()
        .cwd(root)
        .tools(["Read"])
        .strict_mcp_config(true)
        .no_session_persistence(true)
        .idle_timeout(Duration::from_secs(120))
        // A tool may already be permitted by CLI rules. Check the path before every Read.
        .hook(HookEvent::PreToolUse, Some("Read"), move |request| {
            let input = bounded.clone();
            let path = request.tool_input().and_then(|v| v["file_path"].as_str());
            let allowed = path.is_some_and(|path| {
                Path::new(path) == readme || Path::new(path) == Path::new("README.md")
            });
            async move {
                if allowed {
                    HookOutput::ask("Confirm the bounded read").with_updated_input(input)
                } else {
                    HookOutput::deny("Only this crate's README.md is available")
                }
            }
        })
        // Only prompts forwarded by the CLI reach this callback.
        .can_use_tool(move |request| {
            let input = input.clone();
            async move {
                if request.tool_name == "Read" {
                    PermissionDecision::allow_with_input(input)
                } else {
                    PermissionDecision::deny("This example permits only Read")
                }
            }
        })
        .build();
    let mut stream = query(
        "请用 Read 查看 README.md 的前十行，然后用一句话概括。",
        options,
    )
    .await?;
    while let Some(item) = stream.next().await {
        if let Message::Result(result) = item? {
            if result.is_error {
                return Err("Claude reported an unsuccessful turn".into());
            }
            println!("{}", result.result.ok_or("expected a summary")?);
        }
    }
    Ok(())
}
