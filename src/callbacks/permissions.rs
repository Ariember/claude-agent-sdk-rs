//! Strongly typed CLI permission updates (`updatedPermissions`) and
//! `permission_suggestions` parsing for `can_use_tool` and `PermissionRequest`.

use std::fmt;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Error, PermissionMode, Result};

/// Rule action applied by rule-based permission updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionBehavior {
    /// Permit matching tool invocations without prompting.
    Allow,
    /// Block matching tool invocations.
    Deny,
    /// Prompt before executing matching tool invocations.
    Ask,
}

impl PermissionBehavior {
    /// Wire representation used by the Claude Code CLI protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Ask => "ask",
        }
    }
}

impl fmt::Display for PermissionBehavior {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Target scope where the Claude Code CLI applies or persists a permission update.
///
/// The SDK transmits this destination in `updatedPermissions` and never writes
/// settings files directly; the CLI enforces persistence for each scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionUpdateDestination {
    /// Persist to user-level settings (`~/.claude/settings.json`).
    UserSettings,
    /// Persist to shared project settings (`.claude/settings.json`).
    ProjectSettings,
    /// Persist to git-ignored local project settings (`.claude/settings.local.json`).
    LocalSettings,
    /// Apply only to the current CLI session in memory.
    Session,
    /// Apply to the CLI argument permission scope.
    CliArg,
}

impl PermissionUpdateDestination {
    /// Wire representation used by the Claude Code CLI protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserSettings => "userSettings",
            Self::ProjectSettings => "projectSettings",
            Self::LocalSettings => "localSettings",
            Self::Session => "session",
            Self::CliArg => "cliArg",
        }
    }
}

impl fmt::Display for PermissionUpdateDestination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Single tool permission rule (`{ "toolName": ..., "ruleContent"?: ... }`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRuleValue {
    /// Name of the tool matched by this rule (e.g. `"Bash"`, `"Read"`).
    pub tool_name: String,
    /// Optional tool-specific rule content / pattern (e.g. `"git status"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_content: Option<String>,
}

impl PermissionRuleValue {
    /// Creates a rule matching the tool without additional rule content.
    pub fn new(tool_name: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            rule_content: None,
        }
    }

    /// Creates a rule matching the tool with a specific rule content pattern.
    pub fn with_content(tool_name: impl Into<String>, rule_content: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            rule_content: Some(rule_content.into()),
        }
    }

    pub(crate) fn validate(&self) -> std::result::Result<(), &'static str> {
        if self.tool_name.trim().is_empty() {
            return Err("permission rule toolName must not be empty");
        }
        if self.tool_name.chars().any(char::is_control) {
            return Err("permission rule toolName must not contain control characters");
        }
        if let Some(content) = &self.rule_content {
            if content.trim().is_empty() {
                return Err("permission rule ruleContent must not be empty");
            }
            if content.contains('\0') {
                return Err("permission rule ruleContent must not contain NUL bytes");
            }
        }
        Ok(())
    }
}

/// Official CLI permission update sent in `updatedPermissions` or suggested in
/// `permission_suggestions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PermissionUpdate {
    /// Add permission rules to the target destination.
    AddRules {
        rules: Vec<PermissionRuleValue>,
        behavior: PermissionBehavior,
        destination: PermissionUpdateDestination,
    },
    /// Replace all permission rules for `behavior` in the target destination.
    /// An empty `rules` list clears rules for that behavior and destination.
    ReplaceRules {
        rules: Vec<PermissionRuleValue>,
        behavior: PermissionBehavior,
        destination: PermissionUpdateDestination,
    },
    /// Remove matching permission rules from the target destination.
    RemoveRules {
        rules: Vec<PermissionRuleValue>,
        behavior: PermissionBehavior,
        destination: PermissionUpdateDestination,
    },
    /// Change the active or persisted CLI permission mode.
    SetMode {
        mode: PermissionMode,
        destination: PermissionUpdateDestination,
    },
    /// Grant additional directory access in the target destination.
    AddDirectories {
        directories: Vec<String>,
        destination: PermissionUpdateDestination,
    },
    /// Revoke additional directory access in the target destination.
    RemoveDirectories {
        directories: Vec<String>,
        destination: PermissionUpdateDestination,
    },
}

