#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    ClaudeOptions, ClaudeOptionsBuilder, SandboxSettings, SystemPrompt,
    sandbox::settings_json_with_home, settings_file,
};
use crate::{AgentDefinition, Error, Result};

/// The CLI configuration scopes consulted for settings, skills and agents.
/// An explicitly empty list disables these scopes, not managed policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingSource {
    User,
    Project,
    Local,
}

impl SettingSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }
}

/// Delivery of inline settings and managed policy. An unmerged file is always
/// passed as a path. When merging a file with sandbox rules, the default is
/// [`Initialize`](Self::Initialize) to keep file contents off the command line.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SettingsDelivery {
    /// Compatible with older CLIs. Never put secrets on the command line.
    #[default]
    Argv,
    /// Send over stdin and fail the handshake unless the CLI confirms delivery.
    Initialize,
}

#[derive(Clone)]
enum Skills {
    All,
    Named(Vec<String>),
}

#[derive(Clone, Default)]
pub(crate) struct Extensions {
    pub agent: Option<String>,
    pub agents: BTreeMap<String, AgentDefinition>,
    forward_subagent_text: bool,
    pub per_task_stop_affordance: bool,
    tool_aliases: BTreeMap<String, String>,
    skills: Option<Skills>,
    plugins: Vec<PathBuf>,
    add_dirs: Vec<PathBuf>,
    sources: Option<Vec<SettingSource>>,
    settings: Option<Value>,
    settings_file: Option<PathBuf>,
    managed_settings: Option<Value>,
    delivery: Option<SettingsDelivery>,
    pub exclude_dynamic_sections: Option<bool>,
    system_prompt_snapshot: Option<bool>,
    sandbox: Option<SandboxSettings>,
    fallback_model: Option<String>,
    task_budget: Option<u64>,
    betas: Vec<String>,
    name: Option<String>,
}

pub(crate) fn validate_agent_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name || name.chars().any(char::is_control) {
        return Err(Error::InvalidOption("invalid agent name"));
    }
    Ok(())
}

pub(crate) fn validate_skill(name: &str) -> Result<()> {
    // A skill name is embedded in a tool permission rule. Never let a
    // delimiter, escape or expansion turn it into a second or broader grant.
    if name.is_empty()
        || name.trim() != name
        || name.contains(['(', ')', ',', '*', '\\', '/', '\u{feff}'])
        || name.chars().any(char::is_control)
    {
        return Err(Error::InvalidOption(
            "expected an exact skill name or plugin:skill",
        ));
    }
    Ok(())
}

impl Extensions {
    fn settings_json(&self, options: &ClaudeOptions) -> Result<Option<Value>> {
        settings_json_with_home(
            self.settings.as_ref(),
            self.sandbox.as_ref(),
            &options.sandbox_home(),
        )
    }

