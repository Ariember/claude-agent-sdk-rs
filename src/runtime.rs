//! Additional controls for a live CLI session.

mod context;
pub use context::*;

use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::{
    ClaudeClient, ControlError, Error, McpServer, McpServerToolPolicy, Result, SlashCommand,
    control::Request, error::deadline, options::Handlers,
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
    /// Re-sends any per-tool permission policies currently registered for it.
    ExistingSdk,
    /// CLI-side options for stdio, HTTP and SSE tools.
    ExternalOptions {
        server: Box<McpServerConfig>,
        timeout: Option<Duration>,
        always_load: Option<bool>,
    },
    /// Apply or replace per-tool permission policies on an `Http`, `Sse`, `Sdk`,
    /// or `ExistingSdk` server configuration.
    WithToolPolicies {
        server: Box<McpServerConfig>,
        tools: Vec<McpServerToolPolicy>,
    },
}

impl McpServerConfig {
    /// Set an external server's per-call wall time. The CLI ignores values
    /// below one second, so reject those instead of silently losing the limit.
    pub fn with_timeout(self, timeout: Duration) -> Self {
        Self::ExternalOptions {
            server: Box::new(self),
            timeout: Some(timeout),
            always_load: None,
        }
    }

    /// Include tools in the initial prompt (true) or defer them to tool search (false).
    pub fn with_always_load(self, enabled: bool) -> Self {
        Self::ExternalOptions {
            server: Box::new(self),
            timeout: None,
            always_load: Some(enabled),
        }
    }

    /// Attaches or replaces per-tool permission policies on an `Http`, `Sse`,
    /// `Sdk`, or `ExistingSdk` server configuration.
    ///
    /// On `ExistingSdk`, passing an empty iterator clears any previously
    /// registered per-tool policies during `set_mcp_servers`.
    pub fn with_tool_policies(self, tools: impl IntoIterator<Item = McpServerToolPolicy>) -> Self {
        let server = match self {
            Self::WithToolPolicies { server, .. } => server,
            other => Box::new(other),
        };
        Self::WithToolPolicies {
            server,
            tools: tools.into_iter().collect(),
        }
    }

    pub(crate) fn is_sdk(&self) -> bool {
        match self {
            Self::Sdk(_) | Self::ExistingSdk => true,
            Self::WithToolPolicies { server, .. } | Self::ExternalOptions { server, .. } => {
                server.is_sdk()
            }
            Self::Stdio { .. } | Self::Http { .. } | Self::Sse { .. } => false,
        }
    }

    pub(crate) fn prepare(self, name: &str, handlers: &mut Handlers) -> Result<Value> {
        self.prepare_with_policies(name, handlers, None)
    }

