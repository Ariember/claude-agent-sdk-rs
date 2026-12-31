use super::*;
use crate::{CustomTransport, McpServerConfig, sessions::parse_strict_uuid};
use std::io::Write;

const BG_WAIT_ENV: &str = "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS";
const DEFAULT_BG_WAIT_MS: u64 = 600_000;
const MAX_BG_WAIT_MS: u64 = i32::MAX as u64;

/// Delivery of external servers supplied with [`ClaudeOptionsBuilder::external_mcp_server`].
/// Explicit configuration files and in-process servers use their usual paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpServersDelivery {
    /// Keep a private temporary configuration file for the local CLI's lifetime.
    #[default]
    File,
    /// Send over stdin and require the CLI to acknowledge the configuration.
    Initialize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    FirstResult,
    Agents,
    All,
}

#[derive(Default, Clone)]
pub(super) struct Launch {
    background_wait_ceiling: Option<Duration>,
    resume_at: Option<String>,
    drops_turn: Option<String>,
    servers: BTreeMap<String, McpServerConfig>,
    delivery: McpServersDelivery,
    files: Vec<PathBuf>,
    pub(super) extra: Vec<String>,
}

impl ClaudeOptionsBuilder {
    /// Keep reading through background agent/workflow follow-up turns until idle.
    pub fn wait_for_background_agents(mut self, enabled: bool) -> Self {
        self.0.wait = if enabled {
            Wait::Agents
        } else {
            Wait::FirstResult
        };
        self
    }

    /// Also wait for shells, monitors and other long-lived tasks.
    pub fn wait_for_background_tasks(mut self, enabled: bool) -> Self {
        self.0.wait = if enabled {
            Wait::All
        } else {
            Wait::FirstResult
        };
        self
    }

    /// Limit the gap between background turns. Defaults to the child environment's
    /// CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS or ten minutes. Zero disables the limit.
    /// The SDK pauses this timer during a turn, a user decision or a tracked agent.
    /// Explicit values also configure the local CLI, overriding the environment.
    pub fn background_wait_ceiling(mut self, ceiling: Duration) -> Self {
        self.0.launch.background_wait_ceiling = Some(ceiling);
        self
    }

    /// Ask the CLI to skip slash-command and @file expansion on every prompt.
    pub fn verbatim_prompts(mut self, enabled: bool) -> Self {
        self.0.verbatim_prompts = enabled;
        self
    }

    /// Resume through this transcript entry, inclusive.
    pub fn resume_session_at(mut self, message_uuid: impl Into<String>) -> Self {
        self.0.launch.resume_at = Some(message_uuid.into());
        self
    }

    /// Have the CLI refuse truncation if it would discard anything outside
    /// the turn initiated by this prompt. Requires resume_session_at.
    pub fn resume_drops_turn(mut self, prompt_uuid: impl Into<String>) -> Self {
        self.0.launch.drops_turn = Some(prompt_uuid.into());
        self
    }

    /// Configure a trusted stdio, HTTP or SSE server for startup.
    pub fn external_mcp_server(mut self, name: impl Into<String>, server: McpServerConfig) -> Self {
        self.0.launch.servers.insert(name.into(), server);
        self
    }

    pub fn mcp_servers_delivery(mut self, delivery: McpServersDelivery) -> Self {
        self.0.launch.delivery = delivery;
        self
    }

    /// Load a trusted CLI MCP configuration file. Paths are relative to the CLI cwd.
    pub fn mcp_config_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.0.launch.files.push(path.into());
        self
    }

    /// Append trusted CLI options, one --flag or --flag=value per item.
    /// These are process arguments and must not contain secrets.
    pub fn extra_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.0.launch.extra.extend(args.into_iter().map(Into::into));
        self
    }

    /// Limit each inbound and outbound NDJSON frame, excluding the line ending.
    pub fn max_message_bytes(mut self, bytes: usize) -> Self {
        self.0.max_message_bytes = Some(bytes);
        self
    }

    /// Use caller-provided byte streams in place of spawning a CLI process.
    pub fn custom_transport(mut self, transport: CustomTransport) -> Self {
        self.0.custom_transport = Some(transport);
        self
    }

    pub(super) fn configure_wait(&mut self) {
        if self.0.custom_transport.is_none()
            && let Some(ceiling) = self.0.launch.background_wait_ceiling
        {
            self.0.set_env(
                BG_WAIT_ENV.into(),
                Some(ceiling.as_millis().to_string().into()),
            );
        }
        if self.0.needs_session_state() && self.0.custom_transport.is_none() {
            for key in [
                "CLAUDE_CODE_SDK_READS_SESSION_STATE",
                "CLAUDE_CODE_BG_TASKS_REPORT_RUNNING",
            ] {
                if self.0.env_override(key).is_none() {
                    self.0.set_env(key.into(), Some("1".into()));
                }
            }
        }
    }
}

