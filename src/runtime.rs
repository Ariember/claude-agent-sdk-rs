//! Additional controls for a live CLI session.

use std::{collections::BTreeMap, sync::Arc};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::{
    ClaudeClient, ControlError, Error, McpServer, Result, control::Request, error::deadline,
    options::Handlers,
};

/// A dynamic server. Commands run with the CLI's permissions. Only use trusted
/// configurations. Headers, URLs, arguments and environment may contain secrets.
#[derive(Clone)]
pub enum McpServerConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    Sse {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// Add a new in-process server. The map key must match the server name.
    Sdk(McpServer),
    /// Retain an in-process server registered earlier, including a raw handler.
    ExistingSdk,
}

impl McpServerConfig {
    pub(crate) fn prepare(self, name: &str, handlers: &mut Handlers) -> Result<Value> {
        if name.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server name cannot be empty"));
        }
        if handlers.servers.contains_key(name) && !matches!(self, Self::ExistingSdk) {
            return Err(Error::InvalidOption(
                "remove the existing SDK server before replacing it",
            ));
        }
        let config = match self {
            Self::Stdio { command, args, env } => {
                if command.trim().is_empty() {
                    return Err(Error::InvalidOption("MCP command cannot be empty"));
                }
                json!({"type":"stdio","command":command,"args":args,"env":env})
            }
            Self::Http {
                ref url,
                ref headers,
            }
            | Self::Sse {
                ref url,
                ref headers,
            } => {
                if url.trim().is_empty() {
                    return Err(Error::InvalidOption("MCP URL cannot be empty"));
                }
                let kind = if matches!(self, Self::Http { .. }) {
                    "http"
                } else {
                    "sse"
                };
                json!({"type":kind,"url":url,"headers":headers})
            }
            Self::Sdk(server) => {
                if name != server.name() {
                    return Err(Error::InvalidOption("SDK server name differs from map key"));
                }
                handlers.servers.insert(name.into(), server.into_callback());
                json!({"type":"sdk","name":name})
            }
            Self::ExistingSdk => {
                if !handlers.servers.contains_key(name) {
                    return Err(Error::InvalidOption("unregistered SDK server"));
                }
                json!({"type":"sdk","name":name})
            }
        };
        Ok(config)
    }
}

/// CLI-reported MCP connection. Extra fields such as config or tool metadata
/// may contain private data and are intentionally excluded from Debug.
#[derive(Clone, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub status: String,
    pub source: Option<String>,
    pub error: Option<ControlError>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for McpServerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerStatus")
            .field("name", &self.name)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// A successful control exchange can include individual server failures.
#[derive(Clone, Debug, Deserialize)]
#[must_use = "check errors for servers the CLI refused to add"]
pub struct McpSetServersResult {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub errors: BTreeMap<String, ControlError>,
}

/// Preview or outcome of restoring a file checkpoint. The CLI can omit counts.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindFilesResult {
    pub can_rewind: bool,
    pub error: Option<ControlError>,
    pub files_changed: Option<Vec<String>>,
    pub insertions: Option<u64>,
    pub deletions: Option<u64>,
}

// The CLI can dispatch initialize before acknowledging the change. Publish new
// handlers first and restore the previous registry on rejection or cancellation.
struct PendingRoutes<'a> {
    sender: &'a watch::Sender<Arc<Handlers>>,
    previous: Option<Arc<Handlers>>,
}

impl Drop for PendingRoutes<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            self.sender.send_replace(previous);
        }
    }
}