    fn prepare_with_policies(
        self,
        name: &str,
        handlers: &mut Handlers,
        policy_override: Option<Vec<McpServerToolPolicy>>,
    ) -> Result<Value> {
        if name.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server name cannot be empty"));
        }
        if let Self::ExternalOptions {
            server,
            timeout,
            always_load,
        } = self
        {
            if server.is_sdk() {
                return Err(Error::InvalidOption(
                    "external MCP options require stdio, HTTP or SSE",
                ));
            }
            let mut config = server.prepare_with_policies(name, handlers, policy_override)?;
            if let Some(limit) = timeout {
                if !(1000..=i32::MAX as u128).contains(&limit.as_millis())
                    || !limit.subsec_nanos().is_multiple_of(1_000_000)
                {
                    return Err(Error::InvalidOption(
                        "MCP timeout must be 1000..=2147483647 whole milliseconds",
                    ));
                }
                config["timeout"] = Value::from(limit.as_millis() as u64);
            }
            if let Some(always) = always_load {
                config["alwaysLoad"] = Value::Bool(always);
            }
            return Ok(config);
        }
        if let Self::WithToolPolicies { server, tools } = self {
            return server.prepare_with_policies(
                name,
                handlers,
                Some(policy_override.unwrap_or(tools)),
            );
        }
        if handlers.servers.contains_key(name) && !matches!(self, Self::ExistingSdk) {
            return Err(Error::InvalidOption(
                "remove the existing SDK server before replacing it",
            ));
        }
        let config = match self {
            Self::Stdio { command, args, env } => {
                if policy_override.is_some() {
                    return Err(Error::InvalidOption(
                        "stdio MCP servers do not support per-tool permission policies",
                    ));
                }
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
                let mut config = json!({"type":kind,"url":url,"headers":headers});
                if let Some(tools) = policy_override {
                    for policy in &tools {
                        policy.validate(false)?;
                    }
                    if !tools.is_empty() {
                        config["tools"] = serde_json::to_value(&tools)?;
                    }
                }
                config
            }
            Self::Sdk(server) => {
                if name != server.name() {
                    return Err(Error::InvalidOption("SDK server name differs from map key"));
                }
                let tools = match policy_override {
                    Some(override_tools) => {
                        for policy in &override_tools {
                            policy.validate(true)?;
                        }
                        override_tools
                    }
                    None => server.tool_policies().to_vec(),
                };
                handlers.servers.insert(name.into(), server.into_callback());
                let mut config = json!({"type":"sdk","name":name});
                if tools.is_empty() {
                    handlers.server_tools.remove(name);
                } else {
                    config["tools"] = serde_json::to_value(&tools)?;
                    handlers.server_tools.insert(name.into(), tools);
                }
                config
            }
            Self::ExistingSdk => {
                if !handlers.servers.contains_key(name) {
                    return Err(Error::InvalidOption("unregistered SDK server"));
                }
                let mut config = json!({"type":"sdk","name":name});
                match policy_override {
                    Some(tools) => {
                        for policy in &tools {
                            policy.validate(true)?;
                        }
                        // Always send `tools` on an explicit override (including `[]`)
                        // so the CLI replaces/clears any previously stored per-tool rules.
                        config["tools"] = serde_json::to_value(&tools)?;
                        if tools.is_empty() {
                            handlers.server_tools.remove(name);
                        } else {
                            handlers.server_tools.insert(name.into(), tools);
                        }
                    }
                    None => {
                        if let Some(tools) = handlers.server_tools.get(name)
                            && !tools.is_empty()
                        {
                            config["tools"] = serde_json::to_value(tools)?;
                        }
                    }
                }
                config
            }
            Self::WithToolPolicies { .. } | Self::ExternalOptions { .. } => {
                unreachable!("handled above")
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
                let active = Arc::make_mut(current);
                for name in result.errors.keys() {
                    if !previous.servers.contains_key(name) {
                        active.servers.remove(name);
                        active.server_tools.remove(name);
                    } else if let Some(prev_tools) = previous.server_tools.get(name) {
                        active.server_tools.insert(name.clone(), prev_tools.clone());
                    } else {
                        active.server_tools.remove(name);
                    }
                }
                for name in &result.removed {
                    active.servers.remove(name);
                    active.server_tools.remove(name);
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
        self.get_context_usage_inner(None).await
    }

    /// Get the CLI's context window breakdown with an explicit detail level.
    /// Can include private metadata.
    pub async fn get_context_usage_with_detail(&self, detail: ContextUsageDetail) -> Result<Value> {
        self.get_context_usage_inner(Some(detail)).await
    }

    async fn get_context_usage_inner(&self, detail: Option<ContextUsageDetail>) -> Result<Value> {
        let reply = self
            .control()
            .request(Request::GetContextUsage { detail })
            .await?;
        if !reply.is_object() {
            return Err(Error::Protocol("invalid get_context_usage response"));
        }
        Ok(reply)
    }

    /// Override the thinking token budget for later turns. None restores the
    /// initial CLI setting and zero disables thinking on supporting models.
    pub async fn set_max_thinking_tokens(&self, max_thinking_tokens: Option<u32>) -> Result<()> {
        self.update_thinking(Some(max_thinking_tokens), None).await
    }

    /// Change only the display override. None restores the CLI default.
    pub async fn set_thinking_display(
        &self,
        display: Option<crate::ThinkingDisplay>,
    ) -> Result<()> {
        self.update_thinking(None, Some(display)).await
    }

    /// Send both overrides. The CLI can apply the budget even if it rejects
    /// the display mode. A null override restores that setting's default.
    pub async fn set_max_thinking_tokens_with_display(
        &self,
        tokens: Option<u32>,
        display: Option<crate::ThinkingDisplay>,
    ) -> Result<()> {
        self.update_thinking(Some(tokens), Some(display)).await
    }

    async fn update_thinking(
        &self,
        max_thinking_tokens: Option<Option<u32>>,
        thinking_display: Option<Option<crate::ThinkingDisplay>>,
    ) -> Result<()> {
        self.control()
            .request(Request::SetMaxThinkingTokens {
                max_thinking_tokens,
                thinking_display,
            })
            .await?;
        Ok(())
    }
}

/// Per-server overrides can only narrow a permissive session policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpPermissionMode {
    Default,
    Auto,
}

/// Target settings file persisted by [`ClaudeClient::update_settings`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateSettingsSource {
    /// Project-local settings file (`.claude/settings.local.json`).
    LocalSettings,
    /// User settings file (`~/.claude/settings.json`).
    UserSettings,
}