    pub(super) fn validate(&self, options: &ClaudeOptions) -> Result<()> {
        if let Some(name) = &self.agent {
            validate_agent_name(name)?;
        }
        for (name, definition) in &self.agents {
            validate_agent_name(name)?;
            definition.validate()?;
        }
        for name in self.tool_aliases.keys().chain(self.tool_aliases.values()) {
            if name.is_empty() || name.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(Error::InvalidOption("invalid tool alias name or target"));
            }
        }
        if let Some(Skills::Named(names)) = &self.skills {
            for name in names {
                validate_skill(name)?;
            }
        }
        for path in self.plugins.iter().chain(&self.add_dirs) {
            if path
                .to_str()
                .is_none_or(|s| s.trim().is_empty() || s.contains('\0'))
            {
                return Err(Error::InvalidOption(
                    "invalid plugin or additional directory path",
                ));
            }
        }
        if let Some(path) = &self.settings_file {
            if self.settings.is_some() {
                return Err(Error::InvalidOption(
                    "settings_file conflicts with inline settings",
                ));
            }
            if path.to_str().is_none_or(|s| {
                s.trim().is_empty() || s.trim_start().starts_with('{') || s.contains('\0')
            }) {
                return Err(Error::InvalidOption("invalid settings file path"));
            }
        }
        if self
            .managed_settings
            .as_ref()
            .is_some_and(|v| !v.is_object())
        {
            return Err(Error::InvalidOption(
                "managed settings must be a JSON object",
            ));
        }
        self.settings_json(options)?;
        if let Some(models) = &self.fallback_model
            && models
                .split(',')
                .any(|model| model.is_empty() || model.chars().any(char::is_whitespace))
        {
            return Err(Error::InvalidOption("invalid fallback model list"));
        }
        // The CLI parses this value as a JavaScript number.
        if self
            .task_budget
            .is_some_and(|n| !(1..=9_007_199_254_740_991).contains(&n))
        {
            return Err(Error::InvalidOption(
                "task budget must be a positive safe integer",
            ));
        }
        if self.betas.iter().any(|name| {
            name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        }) {
            return Err(Error::InvalidOption("invalid beta identifier"));
        }
        if self
            .name
            .as_ref()
            .is_some_and(|s| s.trim().is_empty() || s.contains('\0'))
        {
            return Err(Error::InvalidOption("invalid session name"));
        }
        Ok(())
    }

    pub(crate) fn initialize_fields(&self, options: &ClaudeOptions) -> Result<Map<String, Value>> {
        let mut fields = Map::new();
        if options.initialize_mcp() {
            fields.insert(
                "mcpServers".into(),
                Value::Object(options.external_servers()?),
            );
        }
        if let Some(SystemPrompt::Blocks(blocks)) = &options.system_prompt {
            fields.insert("systemPrompt".into(), json!(blocks));
        }
        if !self.agents.is_empty() {
            fields.insert("agents".into(), serde_json::to_value(&self.agents)?);
        }
        if !self.tool_aliases.is_empty() {
            fields.insert("toolAliases".into(), json!(self.tool_aliases));
        }
        if let Some(Skills::Named(names)) = &self.skills {
            fields.insert("skills".into(), json!(names));
        }
        for (key, value) in [
            ("excludeDynamicSections", self.exclude_dynamic_sections),
            ("systemPromptSnapshot", self.system_prompt_snapshot),
            (
                "perTaskStopAffordance",
                self.per_task_stop_affordance.then_some(true),
            ),
            (
                "forwardSubagentText",
                self.forward_subagent_text.then_some(true),
            ),
        ] {
            if let Some(value) = value {
                fields.insert(key.into(), value.into());
            }
        }
        if self.delivery == Some(SettingsDelivery::Initialize) {
            if let Some(settings) = self.settings_json(options)? {
                fields.insert("settings".into(), settings);
            }
            if let Some(settings) = &self.managed_settings {
                fields.insert("managedSettings".into(), settings.clone());
            }
        }
        Ok(fields)
    }

    pub(super) fn args(&self, args: &mut Vec<String>, options: &ClaudeOptions) {
        for (flag, value) in [
            ("--fallback-model", self.fallback_model.as_deref()),
            ("--agent", self.agent.as_deref()),
            ("--name", self.name.as_deref()),
        ] {
            if let Some(value) = value {
                args.push(format!("{flag}={value}"));
            }
        }
        if self.forward_subagent_text {
            args.push("--forward-subagent-text".into());
        }
        if let Some(total) = self.task_budget {
            args.push(format!("--task-budget={total}"));
        }
        if !self.betas.is_empty() {
            args.push(format!("--betas={}", self.betas.join(",")));
        }
        for (flag, paths) in [
            ("--plugin-dir", &self.plugins),
            ("--add-dir", &self.add_dirs),
        ] {
            for path in paths {
                args.push(format!("{flag}={}", path.display()));
            }
        }
        if options.initialize_mcp()
            || (self.delivery == Some(SettingsDelivery::Initialize)
                && (self.settings.is_some()
                    || self.sandbox.is_some()
                    || self.managed_settings.is_some()))
        {
            args.push("--await-initialize".into());
        }
        if let Some(path) = &self.settings_file {
            args.push(format!("--settings={}", path.display()));
        } else if self.settings.is_some() || self.sandbox.is_some() {
            match self.delivery.unwrap_or_default() {
                SettingsDelivery::Initialize => args.push("--initialize-fields=settings".into()),
                SettingsDelivery::Argv => {
                    let settings = self
                        .settings_json(options)
                        .expect("validated settings")
                        .expect("inline settings");
                    args.push(format!("--settings={settings}"));
                }
            }
        }
        if let Some(settings) = &self.managed_settings {
            args.push(match self.delivery.unwrap_or_default() {
                SettingsDelivery::Initialize => "--managed-settings-in-initialize".into(),
                SettingsDelivery::Argv => format!("--managed-settings={settings}"),
            });
        }
        if let Some(sources) = &self.sources {
            let names: Vec<_> = sources.iter().map(|source| source.as_str()).collect();
            args.push(format!("--setting-sources={}", names.join(",")));
        } else if self.skills.is_some() {
            args.push("--setting-sources=user,project".into());
        }
        let mut allowed = options.allowed_tools.clone();
        let mut grant = |rule| {
            if !allowed.contains(&rule) {
                allowed.push(rule);
            }
        };
        match &self.skills {
            Some(Skills::All) => grant("Skill".into()),
            Some(Skills::Named(names)) => {
                for name in names {
                    grant(format!("Skill({name})"));
                }
            }
            None => {}
        }
        if !allowed.is_empty() {
            args.push(format!("--allowedTools={}", allowed.join(",")));
        }
    }
}

