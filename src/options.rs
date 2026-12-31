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
    Error, HookEvent, HookOutput, HookRequest, PermissionDecision, Result, ToolPermissionRequest,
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

type Callback<T, U> = Arc<dyn Fn(T) -> BoxFuture<'static, U> + Send + Sync>;
pub(crate) type StderrCallback = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Hook {
    pub event: HookEvent,
    pub matcher: Option<String>,
    pub callback: Callback<HookRequest, HookOutput>,
}

#[derive(Clone, Default)]
pub(crate) struct Handlers {
    pub permission: Option<Callback<ToolPermissionRequest, PermissionDecision>>,
    pub hooks: Vec<Hook>,
    pub servers: BTreeMap<String, Callback<Value, Result<Option<Value>>>>,
}

/// Launch configuration, including credentials supplied via the child environment.
/// Intentionally does not implement Debug.
#[derive(Clone)]
pub struct ClaudeOptions {
    pub(crate) cli_path: Option<PathBuf>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) inherit_env: bool,
    pub(crate) env: BTreeMap<OsString, Option<OsString>>,
    model: Option<String>,
    permission_mode: Option<PermissionMode>,
    system_prompt: Option<String>,
    append_system_prompt: Option<String>,
    max_turns: Option<u32>,
    tools: Option<Vec<String>>,
    allowed_tools: Vec<String>,
    disallowed_tools: Vec<String>,
    resume: Option<String>,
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
    pub(crate) stderr: Option<StderrCallback>,
    pub(crate) handlers: Handlers,
}

impl Default for ClaudeOptions {
    fn default() -> Self {
        Self {
            cli_path: None,
            cwd: None,
            inherit_env: true,
            env: BTreeMap::new(),
            model: None,
            permission_mode: None,
            system_prompt: None,
            append_system_prompt: None,
            max_turns: None,
            tools: None,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            resume: None,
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
        let value = match self.env_override("CLAUDE_CODE_SIMPLE") {
            Some(value) => value.clone(),
            None if self.inherit_env => std::env::var_os("CLAUDE_CODE_SIMPLE"),
            None => None,
        };
        self.bare || value.is_some_and(|s| s == "1" || s.eq_ignore_ascii_case("true"))
    }

    pub(crate) fn validate(&self) -> Result<()> {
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
        if self.max_turns == Some(0) {
            return Err(Error::InvalidOption("max_turns must be positive"));
        }
        if self.model.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(Error::InvalidOption("model cannot be empty"));
        }
        if self.resume.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(Error::InvalidOption("resume requires a session ID or name"));
        }
        if self.handlers.servers.keys().any(|s| s.trim().is_empty()) {
            return Err(Error::InvalidOption("MCP server names cannot be empty"));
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
        }
        for (flag, enabled) in [
            ("--include-partial-messages", self.partial_messages),
            ("--include-hook-events", self.hook_events),
            ("--no-session-persistence", self.no_session_persistence),
            ("--bare", self.bare),
            ("--strict-mcp-config", self.strict_mcp_config),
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
            ("--system-prompt", self.system_prompt.as_deref()),
            (
                "--append-system-prompt",
                self.append_system_prompt.as_deref(),
            ),
            ("--resume", self.resume.as_deref()),
        ] {
            if let Some(value) = value {
                args.push(format!("{flag}={value}"));
            }
        }
        if let Some(limit) = self.max_turns {
            args.push(format!("--max-turns={limit}"));
        }
        if let Some(tools) = &self.tools {
            args.push(format!("--tools={}", tools.join(",")));
        }
        for (flag, tools) in [
            ("--allowedTools", &self.allowed_tools),
            ("--disallowedTools", &self.disallowed_tools),
        ] {
            if !tools.is_empty() {
                args.push(format!("{flag}={}", tools.join(",")));
            }
        }
        if !self.handlers.servers.is_empty() {
            let servers: serde_json::Map<_, _> = self
                .handlers
                .servers
                .keys()
                .map(|name| (name.clone(), json!({"type":"sdk", "name":name})))
                .collect();
            args.push("--mcp-config".into());
            args.push(json!({"mcpServers": servers}).to_string());
        }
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

