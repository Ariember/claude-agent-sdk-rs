mod extensions;
mod launch;
pub use launch::McpServersDelivery;
pub(crate) use launch::Wait;
mod sandbox;
mod settings_file;

pub use extensions::{SettingSource, SettingsDelivery};
pub(crate) use extensions::{validate_agent_name, validate_skill};
pub use sandbox::{
    SandboxAwsPair, SandboxCredentialDecode, SandboxCredentialEnvVarEntry,
    SandboxCredentialFileEntry, SandboxCredentialMode, SandboxCredentialsConfig,
    SandboxCredentialsPreset, SandboxExtractNoMatch, SandboxFilesystemConfig,
    SandboxIgnoreViolations, SandboxNetworkAccess, SandboxNetworkConfig, SandboxNetworkDeny,
    SandboxNetworkException, SandboxNetworkPattern, SandboxNetworkYesLasts, SandboxRipgrep,
    SandboxRipgrepConfig, SandboxSettings, SandboxSigv4Config, SandboxSigv4Policy,
    SandboxTlsTerminateConfig,
};

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ElicitationRequest, ElicitationResult, Error, ExternalSessionStore, HookEvent, HookInput,
    HookOutput, HookRequest, McpServer, McpServerToolPolicy, PermissionDecision, Result,
    SessionMirrorError, SessionMirrorFlushMode, SessionMirrorMode, SessionMirrorOptions,
    ToolPermissionRequest, UserDialogRequest, UserDialogResult,
};

/// CLI permission policy. The CLI evaluates its own rules before asking the SDK.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionMode {
    #[serde(alias = "manual")]
    Default,
    AcceptEdits,
    Plan,
    DontAsk,
    Auto,
    BypassPermissions,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::Auto => "auto",
            Self::BypassPermissions => "bypassPermissions",
        }
    }
}

/// Who can answer requests left undecided by CLI rules, hooks and auto mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionPrompts {
    /// Use the configured approval callback or permission prompt tool.
    #[default]
    Host,
    /// Deny anything requiring a prompt without calling the host.
    None,
}

/// Named session effort or an integer for a subagent definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
    #[serde(untagged)]
    Numeric(i64),
}

impl Effort {
    pub fn as_str(self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed(match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Numeric(n) => return n.to_string().into(),
        })
    }
}

/// Extended thinking configuration for the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ThinkingConfig {
    Adaptive,
    Enabled { budget_tokens: u32 },
    Disabled,
}

/// Whether a supporting model should return a thinking summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingDisplay {
    Summarized,
    Omitted,
    /// Short titles, subject to the CLI's provider and model restrictions.
    Highlights,
}

/// A named set of built-in tools provided by the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolsPreset {
    /// Explicitly request the default Claude Code tools (`--tools=default`).
    ClaudeCode,
}

/// A tool list or a preset, as accepted by [`ClaudeOptionsBuilder::tools`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Tools {
    Preset {
        preset: ToolsPreset,
    },
    #[serde(untagged)]
    List(Vec<String>),
}

impl From<ToolsPreset> for Tools {
    fn from(preset: ToolsPreset) -> Self {
        Self::Preset { preset }
    }
}

impl<I: IntoIterator> From<I> for Tools
where
    I::Item: Into<String>,
{
    fn from(tools: I) -> Self {
        Self::List(tools.into_iter().map(Into::into).collect())
    }
}

const FILE_CHECKPOINTING_ENV: &str = "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING";
const CLIENT_APP_ENV: &str = "CLAUDE_AGENT_SDK_CLIENT_APP";

/// Identify the calling Cargo package without including local build metadata.
/// Use with [`ClaudeOptionsBuilder::client_app`] to opt into sending this label.
/// The macro expands in the application and reads its package name and version.
#[macro_export]
macro_rules! cargo_client_app {
    () => {{
        let label = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
        label.split_once('+').map_or(label, |(public, _)| public)
    }};
}

// The CLI uses this label in a User-Agent suffix. Accept an optional @scope/
// and /version, without repairing or truncating a malformed identifier.
fn valid_client_app(label: &str) -> bool {
    if label.is_empty() {
        return true; // Explicit opt-out.
    }
    if label.len() > 128 {
        return false;
    }
    let name_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    let unscoped = if let Some(scoped) = label.strip_prefix('@') {
        let Some((scope, rest)) = scoped.split_once('/') else {
            return false;
        };
        if scope.is_empty() || !scope.bytes().all(name_byte) {
            return false;
        }
        rest
    } else {
        label
    };
    let starts_alnum = |s: &str| s.starts_with(|c: char| c.is_ascii_alphanumeric());
    let mut parts = unscoped.splitn(2, '/');
    let name = parts.next().unwrap_or_default();
    starts_alnum(name)
        && name.bytes().all(name_byte)
        && parts.next().is_none_or(|version| {
            starts_alnum(version)
                && version
                    .bytes()
                    .all(|b| name_byte(b) || matches!(b, b'!' | b'+'))
        })
}