impl ClaudeOptions {
    fn sandbox_home(&self) -> String {
        let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        self.child_env(variable)
            .filter(|path| !path.is_empty())
            .or_else(|| std::env::home_dir().map(PathBuf::into_os_string))
            .unwrap_or_else(|| "~".into())
            .to_string_lossy()
            .into_owned()
    }

    /// Prepare the file once so argv, initialize and reinitialization all
    /// reflect the same policy even if the source changes during launch.
    pub(crate) fn prepare_settings(&mut self) -> Result<()> {
        let (Some(path), Some(sandbox)) =
            (&self.extensions.settings_file, &self.extensions.sandbox)
        else {
            return Ok(());
        };
        let (base, file) = settings_file::read(self, path, sandbox)?;
        let mut settings =
            settings_json_with_home(Some(&base), Some(sandbox), &self.sandbox_home())?
                .expect("merged settings");
        settings_file::protect(self, &mut settings, &file)?;
        self.extensions.settings = Some(settings);
        self.extensions.settings_file = None;
        self.extensions.sandbox = None;
        self.extensions
            .delivery
            .get_or_insert(SettingsDelivery::Initialize);
        Ok(())
    }

    pub(crate) fn validate_parallel_run(&self) -> Result<()> {
        self.validate()?;
        if self.session_id.is_some() || self.resume.is_some() || self.continue_conversation {
            return Err(Error::InvalidOption(
                "parallel agents require fresh session IDs",
            ));
        }
        if self.extensions.agent.is_some() {
            return Err(Error::InvalidOption("select the agent on each AgentTask"));
        }
        Ok(())
    }
}

impl ClaudeOptionsBuilder {
    /// Select the main agent, either defined here or already known to the CLI.
    pub fn agent(mut self, name: impl Into<String>) -> Self {
        self.0.extensions.agent = Some(name.into());
        self
    }

    /// Add or replace one agent available to the CLI's Agent tool.
    pub fn define_agent(mut self, name: impl Into<String>, agent: AgentDefinition) -> Self {
        self.0.extensions.agents.insert(name.into(), agent);
        self
    }

    /// Replace the set of programmatically defined agents.
    pub fn agents(
        mut self,
        agents: impl IntoIterator<Item = (impl Into<String>, AgentDefinition)>,
    ) -> Self {
        self.0.extensions.agents = agents
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect();
        self
    }

    /// Include subagent text and thinking with a parent_tool_use_id.
    pub fn forward_subagent_text(mut self, enabled: bool) -> Self {
        self.0.extensions.forward_subagent_text = enabled;
        self
    }

