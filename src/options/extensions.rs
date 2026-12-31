#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ClaudeOptions, ClaudeOptionsBuilder, SandboxSettings, sandbox::settings_json};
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
    skills: Option<Skills>,
    plugins: Vec<PathBuf>,
    add_dirs: Vec<PathBuf>,
    sources: Option<Vec<SettingSource>>,
    settings: Option<Value>,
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
    pub(super) fn validate(&self) -> Result<()> {
        if let Some(name) = &self.agent {
            validate_agent_name(name)?;
        }
        for (name, definition) in &self.agents {
            validate_agent_name(name)?;
            definition.validate()?;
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
        settings_json(self.settings.as_ref(), self.sandbox.as_ref())?;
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

    pub(super) fn args(&self, args: &mut Vec<String>, allowed: &[String]) {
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
        if let Some(settings) = settings_json(self.settings.as_ref(), self.sandbox.as_ref())
            .expect("settings validated before spawn")
        {
            args.push(format!("--settings={settings}"));
        }
        if let Some(sources) = &self.sources {
            let names: Vec<_> = sources.iter().map(|source| source.as_str()).collect();
            args.push(format!("--setting-sources={}", names.join(",")));
        } else if self.skills.is_some() {
            args.push("--setting-sources=user,project".into());
        }
        let mut allowed = allowed.to_vec();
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

    /// Grant Skill(name) for these exact names. Defaults discovery to the user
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

    /// Merge typed sandbox rules over inline settings, preserving existing lists.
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