/// Context window breakdown detail level for
/// [`ClaudeClient::get_context_usage_with_detail`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContextUsageDetail {
    /// Estimate from the last response's usage and local counts.
    Summary,
    /// Count each category with the token-count API.
    Full,
}

/// Local plugin entry passed in [`ReloadPluginsOptions::add_plugins`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadPluginConfig {
    pub path: PathBuf,
    pub skip_mcp_discovery: bool,
}

impl ReloadPluginConfig {
    /// Construct a local plugin entry for [`ReloadPluginsOptions`].
    pub fn local(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            skip_mcp_discovery: false,
        }
    }

    /// Skip discovering `.mcp.json` or manifest MCP servers from this plugin.
    pub fn skip_mcp_discovery(mut self, skip: bool) -> Self {
        self.skip_mcp_discovery = skip;
        self
    }

    fn validate(&self) -> Result<()> {
        let Some(path) = self.path.to_str() else {
            return Err(Error::InvalidOption("plugin path must be valid UTF-8"));
        };
        if path.trim().is_empty() || path.contains('\0') {
            return Err(Error::InvalidOption("plugin path cannot be empty"));
        }
        Ok(())
    }
}

impl Serialize for ReloadPluginConfig {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            path: &'a str,
            #[serde(
                rename = "skipMcpDiscovery",
                skip_serializing_if = "std::ops::Not::not"
            )]
            skip_mcp_discovery: bool,
        }

        let path = self
            .path
            .to_str()
            .ok_or_else(|| serde::ser::Error::custom("plugin path must be valid UTF-8"))?;
        Wire {
            kind: "local",
            path,
            skip_mcp_discovery: self.skip_mcp_discovery,
        }
        .serialize(serializer)
    }
}

/// Options for [`ClaudeClient::reload_plugins_with_options`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReloadPluginsOptions {
    pub hold_on_cache_impact: bool,
    pub add_plugins: Vec<ReloadPluginConfig>,
    pub refuse_if_busy: bool,
}

impl ReloadPluginsOptions {
    pub fn hold_on_cache_impact(mut self, hold: bool) -> Self {
        self.hold_on_cache_impact = hold;
        self
    }

    pub fn add_plugin(mut self, plugin: ReloadPluginConfig) -> Self {
        self.add_plugins.push(plugin);
        self
    }

    pub fn add_plugins(mut self, plugins: impl IntoIterator<Item = ReloadPluginConfig>) -> Self {
        self.add_plugins.extend(plugins);
        self
    }

    pub fn refuse_if_busy(mut self, refuse: bool) -> Self {
        self.refuse_if_busy = refuse;
        self
    }
}