impl PermissionUpdate {
    /// Creates an `addRules` permission update.
    pub fn add_rules(
        rules: impl IntoIterator<Item = PermissionRuleValue>,
        behavior: PermissionBehavior,
        destination: PermissionUpdateDestination,
    ) -> Self {
        Self::AddRules {
            rules: rules.into_iter().collect(),
            behavior,
            destination,
        }
    }

    /// Creates a `replaceRules` permission update.
    pub fn replace_rules(
        rules: impl IntoIterator<Item = PermissionRuleValue>,
        behavior: PermissionBehavior,
        destination: PermissionUpdateDestination,
    ) -> Self {
        Self::ReplaceRules {
            rules: rules.into_iter().collect(),
            behavior,
            destination,
        }
    }

    /// Creates a `removeRules` permission update.
    pub fn remove_rules(
        rules: impl IntoIterator<Item = PermissionRuleValue>,
        behavior: PermissionBehavior,
        destination: PermissionUpdateDestination,
    ) -> Self {
        Self::RemoveRules {
            rules: rules.into_iter().collect(),
            behavior,
            destination,
        }
    }

    /// Creates a `setMode` permission update.
    pub fn set_mode(mode: PermissionMode, destination: PermissionUpdateDestination) -> Self {
        Self::SetMode { mode, destination }
    }

    /// Creates an `addDirectories` permission update.
    pub fn add_directories(
        directories: impl IntoIterator<Item = impl Into<String>>,
        destination: PermissionUpdateDestination,
    ) -> Self {
        Self::AddDirectories {
            directories: directories.into_iter().map(Into::into).collect(),
            destination,
        }
    }

    /// Creates a `removeDirectories` permission update.
    pub fn remove_directories(
        directories: impl IntoIterator<Item = impl Into<String>>,
        destination: PermissionUpdateDestination,
    ) -> Self {
        Self::RemoveDirectories {
            directories: directories.into_iter().map(Into::into).collect(),
            destination,
        }
    }

