//! Typed Claude Code sandbox settings. Enforcement belongs to the CLI and OS.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Error, Result};

/// Settings are omitted unless supplied. When enabling the sandbox through
/// the SDK, failure to start it is fatal unless explicitly opted out.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fail_if_unavailable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_allow_bash_if_sandboxed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_unsandboxed_commands: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<SandboxNetworkConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<SandboxFilesystemConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_violations: Option<BTreeMap<String, Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_weaker_nested_sandbox: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_nested_user_namespaces: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ripgrep: Option<SandboxRipgrep>,
}

impl SandboxSettings {
    /// Require sandbox startup and keep tool approval checks enabled.
    pub fn enabled() -> Self {
        Self {
            enabled: Some(true),
            ..Self::default()
        }
    }
}

/// Network policy for commands run inside the CLI sandbox.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxNetworkConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denied_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict_allowlist: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_managed_domains_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_local_binding: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_unix_sockets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_all_unix_sockets: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_proxy_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socks_proxy_port: Option<u16>,
}

/// Filesystem rules interpreted by Claude Code on the target OS.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxFilesystemConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_read: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_read: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_write: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_write: Option<Vec<String>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxRipgrep {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

// Keep existing restrictions when adding SDK rules. A command and its
// arguments are one unit, so never merge two ripgrep commands.
fn merge(base: &mut Value, override_value: Value) -> Result<()> {
    match (base, override_value) {
        (Value::Object(map), Value::Object(incoming)) => {
            for (key, value) in incoming {
                if key == "ripgrep" || !map.contains_key(&key) {
                    map.insert(key, value);
                } else {
                    merge(&mut map[&key], value)?;
                }
            }
        }
        (Value::Array(items), Value::Array(incoming)) => {
            for value in incoming {
                if !items.contains(&value) {
                    items.push(value);
                }
            }
        }
        (Value::Bool(current), Value::Bool(value)) => *current = value,
        (Value::Number(current), Value::Number(value)) => *current = value,
        _ => return Err(Error::InvalidOption("conflicting sandbox settings")),
    }
    Ok(())
}

pub(super) fn settings_json(
    settings: Option<&Value>,
    sandbox: Option<&SandboxSettings>,
) -> Result<Option<Value>> {
    if settings.is_none() && sandbox.is_none() {
        return Ok(None);
    }
    let mut settings = settings.cloned().unwrap_or_else(|| json!({}));
    let object = settings
        .as_object_mut()
        .ok_or(Error::InvalidOption("settings must be a JSON object"))?;
    if let Some(config) = sandbox {
        let current = object.entry("sandbox").or_insert_with(|| json!({}));
        merge(current, serde_json::to_value(config)?)?;
    }
    if let Some(block) = object.get_mut("sandbox") {
        let config: SandboxSettings = serde_json::from_value(block.clone())
            .map_err(|_| Error::InvalidOption("invalid sandbox settings"))?;
        if let Some(network) = &config.network
            && (network.http_proxy_port == Some(0) || network.socks_proxy_port == Some(0))
        {
            return Err(Error::InvalidOption("sandbox proxy ports must be positive"));
        }
        if config
            .ripgrep
            .is_some_and(|rg| rg.command.trim().is_empty())
        {
            return Err(Error::InvalidOption(
                "sandbox ripgrep command cannot be empty",
            ));
        }
        if config.enabled == Some(true) {
            block["failIfUnavailable"] = json!(config.fail_if_unavailable.unwrap_or(true));
            block["autoAllowBashIfSandboxed"] =
                json!(config.auto_allow_bash_if_sandboxed.unwrap_or(false));
        }
    }
    Ok(Some(settings))
}
