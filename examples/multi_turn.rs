//! Keep the same child process and conversation for two prompts.

use std::time::Duration;

use claude_agent_sdk::{ClaudeClient, ClaudeOptions, Message};
use futures_util::StreamExt;

type ExampleResult = Result<(), Box<dyn std::error::Error>>;

async fn conversation(client: &ClaudeClient) -> ExampleResult {
    for prompt in ["请记住代号「蓝鲸」，只回答收到。", "刚才的代号是什么？"]
    {
        client.send_message(prompt).await?;
        let mut turn = client.receive_response();
        while let Some(item) = turn.next().await {
            if let Message::Result(result) = item? {
                if result.is_error {
                    return Err("Claude reported an unsuccessful turn".into());
                }
                println!("{}", result.result.ok_or("expected a text result")?);
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExampleResult {
    let options = ClaudeOptions::builder()
        .tools(Vec::<String>::new())
        .strict_mcp_config(true)
        .no_session_persistence(true)
        .idle_timeout(Duration::from_secs(120))
        .build();
    let client = ClaudeClient::connect(options).await?;
    let result = conversation(&client).await;
    let closed = client.close().await;
    result?;
    closed?;
    Ok(())
}