/// Put this block between the cacheable prefix and the session-specific suffix
/// in [`ClaudeOptionsBuilder::system_prompt_blocks`].
pub const SYSTEM_PROMPT_DYNAMIC_BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";

#[derive(Clone)]
enum SystemPrompt {
    Text(String),
    Blocks(Vec<String>),
    File(PathBuf),
}

fn is_env_truthy(value: &OsStr) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

pub(crate) type Callback<T, U> = Arc<dyn Fn(T) -> BoxFuture<'static, U> + Send + Sync>;
pub(crate) type McpCallback = Callback<Value, Result<Option<Value>>>;
pub(crate) type StderrCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// How the CLI should handle a callback error, panic or timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HookFailure {
    Continue,
    /// Require CLI support for blocking on failure before accepting a session.
    Block,
}

#[derive(Clone)]
pub(crate) struct Hook {
    pub on_failure: Option<HookFailure>,
    pub event: HookEvent,
    pub matcher: Option<String>,
    pub timeout: Option<Duration>,
    pub callback: Callback<HookRequest, std::result::Result<HookOutput, &'static str>>,
}

#[derive(Clone, Default)]
pub(crate) struct Handlers {
    pub timeout: Option<Duration>,
    pub permission_prompts: Option<PermissionPrompts>,
    pub permission: Option<Callback<ToolPermissionRequest, PermissionDecision>>,
    pub elicitation: Option<Callback<ElicitationRequest, ElicitationResult>>,
    pub dialog: Option<Callback<UserDialogRequest, UserDialogResult>>,
    pub dialog_kinds: Vec<String>,
    pub hooks: Vec<Hook>,
    pub servers: BTreeMap<String, McpCallback>,
    pub server_tools: BTreeMap<String, Vec<McpServerToolPolicy>>,
}

impl Handlers {
    pub(crate) fn needs_bidirectional_input(&self) -> bool {
        (self.permission.is_some() && self.permission_prompts != Some(PermissionPrompts::None))
            || self.elicitation.is_some()
            || self.dialog.is_some()
            || !self.hooks.is_empty()
            || !self.servers.is_empty()
    }
}

/// Launch configuration, including credentials supplied via the child environment.
/// Intentionally does not implement Debug.
#[derive(Clone)]
pub struct ClaudeOptions {
    pub(crate) await_claim: bool,
    pub(crate) custom_transport: Option<crate::CustomTransport>,
    pub(crate) max_message_bytes: Option<usize>,
    pub(crate) wait: launch::Wait,
    pub(crate) verbatim_prompts: bool,
    launch: launch::Launch,
    pub(crate) extensions: extensions::Extensions,
    pub(crate) cli_path: Option<PathBuf>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) inherit_env: bool,
    pub(crate) env: BTreeMap<OsString, Option<OsString>>,
    client_app: Option<String>,
    model: Option<String>,
    permission_mode: Option<PermissionMode>,
    permission_prompt_tool_name: Option<String>,
    pub(crate) ask_when_auto_mode_cannot_check: bool,
    effort: Option<Effort>,
    thinking: Option<ThinkingConfig>,
    thinking_display: Option<ThinkingDisplay>,
    system_prompt: Option<SystemPrompt>,
    append_system_prompt: Option<String>,
    max_turns: Option<u32>,
    max_budget_usd: Option<f64>,
    json_schema: Option<Value>,
    tools: Option<Tools>,
    allowed_tools: Vec<String>,
    disallowed_tools: Vec<String>,
    pub(crate) resume: Option<String>,
    pub(crate) session_store: Option<Arc<dyn ExternalSessionStore>>,
    pub(crate) session_mirror: SessionMirrorOptions,
    pub(crate) restore_dir: Option<Arc<tempfile::TempDir>>,
    session_id: Option<String>,
    pub(crate) continue_conversation: bool,
    fork_session: bool,
    file_checkpointing: bool,
    replay_user_messages: bool,
    partial_messages: bool,
    hook_events: bool,
    no_session_persistence: bool,
    bare: bool,
    strict_mcp_config: bool,
    pub(crate) request_timeout: Duration,
    pub(crate) initialize_timeout: Option<Duration>,
    pub(crate) shutdown_timeout: Duration,
    pub(crate) idle_timeout: Option<Duration>,
    pub(crate) message_capacity: usize,
    pub(crate) backpressure_timeout: Option<Duration>,
    pub(crate) stderr: Option<StderrCallback>,
    pub(crate) handlers: Handlers,
}