impl ClaudeOptions {
    pub(crate) fn can_reconnect(&self) -> bool {
        !self.await_claim && (self.custom_transport.is_some() || !self.no_session_persistence)
    }

    // These options are materialized into connection-scoped files at startup.
    pub(crate) fn has_temporary_launch_files(&self) -> bool {
        self.session_store.is_some()
            || (self.custom_transport.is_none()
                && !self.launch.servers.is_empty()
                && !self.initialize_mcp())
    }

    pub(crate) fn resume_after_disconnect(mut self, observed: Option<&str>) -> Result<Self> {
        // A custom factory owns the peer and receives its original launch flags.
        if self.custom_transport.is_some() {
            return Ok(self);
        }
        let id = observed
            .or(self.session_id.as_deref())
            .or_else(|| self.resume.as_deref().filter(|_| !self.fork_session))
            .ok_or(Error::InvalidOption(
                "cannot reconnect without a session UUID",
            ))?;
        parse_strict_uuid(id)?;
        // Forking, truncating or resolving "most recent" a second time would
        // reconnect to a different conversation or lose subsequent work.
        self.resume = Some(id.to_owned());
        self.session_id = None;
        self.fork_session = false;
        self.continue_conversation = false;
        self.launch.resume_at = None;
        self.launch.drops_turn = None;
        // A dynamically registered SDK server can now require session state
        // even if no callback was registered on the original launch.
        Ok(ClaudeOptionsBuilder(self).build())
    }

    pub(crate) fn background_wait_ceiling(&self) -> Option<Duration> {
        if let Some(value) = self.launch.background_wait_ceiling {
            return (!value.is_zero()).then_some(value);
        }
        // Match the SDK's fallback for malformed environment values and the
        // maximum delay supported by the CLI's JavaScript timer.
        let ms = self
            .child_env(BG_WAIT_ENV)
            .and_then(|raw| raw.to_str()?.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_BG_WAIT_MS);
        (ms != 0).then(|| Duration::from_millis(ms.min(MAX_BG_WAIT_MS)))
    }

    fn needs_session_state(&self) -> bool {
        self.wait != Wait::FirstResult || self.handlers.needs_bidirectional_input()
    }