    /// Wire discriminator (`"type"`), e.g. `"addRules"`.
    pub fn update_type(&self) -> &'static str {
        match self {
            Self::AddRules { .. } => "addRules",
            Self::ReplaceRules { .. } => "replaceRules",
            Self::RemoveRules { .. } => "removeRules",
            Self::SetMode { .. } => "setMode",
            Self::AddDirectories { .. } => "addDirectories",
            Self::RemoveDirectories { .. } => "removeDirectories",
        }
    }

    /// Returns the target CLI persistence destination for this update.
    pub fn destination(&self) -> PermissionUpdateDestination {
        match self {
            Self::AddRules { destination, .. }
            | Self::ReplaceRules { destination, .. }
            | Self::RemoveRules { destination, .. }
            | Self::SetMode { destination, .. }
            | Self::AddDirectories { destination, .. }
            | Self::RemoveDirectories { destination, .. } => *destination,
        }
    }

    /// Returns a copy of this update targeting a different CLI destination.
    pub fn with_destination(mut self, destination: PermissionUpdateDestination) -> Self {
        match &mut self {
            Self::AddRules {
                destination: dst, ..
            }
            | Self::ReplaceRules {
                destination: dst, ..
            }
            | Self::RemoveRules {
                destination: dst, ..
            }
            | Self::SetMode {
                destination: dst, ..
            }
            | Self::AddDirectories {
                destination: dst, ..
            }
            | Self::RemoveDirectories {
                destination: dst, ..
            } => *dst = destination,
        }
        self
    }

    pub(crate) fn validate(&self) -> std::result::Result<(), &'static str> {
        match self {
            Self::AddRules { rules, .. } | Self::RemoveRules { rules, .. } => {
                if rules.is_empty() {
                    return Err("permission rule update must include at least one rule");
                }
                for rule in rules {
                    rule.validate()?;
                }
                Ok(())
            }
            Self::ReplaceRules { rules, .. } => {
                for rule in rules {
                    rule.validate()?;
                }
                Ok(())
            }
            Self::SetMode { .. } => Ok(()),
            Self::AddDirectories { directories, .. }
            | Self::RemoveDirectories { directories, .. } => {
                if directories.is_empty() {
                    return Err("permission directory update must include at least one directory");
                }
                for dir in directories {
                    if dir.trim().is_empty() || dir.contains('\0') {
                        return Err(
                            "permission directory path must not be empty or contain NUL bytes",
                        );
                    }
                }
                Ok(())
            }
        }
    }

    fn is_known_type(kind: &str) -> bool {
        matches!(
            kind,
            "addRules"
                | "replaceRules"
                | "removeRules"
                | "setMode"
                | "addDirectories"
                | "removeDirectories"
        )
    }

    fn decode_known(kind: &str, fields: Map<String, Value>) -> Result<Self> {
        let update = match kind {
            "addRules" => {
                let wire: RulesUpdateWire = serde_json::from_value(Value::Object(fields))
                    .map_err(|_| Error::Protocol("invalid addRules permission update"))?;
                Self::AddRules {
                    rules: wire.rules,
                    behavior: wire.behavior,
                    destination: wire.destination,
                }
            }
            "replaceRules" => {
                let wire: RulesUpdateWire = serde_json::from_value(Value::Object(fields))
                    .map_err(|_| Error::Protocol("invalid replaceRules permission update"))?;
                Self::ReplaceRules {
                    rules: wire.rules,
                    behavior: wire.behavior,
                    destination: wire.destination,
                }
            }
            "removeRules" => {
                let wire: RulesUpdateWire = serde_json::from_value(Value::Object(fields))
                    .map_err(|_| Error::Protocol("invalid removeRules permission update"))?;
                Self::RemoveRules {
                    rules: wire.rules,
                    behavior: wire.behavior,
                    destination: wire.destination,
                }
            }
            "setMode" => {
                let wire: SetModeUpdateWire = serde_json::from_value(Value::Object(fields))
                    .map_err(|_| Error::Protocol("invalid setMode permission update"))?;
                Self::SetMode {
                    mode: wire.mode,
                    destination: wire.destination,
                }
            }
            "addDirectories" => {
                let wire: DirectoriesUpdateWire = serde_json::from_value(Value::Object(fields))
                    .map_err(|_| Error::Protocol("invalid addDirectories permission update"))?;
                Self::AddDirectories {
                    directories: wire.directories,
                    destination: wire.destination,
                }
            }
            "removeDirectories" => {
                let wire: DirectoriesUpdateWire = serde_json::from_value(Value::Object(fields))
                    .map_err(|_| Error::Protocol("invalid removeDirectories permission update"))?;
                Self::RemoveDirectories {
                    directories: wire.directories,
                    destination: wire.destination,
                }
            }
            _ => return Err(Error::Protocol("unknown permission update type")),
        };
        update.validate().map_err(Error::Protocol)?;
        Ok(update)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RulesUpdateWire {
    rules: Vec<PermissionRuleValue>,
    behavior: PermissionBehavior,
    destination: PermissionUpdateDestination,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetModeUpdateWire {
    mode: PermissionMode,
    destination: PermissionUpdateDestination,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectoriesUpdateWire {
    directories: Vec<String>,
    destination: PermissionUpdateDestination,
}

fn extract_typed_object(
    value: Value,
    not_object: &'static str,
    missing_type: &'static str,
) -> Result<(String, Map<String, Value>)> {
    let mut object = match value {
        Value::Object(map) => map,
        _ => return Err(Error::Protocol(not_object)),
    };
    let kind = match object.remove("type") {
        Some(Value::String(name)) if !name.trim().is_empty() => name,
        _ => return Err(Error::Protocol(missing_type)),
    };
    Ok((kind, object))
}

impl TryFrom<Value> for PermissionUpdate {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let (kind, fields) = extract_typed_object(
            value,
            "permission update must be a JSON object",
            "permission update requires a non-empty string type",
        )?;
        Self::decode_known(&kind, fields)
    }
}

impl<'de> Deserialize<'de> for PermissionUpdate {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::try_from(value).map_err(de::Error::custom)
    }
}

/// Forward-compatible payload for unrecognized permission suggestion types.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnknownPermissionSuggestion {
    /// Wire discriminator (`"type"`).
    #[serde(rename = "type")]
    pub kind: String,
    /// Additional unmodeled fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl TryFrom<Value> for UnknownPermissionSuggestion {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let (kind, extra) = extract_typed_object(
            value,
            "permission suggestion must be a JSON object",
            "permission suggestion requires a non-empty string type",
        )?;
        Ok(Self { kind, extra })
    }
}