    fn set_env(&mut self, key: OsString, value: Option<OsString>) {
        #[cfg(windows)]
        self.0
            .env
            .retain(|name, _| !name.eq_ignore_ascii_case(&key));
        self.0.env.insert(key, value);
    }

    /// Override one child variable, leaving the parent environment unchanged.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.set_env(key.into(), Some(value.into()));
        self
    }

    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.set_env(key.into(), None);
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

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.0.system_prompt = Some(prompt.into());
        self
    }

    pub fn append_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.0.append_system_prompt = Some(prompt.into());
        self
    }

    pub fn max_turns(mut self, limit: u32) -> Self {
        self.0.max_turns = Some(limit);
        self
    }

    /// Set the built-in tool set. An explicitly empty list disables all tools.
    pub fn tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.0.tools = Some(tools.into_iter().map(Into::into).collect());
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

    pub fn resume(mut self, session: impl Into<String>) -> Self {
        self.0.resume = Some(session.into());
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

    /// Pending application frames. Overflow terminates the connection so a slow
    /// consumer cannot silently lose data or stall control traffic.
    pub fn message_buffer_capacity(mut self, capacity: usize) -> Self {
        self.0.message_capacity = capacity;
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

    /// Register a hook for the event and an optional CLI matcher. Repeat for multiple hooks.
    pub fn hook<F, Fut>(mut self, event: HookEvent, matcher: Option<&str>, callback: F) -> Self
    where
        F: Fn(HookRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HookOutput> + Send + 'static,
    {
        self.0.handlers.hooks.push(Hook {
            event,
            matcher: matcher.map(str::to_owned),
            callback: Arc::new(move |r| Box::pin(callback(r))),
        });
        self
    }

    /// Route raw JSON-RPC messages to a named in-process SDK MCP server.
    /// Return Ok(None) to acknowledge a notification without a JSON-RPC reply.
    pub fn mcp_server<F, Fut>(mut self, name: impl Into<String>, callback: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
    {
        self.0
            .handlers
            .servers
            .insert(name.into(), Arc::new(move |r| Box::pin(callback(r))));
        self
    }

    pub fn build(self) -> ClaudeOptions {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_cannot_silently_disappear_in_bare_mode() {
        let hooks =
            ClaudeOptions::builder()
                .env_clear()
                .hook(HookEvent::PreToolUse, None, |_| async {
                    HookOutput::deny("blocked")
                });
        assert!(matches!(
            hooks.clone().bare(true).build().validate(),
            Err(Error::InvalidOption(_))
        ));
        let simple = hooks.env("CLAUDE_CODE_SIMPLE", "1");
        assert!(matches!(
            simple.clone().build().validate(),
            Err(Error::InvalidOption(_))
        ));
        assert!(
            simple
                .env_remove("CLAUDE_CODE_SIMPLE")
                .build()
                .validate()
                .is_ok()
        );
        assert!(
            ClaudeOptions::builder()
                .bare(true)
                .build()
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn options_are_separate_from_the_user_message() {
        let options = ClaudeOptions::builder()
            .model("sonnet")
            .system_prompt("--dangerously-skip-permissions")
            .tools(Vec::<String>::new())
            .permission_mode(PermissionMode::Plan)
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .build();
        let args = options.args();
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-prompt-tool", "stdio"])
        );
        assert!(args.contains(&"--permission-mode=plan".into()));
        assert!(args.contains(&"--tools=".into()));
        assert!(args.contains(&"--system-prompt=--dangerously-skip-permissions".into()));
        assert!(!args.contains(&"--dangerously-skip-permissions".into()));
        assert!(
            !ClaudeOptions::default()
                .args()
                .iter()
                .any(|s| s == "--permission-prompt-tool")
        );
    }
}
