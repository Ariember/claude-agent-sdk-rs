//! Strongly typed MCP elicitation callback request and response types.

use std::fmt;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Mode of an MCP elicitation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElicitationMode {
    /// Structured form input described by `requested_schema`.
    Form,
    /// Browser-based authorization or out-of-band URL interaction.
    Url,
}

impl ElicitationMode {
    /// Wire representation used by the Claude Code CLI protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Form => "form",
            Self::Url => "url",
        }
    }
}

impl fmt::Display for ElicitationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Incoming control request for MCP user input (`subtype = "elicitation"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationRequest {
    /// Name of the MCP server requesting user input (`mcp_server_name` on the wire).
    #[serde(alias = "serverName")]
    pub mcp_server_name: String,
    /// Message to display to the user.
    pub message: String,
    /// Elicitation mode (`"form"` or `"url"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ElicitationMode>,
    /// URL to open when `mode` is [`ElicitationMode::Url`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Correlates URL elicitations with `elicitation_complete` system messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,
    /// JSON Schema for requested form fields when `mode` is [`ElicitationMode::Form`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_json_object"
    )]
    pub requested_schema: Option<Value>,
    /// Top-level `requested_schema.properties` key order as emitted by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property_order: Option<Vec<String>>,
    /// Optional permission-display title from `_meta["anthropic/permissionDisplay"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional short label from `_meta["anthropic/permissionDisplay"].displayName`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional subtitle from `_meta["anthropic/permissionDisplay"].description`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Additional unmodeled protocol fields (such as `subtype`).
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl ElicitationRequest {
    /// The outer control request ID, stable across redeliveries.
    pub fn request_id(&self) -> Option<&str> {
        self.extra.get("request_id").and_then(Value::as_str)
    }

    /// Returns the name of the MCP server requesting elicitation.
    pub fn server_name(&self) -> &str {
        &self.mcp_server_name
    }
}

fn deserialize_optional_json_object<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(obj @ Value::Object(_)) => Ok(Some(obj)),
        Some(_) => Err(de::Error::custom(
            "expected a JSON object for `requested_schema`",
        )),
    }
}

/// User action returned in an MCP [`ElicitationResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}

impl ElicitationAction {
    /// Wire representation used by the MCP and Claude Code protocols.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Decline => "decline",
            Self::Cancel => "cancel",
        }
    }
}

impl fmt::Display for ElicitationAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Response returned from an `on_elicitation` callback or elicitation hook.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationResult {
    /// Whether the user accepted, declined, or cancelled the elicitation.
    pub action: ElicitationAction,
    /// Optional form values (must be a JSON object and only valid with `Accept`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
}

impl ElicitationResult {
    /// Accepts an elicitation without form content (e.g., URL mode).
    pub fn accept() -> Self {
        Self {
            action: ElicitationAction::Accept,
            content: None,
        }
    }

    /// Accepts a form elicitation with a JSON object payload.
    pub fn accept_with_content(content: Value) -> Self {
        Self {
            action: ElicitationAction::Accept,
            content: Some(content),
        }
    }

    /// Declines the elicitation request.
    pub fn decline() -> Self {
        Self {
            action: ElicitationAction::Decline,
            content: None,
        }
    }

    /// Cancels the elicitation request.
    pub fn cancel() -> Self {
        Self {
            action: ElicitationAction::Cancel,
            content: None,
        }
    }

    pub(crate) fn into_wire(self) -> Result<Value, &'static str> {
        let mut obj = Map::new();
        obj.insert(
            "action".to_owned(),
            Value::String(self.action.as_str().to_owned()),
        );
        if let Some(content) = self.content {
            if self.action != ElicitationAction::Accept {
                return Err("elicitation content is only allowed when action is accept");
            }
            if !content.is_object() {
                return Err("elicitation content must be a JSON object");
            }
            obj.insert("content".to_owned(), content);
        }
        Ok(Value::Object(obj))
    }
}