/// Available subagent metadata returned by [`ClaudeClient::reload_plugins`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Loaded plugin entry reported by [`ClaudeClient::reload_plugins`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReloadedPlugin {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Tool-list cache impact reported when a plugin reload is held.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginCacheImpact {
    #[serde(default)]
    pub mcp_servers_added: Vec<String>,
    #[serde(default)]
    pub mcp_servers_removed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp_tool_change: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Refreshed session components returned by [`ClaudeClient::reload_plugins`].
#[derive(Clone, Debug, Deserialize)]
pub struct ReloadPluginsResult {
    pub commands: Vec<SlashCommand>,
    pub agents: Vec<AgentInfo>,
    pub plugins: Vec<ReloadedPlugin>,
    #[serde(rename = "mcpServers", alias = "mcp_servers")]
    pub mcp_servers: Vec<McpServerStatus>,
    pub error_count: u64,
    #[serde(default)]
    pub held: Option<bool>,
    #[serde(default)]
    pub cache_impact: Option<PluginCacheImpact>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Refreshed skill commands returned by [`ClaudeClient::reload_skills`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReloadSkillsResult {
    pub skills: Vec<SlashCommand>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Refreshed output style names returned by [`ClaudeClient::reload_output_styles`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReloadOutputStylesResult {
    pub available_output_styles: Vec<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Content encoding requested from [`ClaudeClient::read_file_with_options`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReadFileEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "base64")]
    Base64,
}

/// Options for [`ClaudeClient::read_file_with_options`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadFileOptions {
    pub max_bytes: Option<u64>,
    pub encoding: Option<ReadFileEncoding>,
}

impl ReadFileOptions {
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    pub fn encoding(mut self, encoding: ReadFileEncoding) -> Self {
        self.encoding = Some(encoding);
        self
    }
}

/// File contents returned by [`ClaudeClient::read_file`]. File bytes and extra
/// fields may contain private data and are excluded from Debug.
#[derive(Clone, PartialEq, Deserialize)]
pub struct ReadFileResult {
    pub contents: String,
    #[serde(rename = "absPath", alias = "abs_path")]
    pub abs_path: String,
    #[serde(default)]
    pub truncated: Option<bool>,
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub lossy: Option<bool>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for ReadFileResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadFileResult")
            .field("abs_path", &self.abs_path)
            .field("truncated", &self.truncated)
            .field("encoding", &self.encoding)
            .field("lossy", &self.lossy)
            .finish_non_exhaustive()
    }
}

/// One MCP UI resource content entry returned by [`ClaudeClient::read_mcp_resource`].
/// Untrusted HTML/binary payloads and metadata are excluded from Debug.
#[derive(Clone, PartialEq, Deserialize)]
pub struct McpResourceContent {
    pub uri: String,
    #[serde(rename = "mimeType", alias = "mime_type", default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub blob: Option<String>,
    #[serde(rename = "_meta", default)]
    pub meta: Option<Map<String, Value>>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for McpResourceContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpResourceContent")
            .field("uri", &self.uri)
            .field("mime_type", &self.mime_type)
            .finish_non_exhaustive()
    }
}