impl ClaudeClient {
    /// Query connections, including SDK tools, without consuming the inbox.
    pub async fn get_mcp_status(&self) -> Result<Vec<McpServerStatus>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Status {
            mcp_servers: Vec<McpServerStatus>,
        }
        let reply = self.control().request(Request::McpStatus).await?;
        serde_json::from_value::<Status>(reply)
            .map(|status| status.mcp_servers)
            .map_err(|_| Error::Protocol("invalid mcp_status response"))
    }

    /// Replace the dynamic set, including in-process SDK servers. Omitted
    /// servers are disconnected. Inspect the returned per-server errors.
    pub async fn set_mcp_servers(
        &self,
        servers: BTreeMap<String, McpServerConfig>,
    ) -> Result<McpSetServersResult> {
        let control = self.control();
        deadline("mcp_set_servers", control.timeout, async {
            let _update = control.mcp_update.lock().await;
            let mut handlers = control.handlers.borrow().as_ref().clone();
            let mut configs = BTreeMap::new();
            for (name, server) in servers {
                let config = server.prepare(&name, &mut handlers)?;
                configs.insert(name, config);
            }
            let mut routes = PendingRoutes {
                sender: &control.handlers,
                previous: Some(control.handlers.send_replace(Arc::new(handlers))),
            };
            let reply = control
                .request(Request::McpSetServers { servers: configs })
                .await?;
            let result: McpSetServersResult = serde_json::from_value(reply)
                .map_err(|_| Error::Protocol("invalid mcp_set_servers response"))?;
            let previous = routes.previous.take().expect("pending MCP update");
            control.handlers.send_modify(|current| {
                let active = &mut Arc::make_mut(current).servers;
                for name in result.errors.keys() {
                    if !previous.servers.contains_key(name) {
                        active.remove(name);
                    }
                }
                for name in &result.removed {
                    active.remove(name);
                }
            });
            Ok(result)
        })
        .await
    }

    /// Ask the CLI to reconnect a named server.
    pub async fn reconnect_mcp_server(&self, server_name: &str) -> Result<()> {
        if server_name.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server name cannot be empty"));
        }
        self.control()
            .request(Request::McpReconnect { server_name })
            .await?;
        Ok(())
    }

    /// Enable or disable a server without replacing its configuration.
    pub async fn toggle_mcp_server(&self, server_name: &str, enabled: bool) -> Result<()> {
        if server_name.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server name cannot be empty"));
        }
        self.control()
            .request(Request::McpToggle {
                server_name,
                enabled,
            })
            .await?;
        Ok(())
    }

    /// Ask the CLI to stop a background task. Acknowledgment does not imply
    /// that the task was still running. Observe task notifications for status.
    pub async fn stop_task(&self, task_id: &str) -> Result<()> {
        if task_id.trim().is_empty() {
            return Err(Error::InvalidOption("task ID cannot be empty"));
        }
        self.control()
            .request(Request::StopTask { task_id })
            .await?;
        Ok(())
    }

    /// Preview file changes without restoring them. Check `can_rewind` first.
    pub async fn preview_rewind_files(&self, user_message_id: &str) -> Result<RewindFilesResult> {
        self.rewind(user_message_id, true).await
    }

    /// Restore tracked files to the specified user prompt. This can overwrite
    /// later manual changes. Conversation history is unaffected.
    pub async fn rewind_files(&self, user_message_id: &str) -> Result<RewindFilesResult> {
        self.rewind(user_message_id, false).await
    }

    async fn rewind(&self, user_message_id: &str, dry_run: bool) -> Result<RewindFilesResult> {
        if user_message_id.trim().is_empty() {
            return Err(Error::InvalidOption("checkpoint ID cannot be empty"));
        }
        let reply = self
            .control()
            .request(Request::RewindFiles {
                user_message_id,
                dry_run,
            })
            .await?;
        let result: RewindFilesResult = serde_json::from_value(reply)
            .map_err(|_| Error::Protocol("invalid rewind_files response"))?;
        if !dry_run && (!result.can_rewind || result.error.is_some()) {
            return Err(Error::ControlRejected {
                operation: "rewind_files",
                detail: result
                    .error
                    .unwrap_or_else(|| ControlError("cannot rewind files".into())),
            });
        }
        Ok(result)
    }

    /// Get the CLI's context window breakdown. Can include private metadata.
    pub async fn get_context_usage(&self) -> Result<Value> {
        let reply = self.control().request(Request::GetContextUsage).await?;
        if !reply.is_object() {
            return Err(Error::Protocol("invalid get_context_usage response"));
        }
        Ok(reply)
    }

    /// Override the thinking token budget for later turns. None restores the
    /// initial CLI setting and zero disables thinking on supporting models.
    pub async fn set_max_thinking_tokens(&self, max_thinking_tokens: Option<u32>) -> Result<()> {
        self.control()
            .request(Request::SetMaxThinkingTokens {
                max_thinking_tokens,
            })
            .await?;
        Ok(())
    }
}

/// Per-server overrides can only narrow a permissive session policy.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpPermissionMode {
    Default,
    Auto,
}

impl ClaudeClient {
    /// Effective settings, sources and applied overrides. May contain secrets.
    pub async fn get_settings(&self) -> Result<Value> {
        let reply = self.control().request(Request::GetSettings).await?;
        if !reply["effective"].is_object() {
            return Err(Error::Protocol("invalid get_settings response"));
        }
        Ok(reply)
    }

    /// Update in-memory flag settings. Does not write settings files.
    pub async fn apply_flag_settings(&self, settings: Value) -> Result<()> {
        if !settings.is_object() {
            return Err(Error::InvalidOption("expected a settings object"));
        }
        self.control()
            .request(Request::ApplyFlagSettings {
                settings: &settings,
            })
            .await?;
        Ok(())
    }

    /// Override one server, or clear with None. A successful registration
    /// for a server not yet known to the CLI may include a warning.
    pub async fn set_mcp_permission_mode_override(
        &self,
        server_name: &str,
        mode: Option<McpPermissionMode>,
    ) -> Result<Option<ControlError>> {
        if server_name.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server name cannot be empty"));
        }
        let reply = self
            .control()
            .request(Request::SetMcpPermissionModeOverride { server_name, mode })
            .await?;
        match reply.get("warning") {
            None | Some(Value::Null) if reply.is_null() || reply.is_object() => Ok(None),
            Some(Value::String(warning)) => Ok(Some(ControlError(warning.clone()))),
            _ => Err(Error::Protocol("invalid MCP permission override response")),
        }
    }

    /// Return the latest task snapshot observed on this connection without
    /// consuming messages or changing foreground execution.
    pub fn list_background_tasks(&self) -> Vec<crate::BackgroundTask> {
        self.control().tasks.borrow().clone()
    }

    /// Move a foreground tool call (or all eligible calls) into the background.
    /// An unscoped acknowledgment from the CLI carries no per-tool outcome.
    pub async fn background_tasks(&self, tool_use_id: Option<&str>) -> Result<bool> {
        if tool_use_id.is_some_and(|id| id.trim().is_empty()) {
            return Err(Error::InvalidOption("tool use ID cannot be empty"));
        }
        let reply = self
            .control()
            .request(Request::BackgroundTasks { tool_use_id })
            .await?;
        match reply.get("backgrounded") {
            Some(Value::Bool(backgrounded)) => Ok(*backgrounded),
            None if tool_use_id.is_none() && (reply.is_null() || reply.is_object()) => Ok(true),
            _ => Err(Error::Protocol("invalid background_tasks response")),
        }
    }
}
