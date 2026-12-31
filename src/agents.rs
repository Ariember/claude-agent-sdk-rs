//! CLI-managed subagents and bounded parallel runs with independent sessions.

use std::{collections::BTreeMap, sync::Arc};

use futures_util::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ClaudeOptions, Effort, Error, Message, PermissionMode, Result, UserContent, query};

/// Persistent memory scope of a CLI agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMemory {
    User,
    Project,
    Local,
}

/// A reference to a configured MCP server, or one named inline server.
/// Inline settings can contain private data and are sent over stdin.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentMcpServer {
    Named(String),
    Inline(BTreeMap<String, Value>),
}

/// A custom agent definition sent in the initialize request. Omitted tool
/// lists inherit the CLI defaults, while an empty list requests no tools.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentDefinition {
    pub description: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disallowed_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<AgentMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<AgentMcpServer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    /// Lower the inherited subagent compaction threshold, in tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_window: Option<u64>,
    /// Omit user and project instructions, leaving managed policy in force.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omit_claude_md: Option<bool>,
    /// Comma-separated names of up to four background observers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observer_message: Option<String>,
    #[serde(
        rename = "criticalSystemReminder_EXPERIMENTAL",
        skip_serializing_if = "Option::is_none"
    )]
    pub critical_system_reminder_experimental: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
}

impl AgentDefinition {
    pub fn new(description: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            description: description.into(),
            prompt: prompt.into(),
            ..Self::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.description.trim().is_empty() || self.prompt.trim().is_empty() {
            return Err(Error::InvalidOption(
                "agents require a description and prompt",
            ));
        }
        if self.max_turns == Some(0) {
            return Err(Error::InvalidOption("agent max_turns must be positive"));
        }
        if self
            .auto_compact_window
            .is_some_and(|v| !(1..=9_007_199_254_740_991).contains(&v))
        {
            return Err(Error::InvalidOption("invalid agent compaction window"));
        }
        if matches!(self.effort, Some(Effort::Numeric(n)) if n.unsigned_abs() > 9_007_199_254_740_991)
        {
            return Err(Error::InvalidOption(
                "agent effort exceeds safe integer range",
            ));
        }
        if let Some(names) = &self.observer {
            for (index, name) in names.split(',').enumerate() {
                if index >= 4 {
                    return Err(Error::InvalidOption(
                        "at most four agent observers are supported",
                    ));
                }
                crate::options::validate_agent_name(name.trim())?;
            }
        }
        if self.model.as_ref().is_some_and(|m| m.trim().is_empty())
            || self
                .tools
                .iter()
                .chain(&self.disallowed_tools)
                .flatten()
                .any(|s| s.trim().is_empty())
        {
            return Err(Error::InvalidOption(
                "agent model and tool names cannot be empty",
            ));
        }
        for name in self.skills.iter().flatten() {
            crate::options::validate_skill(name)?;
        }
        for server in self.mcp_servers.iter().flatten() {
            match server {
                AgentMcpServer::Named(name) if !name.trim().is_empty() => {}
                AgentMcpServer::Inline(servers)
                    if servers.len() == 1
                        && servers
                            .iter()
                            .all(|(k, v)| !k.trim().is_empty() && v.is_object()) => {}
                _ => return Err(Error::InvalidOption("invalid agent MCP server")),
            }
        }
        Ok(())
    }
}

/// One independent invocation of a named agent. Repeated names are allowed.
pub struct AgentTask {
    pub agent: String,
    pub prompt: UserContent,
}

impl AgentTask {
    pub fn new(agent: impl Into<String>, prompt: impl Into<UserContent>) -> Self {
        Self {
            agent: agent.into(),
            prompt: prompt.into(),
        }
    }
}

/// A frame or terminal SDK error associated with the zero-based input index.
/// A CLI-reported failed turn is still a Message::Result.
pub struct AgentMessage {
    pub index: usize,
    pub agent: Arc<str>,
    pub message: Result<Message>,
}

/// Run one query per task with at most `concurrency` live CLI processes.
/// Messages from separate tasks interleave. Within a task they stay ordered.
/// A task's failure does not cancel siblings. Dropping the stream releases all
/// active clients and never starts queued tasks. Budgets are per process.
pub fn run_agents(
    tasks: impl IntoIterator<Item = AgentTask>,
    options: ClaudeOptions,
    concurrency: usize,
) -> Result<BoxStream<'static, AgentMessage>> {
    if concurrency == 0 {
        return Err(Error::InvalidOption("agent concurrency must be positive"));
    }
    options.validate_parallel_run()?;
    let tasks: Vec<_> = tasks.into_iter().collect();
    for task in &tasks {
        crate::options::validate_agent_name(&task.agent)?;
    }
    let streams = stream::iter(tasks).enumerate().map(move |(index, task)| {
        let mut options = options.clone();
        options.extensions.agent = Some(task.agent.clone());
        let agent = Arc::<str>::from(task.agent);
        stream::once(query(task.prompt, options))
            .try_flatten()
            .map(move |message| AgentMessage {
                index,
                agent: agent.clone(),
                message,
            })
            .boxed()
    });
    Ok(streams.flatten_unordered(concurrency).boxed())
}