/// Response from [`ClaudeClient::read_mcp_resource`]. Extra fields are excluded from Debug.
#[derive(Clone, PartialEq, Deserialize)]
pub struct McpReadResourceResult {
    pub contents: Vec<McpResourceContent>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for McpReadResourceResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpReadResourceResult")
            .field("contents", &self.contents)
            .finish_non_exhaustive()
    }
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

    /// Persist allowlisted settings into a settings file via the CLI's writer and
    /// live-apply them. Unlike [`Self::apply_flag_settings`], this writes to disk
    /// and is refused if the CLI excludes the target setting source.
    pub async fn update_settings(
        &self,
        source: UpdateSettingsSource,
        settings: Value,
    ) -> Result<()> {
        let key = match source {
            UpdateSettingsSource::LocalSettings => "outputStyle",
            UpdateSettingsSource::UserSettings => "effortLevel",
        };
        if !settings
            .as_object()
            .is_some_and(|m| m.len() == 1 && settings[key].is_string())
        {
            return Err(Error::InvalidOption(
                "expected only outputStyle for local settings or effortLevel for user settings, as a string",
            ));
        }
        self.control()
            .request(Request::UpdateSettings {
                source,
                settings: &settings,
            })
            .await?;
        Ok(())
    }

    /// Reload plugins from disk and return the refreshed session components.
    pub async fn reload_plugins(&self) -> Result<ReloadPluginsResult> {
        self.reload_plugins_with_options(ReloadPluginsOptions::default())
            .await
    }

    /// Reload plugins from disk with explicit cache-impact, sideload, or busy controls.
    pub async fn reload_plugins_with_options(
        &self,
        options: ReloadPluginsOptions,
    ) -> Result<ReloadPluginsResult> {
        for plugin in &options.add_plugins {
            plugin.validate()?;
        }
        let reply = self
            .control()
            .request(Request::ReloadPlugins {
                hold_on_cache_impact: options.hold_on_cache_impact,
                add_plugins: &options.add_plugins,
                refuse_if_busy: options.refuse_if_busy,
            })
            .await?;
        serde_json::from_value(reply)
            .map_err(|_| Error::Protocol("invalid reload_plugins response"))
    }

    /// Reload skills from disk and return the refreshed skill commands.
    pub async fn reload_skills(&self) -> Result<ReloadSkillsResult> {
        let reply = self.control().request(Request::ReloadSkills).await?;
        serde_json::from_value(reply).map_err(|_| Error::Protocol("invalid reload_skills response"))
    }

    /// Re-read output-style directories from disk and return refreshed style names.
    pub async fn reload_output_styles(&self) -> Result<ReloadOutputStylesResult> {
        let reply = self.control().request(Request::ReloadOutputStyles).await?;
        serde_json::from_value(reply)
            .map_err(|_| Error::Protocol("invalid reload_output_styles response"))
    }

    /// Read a file from the session filesystem under the CLI's Read permission rules.
    pub async fn read_file(&self, path: &str) -> Result<ReadFileResult> {
        self.read_file_with_options(path, ReadFileOptions::default())
            .await
    }

    /// Read a file from the session filesystem with explicit byte limit or encoding.
    pub async fn read_file_with_options(
        &self,
        path: &str,
        options: ReadFileOptions,
    ) -> Result<ReadFileResult> {
        if path.trim().is_empty() || path.contains('\0') {
            return Err(Error::InvalidOption("file path cannot be empty"));
        }
        let reply = self
            .control()
            .request(Request::ReadFile {
                path,
                max_bytes: options.max_bytes,
                encoding: options.encoding,
            })
            .await?;
        serde_json::from_value(reply).map_err(|_| Error::Protocol("invalid read_file response"))
    }

    /// Seed the CLI's `readFileState` cache with a previously observed file path
    /// and floored millisecond modification time.
    pub async fn seed_read_state(&self, path: &str, mtime: u64) -> Result<()> {
        if path.trim().is_empty() || path.contains('\0') {
            return Err(Error::InvalidOption("file path cannot be empty"));
        }
        self.control()
            .request(Request::SeedReadState { path, mtime })
            .await?;
        Ok(())
    }

    /// Read one MCP Apps (SEP-1865) `ui://` resource from a CLI-managed MCP server.
    /// Returned HTML or binary content is untrusted and should be rendered sandboxed.
    pub async fn read_mcp_resource(
        &self,
        server_name: &str,
        uri: &str,
    ) -> Result<McpReadResourceResult> {
        if server_name.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server name cannot be empty"));
        }
        if uri
            .strip_prefix("ui://")
            .is_none_or(|rest| rest.trim().is_empty())
            || uri.trim() != uri
        {
            return Err(Error::InvalidOption(
                "MCP UI resource URI must use the ui:// scheme",
            ));
        }
        let reply = self
            .control()
            .request(Request::McpReadResource { server_name, uri })
            .await?;
        serde_json::from_value(reply)
            .map_err(|_| Error::Protocol("invalid mcp_read_resource response"))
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

#[cfg(test)]
mod permissions_tests;
#[cfg(test)]
mod runtime_tests;