    /// Declare that this interactive host lets users stop individual tasks
    /// through `ClaudeClient::stop_task`. An interrupt can then spare background
    /// agents and workflows while input is open. Defaults to false.
    pub fn per_task_stop_affordance(mut self, enabled: bool) -> Self {
        self.0.extensions.per_task_stop_affordance = enabled;
        self
    }

    /// Replace the CLI's single-hop name redirects for model-emitted tool calls.
    /// Aliases do not grant permission or block direct calls by the CLI itself.
    pub fn tool_aliases(
        mut self,
        aliases: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        self.0.extensions.tool_aliases = aliases
            .into_iter()
            .map(|(name, target)| (name.into(), target.into()))
            .collect();
        self
    }

    /// Filter main-session skills and grant Skill(name). Defaults discovery to the user
    /// and project settings unless setting_sources is supplied explicitly.
    pub fn skills(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.0.extensions.skills = Some(Skills::Named(names.into_iter().map(Into::into).collect()));
        self
    }

    /// Preapprove the Skill tool for every discovered skill.
    pub fn all_skills(mut self) -> Self {
        self.0.extensions.skills = Some(Skills::All);
        self
    }

    /// Load one trusted plugin directory or local zip file. Repeat to add more.
    pub fn plugin_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.0.extensions.plugins.push(path.into());
        self
    }

    /// Grant the CLI access to another directory. Repeat to add more.
    pub fn add_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.0.extensions.add_dirs.push(path.into());
        self
    }

    /// Restrict the CLI to these optional settings scopes.
    pub fn setting_sources(mut self, sources: impl IntoIterator<Item = SettingSource>) -> Self {
        self.0.extensions.sources = Some(sources.into_iter().collect());
        self
    }

    /// Pass an inline JSON settings object. Never include secrets in arguments.
    pub fn settings(mut self, settings: Value) -> Self {
        self.0.extensions.settings = Some(settings);
        self
    }

    /// Load a CLI settings file relative to the CLI cwd. Mutually exclusive
    /// with inline settings. When used with `sandbox`, the SDK reads the file
    /// and sends merged settings over stdin unless delivery is explicit.
    pub fn settings_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.0.extensions.settings_file = Some(path.into());
        self
    }

    /// Supply restrictive parent policy. Filtering and precedence belong to the CLI.
    pub fn managed_settings(mut self, settings: Value) -> Self {
        self.0.extensions.managed_settings = Some(settings);
        self
    }

    pub fn settings_delivery(mut self, delivery: SettingsDelivery) -> Self {
        self.0.extensions.delivery = Some(delivery);
        self
    }

    /// Move per-user context out of the Claude Code preset's cached prefix.
    pub fn exclude_dynamic_sections(mut self, enabled: bool) -> Self {
        self.0.extensions.exclude_dynamic_sections = Some(enabled);
        self
    }

    /// Control reuse of the rendered system prompt on CLIs supporting snapshots.
    pub fn system_prompt_snapshot(mut self, enabled: bool) -> Self {
        self.0.extensions.system_prompt_snapshot = Some(enabled);
        self
    }

    /// Merge typed sandbox rules over inline settings or a settings file.
    pub fn sandbox(mut self, sandbox: SandboxSettings) -> Self {
        self.0.extensions.sandbox = Some(sandbox);
        self
    }

    /// A model or ordered comma-separated list used when the primary model is unavailable.
    pub fn fallback_model(mut self, model: impl Into<String>) -> Self {
        self.0.extensions.fallback_model = Some(model.into());
        self
    }

    /// Ask a supporting model to pace the task against a total token budget.
    /// This is not an enforced spending limit.
    pub fn task_budget(mut self, tokens: u64) -> Self {
        self.0.extensions.task_budget = Some(tokens);
        self
    }

    /// Request the named API beta features on supported providers.
    pub fn betas(mut self, betas: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.0.extensions.betas = betas.into_iter().map(Into::into).collect();
        self
    }

    /// Assign a visible name when the session starts.
    pub fn session_name(mut self, name: impl Into<String>) -> Self {
        self.0.extensions.name = Some(name.into());
        self
    }
}