impl Default for ClaudeOptions {
    fn default() -> Self {
        Self {
            await_claim: false,
            custom_transport: None,
            max_message_bytes: None,
            wait: launch::Wait::FirstResult,
            verbatim_prompts: false,
            launch: launch::Launch::default(),
            extensions: extensions::Extensions::default(),
            cli_path: None,
            cwd: None,
            inherit_env: true,
            env: BTreeMap::new(),
            client_app: None,
            model: None,
            permission_mode: None,
            permission_prompt_tool_name: None,
            ask_when_auto_mode_cannot_check: false,
            effort: None,
            thinking: None,
            thinking_display: None,
            system_prompt: None,
            append_system_prompt: None,
            max_turns: None,
            max_budget_usd: None,
            json_schema: None,
            tools: None,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            resume: None,
            session_store: None,
            session_mirror: SessionMirrorOptions::default(),
            restore_dir: None,
            session_id: None,
            continue_conversation: false,
            fork_session: false,
            file_checkpointing: false,
            replay_user_messages: false,
            partial_messages: false,
            hook_events: false,
            no_session_persistence: false,
            bare: false,
            strict_mcp_config: false,
            request_timeout: Duration::from_secs(60),
            initialize_timeout: None,
            shutdown_timeout: Duration::from_secs(5),
            idle_timeout: None,
            message_capacity: 4096,
            backpressure_timeout: None,
            stderr: None,
            handlers: Handlers::default(),
        }
    }
}

impl ClaudeOptions {
    pub fn builder() -> ClaudeOptionsBuilder {
        ClaudeOptionsBuilder::default()
    }

