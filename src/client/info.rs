//! Typed views of the last successful initialization. Decode each field
//! independently so an older or extended response remains usable.

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::ClaudeClient;
use crate::{AgentInfo, Effort, Error, Result, SlashCommand};

/// A selectable model, including capabilities advertised by the CLI.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub value: String,
    #[serde(alias = "resolved_model")]
    pub resolved_model: Option<String>,
    #[serde(alias = "display_name")]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(alias = "supports_effort")]
    pub supports_effort: Option<bool>,
    #[serde(alias = "supported_effort_levels")]
    pub supported_effort_levels: Option<Vec<Effort>>,
    #[serde(alias = "supports_adaptive_thinking")]
    pub supports_adaptive_thinking: Option<bool>,
    #[serde(alias = "supports_fast_mode")]
    pub supports_fast_mode: Option<bool>,
    #[serde(alias = "supports_auto_mode")]
    pub supports_auto_mode: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Private account metadata. Third-party providers may report only the backend.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfo {
    pub email: Option<String>,
    pub organization: Option<String>,
    #[serde(alias = "subscription_type")]
    pub subscription_type: Option<String>,
    #[serde(alias = "token_source")]
    pub token_source: Option<String>,
    #[serde(alias = "api_key_source")]
    pub api_key_source: Option<String>,
    #[serde(alias = "api_provider")]
    pub api_provider: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for AccountInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountInfo(<redacted>)")
    }
}

impl ClaudeClient {
    fn init_field<T: DeserializeOwned>(&self, field: &str, error: &'static str) -> Result<T> {
        let refreshed = self.0.latest_init.read().expect("initialization poisoned");
        let init = refreshed
            .as_ref()
            .unwrap_or_else(|| self.initialize_response());
        T::deserialize(&init[field]).map_err(|_| Error::Protocol(error))
    }

    /// Selectable models from the most recent successful initialization.
    pub fn supported_models(&self) -> Result<Vec<ModelInfo>> {
        self.init_field("models", "missing or invalid initialization models")
    }

    /// Slash commands from the most recent successful initialization.
    pub fn supported_commands(&self) -> Result<Vec<SlashCommand>> {
        self.init_field("commands", "missing or invalid initialization commands")
    }

    /// Subagents from the most recent successful initialization.
    pub fn supported_agents(&self) -> Result<Vec<AgentInfo>> {
        self.init_field("agents", "missing or invalid initialization agents")
    }

    /// Whether the peer applied the hooks in the latest successful initialize.
    /// A remote peer can ignore hooks on reinitialization. Older peers may omit
    /// this receipt, in which case the result is `None`.
    pub fn hooks_applied(&self) -> Result<Option<bool>> {
        self.init_field("hooks_applied", "invalid hooks_applied receipt")
    }

    /// Account data from the last successful initialization, if disclosed.
    pub fn account_info(&self) -> Result<Option<AccountInfo>> {
        self.init_field("account", "invalid initialization account")
    }
}