    pub(super) fn validate_launch(&self) -> Result<()> {
        if let Some(value) = self.launch.background_wait_ceiling
            && (value > Duration::from_millis(MAX_BG_WAIT_MS)
                || !value.subsec_nanos().is_multiple_of(1_000_000))
        {
            return Err(Error::InvalidOption(
                "background_wait_ceiling must be whole milliseconds in 0..=2147483647",
            ));
        }
        if self.max_message_bytes == Some(0) {
            return Err(Error::InvalidOption("max_message_bytes must be positive"));
        }
        if self.custom_transport.is_some()
            && (self.cli_path.is_some()
                || self.cwd.is_some()
                || !self.inherit_env
                || !self.env.is_empty()
                || self.stderr.is_some()
                || self.session_store.is_some())
        {
            return Err(Error::InvalidOption(
                "custom transports manage their own process and environment and cannot use session mirroring",
            ));
        }
        if self.needs_session_state()
            && self.custom_transport.is_none()
            && [
                "CLAUDE_CODE_SDK_READS_SESSION_STATE",
                "CLAUDE_CODE_BG_TASKS_REPORT_RUNNING",
            ]
            .iter()
            .any(|key| !self.child_env(key).as_deref().is_some_and(is_env_truthy))
        {
            return Err(Error::InvalidOption(
                "background waiting requires session state and task reporting",
            ));
        }
        let launch = &self.launch;
        if let Some(at) = &launch.resume_at {
            if self.resume.is_none() {
                return Err(Error::InvalidOption("resume_session_at requires resume"));
            }
            parse_strict_uuid(at)?;
        }
        if let Some(turn) = &launch.drops_turn {
            if launch.resume_at.is_none() {
                return Err(Error::InvalidOption(
                    "resume_drops_turn requires resume_session_at",
                ));
            }
            parse_strict_uuid(turn)?;
        }
        for arg in &launch.extra {
            let key = arg.split_once('=').map_or(arg.as_str(), |(key, _)| key);
            if arg.contains('\0')
                || !key.strip_prefix("--").is_some_and(|s| {
                    s.starts_with(|c: char| c.is_ascii_alphabetic())
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                })
            {
                return Err(Error::InvalidOption("expected --flag or --flag=value"));
            }
            if matches!(
                key,
                "--print"
                    | "--verbose"
                    | "--input-format"
                    | "--output-format"
                    | "--permission-prompt-tool"
                    | "--permission-prompts"
                    | "--mcp-config"
                    | "--settings"
                    | "--initialize-fields"
                    | "--await-initialize"
                    | "--managed-settings"
                    | "--managed-settings-in-initialize"
                    | "--system-prompt"
                    | "--system-prompt-file"
                    | "--await-claim"
                    | "--bare"
                    | "--session-mirror"
                    | "--continue"
                    | "--resume"
                    | "--session-id"
                    | "--resume-session-at"
                    | "--resume-drops-turn"
                    | "--fork-session"
                    | "--no-session-persistence"
                    | "--sdk-url"
            ) {
                return Err(Error::InvalidOption(
                    "extra argument conflicts with SDK-managed options",
                ));
            }
        }
        for path in &launch.files {
            if path.to_str().is_none_or(|s| {
                s.trim().is_empty()
                    || s.starts_with('-')
                    || s.trim_start().starts_with('{')
                    || s.contains('\0')
            }) {
                return Err(Error::InvalidOption("invalid MCP configuration path"));
            }
        }
        self.external_servers()?;
        Ok(())
    }

    pub(super) fn initialize_mcp(&self) -> bool {
        self.launch.delivery == McpServersDelivery::Initialize && !self.launch.servers.is_empty()
    }

    pub(super) fn external_servers(&self) -> Result<serde_json::Map<String, Value>> {
        let mut handlers = self.handlers.clone();
        self.launch
            .servers
            .iter()
            .map(|(name, config)| {
                if config.is_sdk() {
                    return Err(Error::InvalidOption("use sdk_mcp_server for SDK servers"));
                }
                Ok((name.clone(), config.clone().prepare(name, &mut handlers)?))
            })
            .collect()
    }

    // Keep credentials in external MCP headers and env out of the process list.
    // Retain the file for lazy CLI connection/reconnection as well as startup.
    pub(crate) fn prepare_mcp(&mut self) -> Result<Option<tempfile::NamedTempFile>> {
        if self.launch.servers.is_empty()
            || self.custom_transport.is_some()
            || self.initialize_mcp()
        {
            return Ok(None);
        }
        let mut file = tempfile::Builder::new().suffix(".json").tempfile()?;
        serde_json::to_writer(&mut file, &json!({"mcpServers": self.external_servers()?}))?;
        file.flush()?;
        let path = std::path::absolute(file.path())?;
        if path.to_str().is_none() {
            return Err(Error::InvalidOption("MCP temporary path must be UTF-8"));
        }
        self.launch.files.push(path);
        self.launch.servers.clear();
        Ok(Some(file))
    }

    pub(super) fn launch_args(&self, args: &mut Vec<String>) {
        for (flag, value) in [
            ("--resume-session-at", &self.launch.resume_at),
            ("--resume-drops-turn", &self.launch.drops_turn),
        ] {
            if let Some(value) = value {
                args.push(format!("{flag}={value}"));
            }
        }
        args.extend_from_slice(&self.launch.extra);
        let mut servers = if self.initialize_mcp() {
            serde_json::Map::new()
        } else {
            self.external_servers().expect("validated MCP servers")
        };
        for name in self.handlers.servers.keys() {
            servers.insert(name.clone(), json!({"type":"sdk", "name":name}));
        }
        if !servers.is_empty() || !self.launch.files.is_empty() {
            args.push("--mcp-config".into());
            args.extend(
                self.launch
                    .files
                    .iter()
                    .map(|path| path.display().to_string()),
            );
            if !servers.is_empty() {
                args.push(json!({"mcpServers": servers}).to_string());
            }
        }
    }
}