    pub(crate) fn env_override(&self, name: &str) -> Option<&Option<OsString>> {
        let name = OsStr::new(name);
        #[cfg(windows)]
        {
            self.env
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value)
        }
        #[cfg(not(windows))]
        self.env.get(name)
    }

    fn simple_mode(&self) -> bool {
        self.bare
            || self
                .child_env("CLAUDE_CODE_SIMPLE")
                .as_deref()
                .is_some_and(is_env_truthy)
    }

    pub(crate) fn set_env(&mut self, key: OsString, value: Option<OsString>) {
        #[cfg(windows)]
        self.env.retain(|name, _| !name.eq_ignore_ascii_case(&key));
        self.env.insert(key, value);
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.extensions.validate(self)?;
        if self.handlers.dialog.is_some()
            && (self.handlers.dialog_kinds.is_empty()
                || self
                    .handlers
                    .dialog_kinds
                    .iter()
                    .any(|kind| kind.trim().is_empty()))
        {
            return Err(Error::InvalidOption(
                "on_user_dialog requires nonempty dialog kinds",
            ));
        }
        if self.await_claim
            && (self.resume.is_some()
                || self.continue_conversation
                || self.fork_session
                || self.session_store.is_some()
                || self.session_id.is_some())
        {
            return Err(Error::InvalidOption(
                "a spare process requires a fresh session without external storage",
            ));
        }
        if self.extensions.exclude_dynamic_sections == Some(true) && self.system_prompt.is_some() {
            return Err(Error::InvalidOption(
                "exclude_dynamic_sections requires claude_code_preset",
            ));
        }
        if let Some(SystemPrompt::File(path)) = &self.system_prompt
            && path
                .to_str()
                .is_none_or(|s| s.trim().is_empty() || s.contains('\0'))
        {
            return Err(Error::InvalidOption("invalid system prompt file path"));
        }
        if let Some(SystemPrompt::Blocks(blocks)) = &self.system_prompt
            && blocks
                .iter()
                .filter(|s| *s == SYSTEM_PROMPT_DYNAMIC_BOUNDARY)
                .count()
                > 1
        {
            return Err(Error::InvalidOption(
                "multiple system prompt cache boundaries",
            ));
        }
        self.validate_launch()?;
        if self.custom_transport.is_none()
            && let Some(label) = self.child_env(CLIENT_APP_ENV)
            && !label.to_str().is_some_and(valid_client_app)
        {
            return Err(Error::InvalidOption(
                "client_app must be empty or an ASCII package name with optional scope and version (max 128 characters)",
            ));
        }
        self.session_mirror.validate()?;
        if self.session_store.is_some() {
            if self.no_session_persistence
                || self.file_checkpointing
                || self
                    .child_env(FILE_CHECKPOINTING_ENV)
                    .as_deref()
                    .is_some_and(is_env_truthy)
            {
                return Err(Error::InvalidOption(
                    "session_store requires persistence without file checkpointing",
                ));
            }
            if let Some(id) = &self.resume {
                crate::sessions::parse_strict_uuid(id)?;
            }
        }
        // Claude Code 2.1.358 acknowledges hook registration under --bare
        // but skips the callbacks during actual tool execution.
        if !self.handlers.hooks.is_empty() && self.simple_mode() {
            return Err(Error::InvalidOption(
                "SDK hooks are incompatible with --bare or CLAUDE_CODE_SIMPLE",
            ));
        }
        if !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.message_capacity) {
            return Err(Error::InvalidOption("invalid message buffer capacity"));
        }
        for duration in self
            .handlers
            .hooks
            .iter()
            .filter_map(|hook| hook.timeout)
            .chain(self.handlers.timeout)
            .chain(self.backpressure_timeout)
        {
            if duration.is_zero() || std::time::Instant::now().checked_add(duration).is_none() {
                return Err(Error::InvalidOption(
                    "invalid callback or backpressure timeout",
                ));
            }
        }
        if self.max_turns == Some(0) {
            return Err(Error::InvalidOption("max_turns must be positive"));
        }
        if let Some(budget) = self.max_budget_usd
            && (!budget.is_finite() || budget <= 0.0)
        {
            return Err(Error::InvalidOption(
                "max_budget_usd must be a positive finite number",
            ));
        }
        if matches!(
            self.thinking,
            Some(ThinkingConfig::Enabled { budget_tokens: 0 })
        ) {
            return Err(Error::InvalidOption(
                "thinking budget_tokens must be positive",
            ));
        }
        if matches!(self.effort, Some(Effort::Numeric(_))) {
            return Err(Error::InvalidOption(
                "numeric effort is only supported for agents",
            ));
        }
        if self.thinking_display.is_some() && self.thinking == Some(ThinkingConfig::Disabled) {
            return Err(Error::InvalidOption(
                "thinking_display conflicts with disabled thinking",
            ));
        }
        if let Some(schema) = &self.json_schema {
            crate::compile_schema(schema)?;
        }
        if self.model.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(Error::InvalidOption("model cannot be empty"));
        }
        if let Some(tool) = &self.permission_prompt_tool_name {
            if tool.trim().is_empty()
                || tool.chars().any(char::is_control)
                || tool.chars().any(char::is_whitespace)
            {
                return Err(Error::InvalidOption("invalid permission_prompt_tool_name"));
            }
            if self.handlers.permission.is_some() {
                return Err(Error::InvalidOption(
                    "can_use_tool cannot be combined with permission_prompt_tool_name",
                ));
            }
        }
        if self.resume.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(Error::InvalidOption("resume requires a session ID or name"));
        }
        if self.continue_conversation && self.resume.is_some() {
            return Err(Error::InvalidOption(
                "continue_conversation cannot be combined with resume",
            ));
        }
        if self.fork_session && !self.continue_conversation && self.resume.is_none() {
            return Err(Error::InvalidOption(
                "fork_session requires resume or continue_conversation",
            ));
        }
        if let Some(id) = &self.session_id {
            crate::sessions::parse_strict_uuid(id)?;
            if !self.fork_session && (self.resume.is_some() || self.continue_conversation) {
                return Err(Error::InvalidOption(
                    "a new session_id on resume requires fork_session",
                ));
            }
        }
        if self.file_checkpointing
            && let Some(override_value) = self.env_override(FILE_CHECKPOINTING_ENV)
            && !override_value.as_deref().is_some_and(is_env_truthy)
        {
            return Err(Error::InvalidOption(
                "enable_file_checkpointing conflicts with CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING",
            ));
        }
        if self.handlers.servers.keys().any(|s| s.trim().is_empty()) {
            return Err(Error::InvalidOption("MCP server names cannot be empty"));
        }
        for (server, policies) in &self.handlers.server_tools {
            if !self.handlers.servers.contains_key(server) {
                return Err(Error::InvalidOption(
                    "MCP tool policies reference an unregistered SDK server",
                ));
            }
            for policy in policies {
                policy.validate(true)?;
            }
        }
        if self
            .handlers
            .hooks
            .iter()
            .any(|h| h.event.as_str().trim().is_empty())
        {
            return Err(Error::InvalidOption("hook event names cannot be empty"));
        }
        Ok(())
    }

    pub(crate) fn child_env(&self, key: &str) -> Option<OsString> {
        match self.env_override(key) {
            Some(value) => value.clone(),
            None if self.inherit_env => std::env::var_os(key),
            None => None,
        }
    }

    pub(crate) fn args(&self) -> Vec<String> {
        let mut args = [
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
        ]
        .map(str::to_owned)
        .to_vec();
        if self.handlers.permission.is_some() {
            args.extend(["--permission-prompt-tool".into(), "stdio".into()]);
        } else if let Some(tool) = &self.permission_prompt_tool_name {
            args.push(format!("--permission-prompt-tool={tool}"));
        }
        if let Some(prompts) = self.handlers.permission_prompts {
            args.push(match prompts {
                PermissionPrompts::Host => "--permission-prompts=host".into(),
                PermissionPrompts::None => "--permission-prompts=none".into(),
            });
        }
        for (flag, enabled) in [
            ("--include-partial-messages", self.partial_messages),
            ("--include-hook-events", self.hook_events),
            ("--no-session-persistence", self.no_session_persistence),
            ("--session-mirror", self.session_store.is_some()),
            ("--bare", self.bare),
            ("--await-claim", self.await_claim),
            ("--strict-mcp-config", self.strict_mcp_config),
            ("--continue", self.continue_conversation),
            ("--fork-session", self.fork_session),
            (
                "--replay-user-messages",
                self.replay_user_messages || self.file_checkpointing,
            ),
        ] {
            if enabled {
                args.push(flag.into());
            }
        }
        // Attach values so prompts or model names starting with '-' cannot become flags.
        for (flag, value) in [
            ("--model", self.model.as_deref()),
            (
                "--permission-mode",
                self.permission_mode.map(PermissionMode::as_str),
            ),
            (
                "--append-system-prompt",
                self.append_system_prompt.as_deref(),
            ),
            ("--resume", self.resume.as_deref()),
            ("--session-id", self.session_id.as_deref()),
        ] {
            if let Some(value) = value {
                args.push(format!("{flag}={value}"));
            }
        }
        if let Some(effort) = self.effort {
            args.push(format!("--effort={}", effort.as_str()));
        }
        match &self.system_prompt {
            Some(SystemPrompt::Text(text)) => args.push(format!("--system-prompt={text}")),
            Some(SystemPrompt::File(path)) => {
                args.push(format!("--system-prompt-file={}", path.display()));
            }
            // Block boundaries are preserved on the initialize request.
            Some(SystemPrompt::Blocks(_)) | None => {}
        }
        if let Some(limit) = self.max_turns {
            args.push(format!("--max-turns={limit}"));
        }
        if let Some(budget) = self.max_budget_usd {
            args.push(format!("--max-budget-usd={budget}"));
        }
        if let Some(thinking) = self.thinking {
            match thinking {
                ThinkingConfig::Adaptive => args.push("--thinking=adaptive".into()),
                ThinkingConfig::Enabled { budget_tokens } => {
                    args.push(format!("--max-thinking-tokens={budget_tokens}"));
                }
                ThinkingConfig::Disabled => args.push("--thinking=disabled".into()),
            }
        }
        if let Some(display) = self.thinking_display {
            args.push(match display {
                ThinkingDisplay::Summarized => "--thinking-display=summarized".into(),
                ThinkingDisplay::Omitted => "--thinking-display=omitted".into(),
                ThinkingDisplay::Highlights => "--thinking-display=highlights".into(),
            });
        }
        if let Some(schema) = &self.json_schema {
            args.push(format!("--json-schema={schema}"));
        }
        if let Some(tools) = &self.tools {
            args.push(match tools {
                Tools::Preset {
                    preset: ToolsPreset::ClaudeCode,
                } => "--tools=default".into(),
                Tools::List(names) => format!("--tools={}", names.join(",")),
            });
        }
        self.extensions.args(&mut args, self);
        if !self.disallowed_tools.is_empty() {
            args.push(format!(
                "--disallowedTools={}",
                self.disallowed_tools.join(",")
            ));
        }
        self.launch_args(&mut args);
        args
    }
}

