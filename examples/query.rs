//! Print incremental text once, falling back to the final result if no deltas arrive.

use std::{
    io::{self, Write},
    time::Duration,
};

use claude_agent_sdk::{ClaudeOptions, Message, query};
use futures_util::StreamExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let prompt = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "用一句话介绍 Rust 的所有权。".into());
    let options = ClaudeOptions::builder()
        .tools(Vec::<String>::new())
        .strict_mcp_config(true)
        .no_session_persistence(true)
        .include_partial_messages(true)
        .idle_timeout(Duration::from_secs(120))
        .build();
    let mut messages = query(prompt, options).await?;
    let mut printed = false;
    let mut failed = false;
    while let Some(item) = messages.next().await {
        match item? {
            Message::StreamEvent(event) => {
                if let Some(text) = event.text_delta() {
                    print!("{text}");
                    io::stdout().flush()?;
                    printed = true;
                }
            }
            Message::Result(result) => {
                failed = result.is_error;
                if !printed
                    && !failed
                    && let Some(text) = result.result
                {
                    print!("{text}");
                }
                println!();
            }
            _ => {}
        }
    }
    if failed {
        return Err("Claude reported an unsuccessful turn".into());
    }
    Ok(())
}