impl<'de> Deserialize<'de> for UnknownPermissionSuggestion {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::try_from(value).map_err(de::Error::custom)
    }
}

/// A parsed entry from `permission_suggestions`.
///
/// Known official update types decode strictly into [`Self::Update`] and return
/// [`Error::Protocol`] if malformed (never falling back to [`Self::Unknown`]).
/// Unrecognized suggestion types decode losslessly into [`Self::Unknown`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum PermissionSuggestion {
    /// A recognized official CLI permission update.
    Update(PermissionUpdate),
    /// An unrecognized future suggestion preserved verbatim.
    Unknown(UnknownPermissionSuggestion),
}

impl PermissionSuggestion {
    /// Returns the wire discriminator (`"type"`), e.g. `"addRules"`.
    pub fn suggestion_type(&self) -> &str {
        match self {
            Self::Update(update) => update.update_type(),
            Self::Unknown(unknown) => &unknown.kind,
        }
    }

    /// Returns the recognized [`PermissionUpdate`], if this suggestion is known.
    pub fn as_update(&self) -> Option<&PermissionUpdate> {
        match self {
            Self::Update(update) => Some(update),
            Self::Unknown(_) => None,
        }
    }

    /// Consumes this suggestion and returns the recognized [`PermissionUpdate`], if known.
    pub fn into_update(self) -> Option<PermissionUpdate> {
        match self {
            Self::Update(update) => Some(update),
            Self::Unknown(_) => None,
        }
    }
}

impl From<PermissionUpdate> for PermissionSuggestion {
    fn from(update: PermissionUpdate) -> Self {
        Self::Update(update)
    }
}

impl TryFrom<Value> for PermissionSuggestion {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let (kind, fields) = extract_typed_object(
            value,
            "permission suggestion must be a JSON object",
            "permission suggestion requires a non-empty string type",
        )?;
        if PermissionUpdate::is_known_type(&kind) {
            PermissionUpdate::decode_known(&kind, fields).map(Self::Update)
        } else {
            Ok(Self::Unknown(UnknownPermissionSuggestion {
                kind,
                extra: fields,
            }))
        }
    }
}

impl<'de> Deserialize<'de> for PermissionSuggestion {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::try_from(value).map_err(de::Error::custom)
    }
}

pub(crate) fn parse_permission_suggestions(
    raw: Option<&[Value]>,
) -> Result<Vec<PermissionSuggestion>> {
    let Some(items) = raw else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .cloned()
        .map(PermissionSuggestion::try_from)
        .collect()
}

pub(crate) fn parse_permission_updates(raw: Option<&[Value]>) -> Result<Vec<PermissionUpdate>> {
    let Some(items) = raw else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .cloned()
        .map(PermissionUpdate::try_from)
        .collect()
}