/// Builds reusable options. Local validation runs before spawning a process.
#[derive(Default, Clone)]
#[must_use]
pub struct ClaudeOptionsBuilder(ClaudeOptions);

impl ClaudeOptionsBuilder {
    /// Explicit executable. Relative paths resolve against the caller's current directory.
    pub fn cli_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.0.cli_path = Some(path.into());
        self
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.0.cwd = Some(dir.into());
        self
    }

    /// Start a clean child environment, also dropping overrides supplied before this call.
    /// CLI discovery still uses the parent PATH unless an explicit PATH is provided.
    pub fn env_clear(mut self) -> Self {
        self.0.inherit_env = false;
        self.0.env.clear();
        self
    }

    /// Override one child variable, leaving the parent environment unchanged.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.0.set_env(key.into(), Some(value.into()));
        self
    }

    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.0.set_env(key.into(), None);
        self
    }

    /// Set the local CLI's `CLAUDE_AGENT_SDK_CLIENT_APP` request label.
    /// Use a public identifier like `my-app/1.0`, `@org/my-app` or
    /// [`cargo_client_app!`]. The empty string opts out. This option takes
    /// precedence over the child environment regardless of builder order.
    pub fn client_app(mut self, label: impl Into<String>) -> Self {
        self.0.client_app = Some(label.into());
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.0.model = Some(model.into());
        self
    }

    pub fn permission_mode(mut self, mode: PermissionMode) -> Self {
        self.0.permission_mode = Some(mode);
        self
    }

    /// Choose who answers permission prompts. `None` leaves CLI policy and auto
    /// mode in effect, denying unresolved requests even if `can_use_tool` is set.
    pub fn permission_prompts(mut self, prompts: PermissionPrompts) -> Self {
        self.0.handlers.permission_prompts = Some(prompts);
        self
    }

    /// Route CLI permission prompts through a named MCP tool instead of `can_use_tool`.
    ///
    /// Mutually exclusive with `can_use_tool`.
    pub fn permission_prompt_tool_name(mut self, tool_name: impl Into<String>) -> Self {
        self.0.permission_prompt_tool_name = Some(tool_name.into());
        self
    }

    /// Ask `can_use_tool` with `auto_mode_unchecked = true` when auto mode's
    /// safety check is unavailable instead of refusing the call.
    ///
    /// Only enable when a human answers `can_use_tool`. Has no effect without `can_use_tool`.
    pub fn ask_when_auto_mode_cannot_check(mut self, enabled: bool) -> Self {
        self.0.ask_when_auto_mode_cannot_check = enabled;
        self
    }

    /// Reasoning effort. Availability depends on the selected model.
    pub fn effort(mut self, effort: Effort) -> Self {
        self.0.effort = Some(effort);
        self
    }

    /// Request adaptive, budgeted or disabled thinking where supported.
    pub fn thinking(mut self, thinking: ThinkingConfig) -> Self {
        self.0.thinking = Some(thinking);
        self
    }

    /// Control whether thinking summaries appear in the response.
    pub fn thinking_display(mut self, display: ThinkingDisplay) -> Self {
        self.0.thinking_display = Some(display);
        self
    }

    /// Restore the default full Claude Code preset supplied by the local CLI.
    pub fn claude_code_preset(mut self) -> Self {
        self.0.system_prompt = None;
        self
    }

    /// Select the minimal Agent SDK prompt, equivalent to `system_prompt("")`.
    pub fn minimal_system_prompt(self) -> Self {
        self.system_prompt("")
    }

    /// Replace the default Claude Code preset with a custom system prompt.
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.0.system_prompt = Some(SystemPrompt::Text(prompt.into()));
        self
    }

    /// Replace the preset with an array of custom blocks sent over stdin.
    /// Use [`SYSTEM_PROMPT_DYNAMIC_BOUNDARY`] as a separate element to mark
    /// the start of content that must stay out of the cross-session cache.
    pub fn system_prompt_blocks(
        mut self,
        blocks: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.0.system_prompt = Some(SystemPrompt::Blocks(
            blocks.into_iter().map(Into::into).collect(),
        ));
        self
    }

    /// Have the CLI read a custom system prompt from a file relative to its cwd.
    pub fn system_prompt_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.0.system_prompt = Some(SystemPrompt::File(path.into()));
        self
    }

    /// Append instructions to the selected prompt, which defaults to the full preset.
    pub fn append_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.0.append_system_prompt = Some(prompt.into());
        self
    }

    pub fn max_turns(mut self, limit: u32) -> Self {
        self.0.max_turns = Some(limit);
        self
    }

    /// Cap estimated API spend in USD for the session. Must be positive and finite.
    pub fn max_budget_usd(mut self, amount: f64) -> Self {
        self.0.max_budget_usd = Some(amount);
        self
    }

    /// Request structured output using a locally validated object schema.
    pub fn json_schema(mut self, schema: Value) -> Self {
        self.0.json_schema = Some(schema);
        self
    }

    /// Select built-in tools by name or pass [`ToolsPreset::ClaudeCode`].
    /// An empty list disables all built-ins. Omitting this option leaves
    /// `--tools` off the command line. The last selection wins.
    pub fn tools(mut self, tools: impl Into<Tools>) -> Self {
        self.0.tools = Some(tools.into());
        self
    }

    pub fn allowed_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.0.allowed_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn disallowed_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.0.disallowed_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// Assign a UUID to a new session, including a fork of an existing session.
    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.0.session_id = Some(id.into());
        self
    }

    pub fn resume(mut self, session: impl Into<String>) -> Self {
        self.0.resume = Some(session.into());
        self
    }

    /// Mirror transcript batches to an adapter. Resume uses the supplied
    /// store as its source of truth and never overwrites a local transcript.
    pub fn session_store(mut self, store: Arc<dyn ExternalSessionStore>) -> Self {
        self.0.session_store = Some(store);
        self
    }

    /// Replace the session mirroring policy, timeouts, flush mode, retry schedule,
    /// and failure callback. Ignored when `session_store` is not configured.
    pub fn session_mirror_options(mut self, options: SessionMirrorOptions) -> Self {
        self.0.session_mirror = options;
        self
    }

    /// Mirror write failures emit redacted events and continue by default
    /// (`BestEffort`). Select `Strict` to abort the session on the first failure.
    pub fn session_mirror_mode(mut self, mode: SessionMirrorMode) -> Self {
        self.0.session_mirror.mode = mode;
        self
    }

    /// Mirror frames are batched until a result, idle, EOF or a size threshold
    /// by default. Select `Eager` to start flushing immediately.
    pub fn session_mirror_flush_mode(mut self, mode: SessionMirrorFlushMode) -> Self {
        self.0.session_mirror.flush_mode = mode;
        self
    }

    /// Bound each external store read (`list_sessions`, `load`, `list_subkeys`)
    /// during resume materialization independently of `request_timeout`.
    pub fn session_store_load_timeout(mut self, timeout: Duration) -> Self {
        self.0.session_mirror.load_timeout = Some(timeout);
        self
    }

    /// Bound each mirror write attempt (`append`, `append_batch`) independently
    /// of `request_timeout` and `session_store_load_timeout`.
    pub fn session_store_write_timeout(mut self, timeout: Duration) -> Self {
        self.0.session_mirror.write_timeout = Some(timeout);
        self
    }

    /// Register a callback invoked with redacted failure metadata whenever a
    /// live mirror write fails. Useful with [`SessionMirrorMode::BestEffort`].
    pub fn on_session_mirror_error(
        mut self,
        callback: impl Fn(SessionMirrorError) + Send + Sync + 'static,
    ) -> Self {
        self.0.session_mirror.on_error = Some(Arc::new(callback));
        self
    }

    /// Continue the most recent conversation in the working directory.
    /// Mutually exclusive with `resume`.
    pub fn continue_conversation(mut self, enabled: bool) -> Self {
        self.0.continue_conversation = enabled;
        self
    }

    /// Create a new session ID instead of reusing the original when resuming or continuing.
    pub fn fork_session(mut self, enabled: bool) -> Self {
        self.0.fork_session = enabled;
        self
    }

    /// Enable SDK file checkpointing (`CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING=1`)
    /// and `--replay-user-messages` so user message UUIDs can be used to rewind files.
    pub fn enable_file_checkpointing(mut self, enabled: bool) -> Self {
        self.0.file_checkpointing = enabled;
        self
    }

    /// Re-emit user messages from stdin back on stdout for acknowledgment.
    pub fn replay_user_messages(mut self, enabled: bool) -> Self {
        self.0.replay_user_messages = enabled;
        self
    }

    pub fn include_partial_messages(mut self, enabled: bool) -> Self {
        self.0.partial_messages = enabled;
        self
    }

    pub fn include_hook_events(mut self, enabled: bool) -> Self {
        self.0.hook_events = enabled;
        self
    }

    pub fn no_session_persistence(mut self, enabled: bool) -> Self {
        self.0.no_session_persistence = enabled;
        self
    }

    /// Pass --bare, which disables keychain authentication and SDK hooks.
    /// Registering a hook in this mode fails validation before spawning the CLI.
    pub fn bare(mut self, enabled: bool) -> Self {
        self.0.bare = enabled;
        self
    }

    pub fn strict_mcp_config(mut self, enabled: bool) -> Self {
        self.0.strict_mcp_config = enabled;
        self
    }

    /// Bound each control exchange and stdin write. Defaults to 60 seconds.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.0.request_timeout = timeout;
        self
    }

    /// Override the request timeout for the handshake, e.g. for slow MCP startup.
    pub fn initialize_timeout(mut self, timeout: Duration) -> Self {
        self.0.initialize_timeout = Some(timeout);
        self
    }

    /// Time to wait for a clean exit after stdin closes. Defaults to 5 seconds.
    pub fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.0.shutdown_timeout = timeout;
        self
    }

    /// Bound each wait for a message in query and receive_response. Disabled by default.
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.0.idle_timeout = Some(timeout);
        self
    }

    /// Maximum queued application frames. By default overflow fails the connection.
    pub fn message_buffer_capacity(mut self, capacity: usize) -> Self {
        self.0.message_capacity = capacity;
        self
    }

    /// Allow a full inbox to apply bounded backpressure. When the consumer
    /// stalls longer than this per-frame deadline, the connection fails.
    pub fn message_backpressure(mut self, timeout: Duration) -> Self {
        self.0.backpressure_timeout = Some(timeout);
        self
    }

    /// Bound permission, hook and in-process MCP callbacks independently of
    /// stdin writes. A hook's own deadline takes precedence. Off by default.
    pub fn callback_timeout(mut self, timeout: Duration) -> Self {
        self.0.handlers.timeout = Some(timeout);
        self
    }

    /// Called on a dedicated reader task for each stderr line. Keep this fast.
    /// The line can contain sensitive local data. By default stderr is drained and discarded.
    pub fn stderr(mut self, callback: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.0.stderr = Some(Arc::new(callback));
        self
    }

    /// Answer approvals the CLI delegates to the SDK via stdio.
    pub fn can_use_tool<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(ToolPermissionRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PermissionDecision> + Send + 'static,
    {
        self.0.handlers.permission = Some(Arc::new(move |r| Box::pin(callback(r))));
        self
    }

    /// Handle MCP elicitation requests that were not answered by an `Elicitation` hook.
    ///
    /// When omitted, unhandled elicitation requests are declined automatically.
    pub fn on_elicitation<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(ElicitationRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ElicitationResult> + Send + 'static,
    {
        self.0.handlers.elicitation = Some(Arc::new(move |r| Box::pin(callback(r))));
        self
    }

    /// Declare the dialog kinds this host can display and answer. Applies to
    /// both live and replayed dialogs. Undeclared kinds are left for other hosts.
    pub fn on_user_dialog<F, Fut>(
        mut self,
        kinds: impl IntoIterator<Item = impl Into<String>>,
        callback: F,
    ) -> Self
    where
        F: Fn(UserDialogRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = UserDialogResult> + Send + 'static,
    {
        self.0.handlers.dialog_kinds = kinds.into_iter().map(Into::into).collect();
        self.0.handlers.dialog = Some(Arc::new(move |r| Box::pin(callback(r))));
        self
    }

    /// Register a hook for the event and an optional CLI matcher. Repeat for multiple hooks.
    pub fn hook<F, Fut>(self, event: HookEvent, matcher: Option<&str>, callback: F) -> Self
    where
        F: Fn(HookRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HookOutput> + Send + 'static,
    {
        self.register_hook(event, matcher, None, move |request| Ok(callback(request)))
    }

    /// Override the callback timeout for just this matcher. Also advertised
    /// to the CLI in the initialize handshake, in seconds.
    pub fn hook_with_timeout<F, Fut>(
        self,
        event: HookEvent,
        matcher: Option<&str>,
        timeout: Duration,
        callback: F,
    ) -> Self
    where
        F: Fn(HookRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HookOutput> + Send + 'static,
    {
        self.register_hook(event, matcher, Some(timeout), move |request| {
            Ok(callback(request))
        })
    }

    /// Dispatch a parsed event. Malformed inputs return a protocol error to
    /// the CLI without running user code. Use None to inherit callback_timeout.
    pub fn typed_hook<F, Fut>(
        self,
        event: HookEvent,
        matcher: Option<&str>,
        timeout: Option<Duration>,
        callback: F,
    ) -> Self
    where
        F: Fn(HookInput) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HookOutput> + Send + 'static,
    {
        self.register_hook(event, matcher, timeout, move |request| {
            HookInput::try_from(request.input)
                .map(&callback)
                .map_err(|_| "invalid typed hook input")
        })
    }

    /// A fallible matcher. Callback errors are reported without forwarding
    /// application error details to the subprocess. None inherits callback_timeout.
    pub fn hook_with_policy<F, Fut>(
        mut self,
        event: HookEvent,
        matcher: Option<&str>,
        timeout: Option<Duration>,
        on_failure: HookFailure,
        callback: F,
    ) -> Self
    where
        F: Fn(HookRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<HookOutput>> + Send + 'static,
    {
        self.0.handlers.hooks.push(Hook {
            event,
            matcher: matcher.map(str::to_owned),
            timeout,
            on_failure: Some(on_failure),
            callback: Arc::new(move |r| {
                let output = callback(r);
                Box::pin(async move { output.await.map_err(|_| "SDK hook failed") })
            }),
        });
        self
    }

    fn register_hook<F, Fut>(
        mut self,
        event: HookEvent,
        matcher: Option<&str>,
        timeout: Option<Duration>,
        callback: F,
    ) -> Self
    where
        F: Fn(HookRequest) -> std::result::Result<Fut, &'static str> + Send + Sync + 'static,
        Fut: Future<Output = HookOutput> + Send + 'static,
    {
        self.0.handlers.hooks.push(Hook {
            event,
            matcher: matcher.map(str::to_owned),
            timeout,
            on_failure: None,
            callback: Arc::new(move |r| {
                let output = callback(r);
                Box::pin(async move { Ok(output?.await) })
            }),
        });
        self
    }

    /// Register a server of named tools, replacing any server with this name.
    pub fn sdk_mcp_server(mut self, server: McpServer) -> Self {
        let name = server.name().to_owned();
        let policies = server.tool_policies().to_vec();
        self.0
            .handlers
            .servers
            .insert(name.clone(), server.into_callback());
        if policies.is_empty() {
            self.0.handlers.server_tools.remove(&name);
        } else {
            self.0.handlers.server_tools.insert(name, policies);
        }
        self
    }

    /// Route raw JSON-RPC messages to a named in-process SDK MCP server.
    /// Return Ok(None) to acknowledge a notification without a JSON-RPC reply.
    pub fn mcp_server<F, Fut>(mut self, name: impl Into<String>, callback: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
    {
        let name = name.into();
        self.0.handlers.server_tools.remove(&name);
        self.0
            .handlers
            .servers
            .insert(name, Arc::new(move |r| Box::pin(callback(r))));
        self
    }

    /// Declare per-tool permission policies (`always_ask` or `always_deny`) for a
    /// registered in-process SDK MCP server (including raw `mcp_server` handlers).
    pub fn sdk_mcp_server_tool_policies(
        mut self,
        server_name: impl Into<String>,
        policies: impl IntoIterator<Item = McpServerToolPolicy>,
    ) -> Self {
        let name = server_name.into();
        let policies: Vec<_> = policies.into_iter().collect();
        if policies.is_empty() {
            self.0.handlers.server_tools.remove(&name);
        } else {
            self.0.handlers.server_tools.insert(name, policies);
        }
        self
    }

    pub fn build(mut self) -> ClaudeOptions {
        self.configure_wait();
        if let Some(label) = self.0.client_app.take() {
            self.0.set_env(CLIENT_APP_ENV.into(), Some(label.into()));
        }
        if self.0.file_checkpointing && self.0.env_override(FILE_CHECKPOINTING_ENV).is_none() {
            self.0.set_env(
                OsString::from(FILE_CHECKPOINTING_ENV),
                Some(OsString::from("1")),
            );
        }
        self.0
    }
}

#[cfg(test)]
mod tests;
