//! Strongly-typed Claude Code CLI stream messages and content blocks.

macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$vmeta:meta])*
                $variant:ident => $wire:literal,
            )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum $name {
            $(
                $(#[$vmeta])*
                $variant,
            )+
            /// Forward-compatible unrecognized wire value preserved verbatim.
            Other(String),
        }

        impl $name {
            /// Returns the wire string representation.
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)+
                    Self::Other(value) => value.as_str(),
                }
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                match value {
                    $($wire => Self::$variant,)+
                    other => Self::Other(other.to_owned()),
                }
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                match value.as_str() {
                    $($wire => Self::$variant,)+
                    _ => Self::Other(value),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let raw = String::deserialize(deserializer)?;
                Ok(Self::from(raw))
            }
        }
    };
}

pub(crate) use string_enum;

mod events;
mod system;
#[cfg(test)]
mod tests;
mod usage;

use std::fmt;

use serde::de::{self, DeserializeOwned, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

pub use events::*;
pub use system::*;
pub use usage::*;

/// Top-level message frame emitted by the Claude Code CLI stream protocol.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// System lifecycle or status frame (`type = "system"`).
    System(SystemMessage),
    /// Assistant response frame (`type = "assistant"`).
    Assistant(AssistantMessage),
    /// User or tool-result input frame (`type = "user"`).
    User(UserMessage),
    /// Raw streaming API event frame (`type = "stream_event"`).
    StreamEvent(StreamEvent),
    /// Terminal turn/query result frame (`type = "result"`).
    Result(ResultMessage),
    /// Rate limit status update frame (`type = "rate_limit_event"`).
    RateLimitEvent(RateLimitEvent),
    /// Conversation reset frame (`type = "conversation_reset"`).
    ConversationReset(ConversationResetMessage),
    /// Periodic progress frame for an active tool call (`type = "tool_progress"`).
    ToolProgress(ToolProgressMessage),
    /// Summary of preceding tool calls (`type = "tool_use_summary"`).
    ToolUseSummary(ToolUseSummaryMessage),
    /// Authentication status frame (`type = "auth_status"`).
    AuthStatus(AuthStatusMessage),
    /// Follow-up prompt suggestion frame (`type = "prompt_suggestion"`).
    PromptSuggestion(PromptSuggestionMessage),
    /// Unrecognized frame type preserved verbatim.
    #[serde(untagged)]
    Unknown(Value),
}

impl Message {
    /// Returns `true` if this message is a terminal [`ResultMessage`].
    pub fn is_result(&self) -> bool {
        matches!(self, Self::Result(_))
    }

    /// Returns the first text block content (for assistant/user messages) or
    /// the `result` string (for result messages).
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Assistant(msg) => msg.text(),
            Self::User(msg) => msg.message.content.text(),
            Self::Result(msg) => msg.result.as_deref(),
            Self::System(_)
            | Self::StreamEvent(_)
            | Self::RateLimitEvent(_)
            | Self::ConversationReset(_)
            | Self::ToolProgress(_)
            | Self::ToolUseSummary(_)
            | Self::AuthStatus(_)
            | Self::PromptSuggestion(_)
            | Self::Unknown(_) => None,
        }
    }

    /// Returns the `session_id` associated with this message frame, if present.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::System(msg) => msg.session_id.as_deref(),
            Self::Assistant(msg) => msg.session_id.as_deref(),
            Self::User(msg) => msg.session_id.as_deref(),
            Self::StreamEvent(msg) => msg.session_id.as_deref(),
            Self::Result(msg) => Some(msg.session_id.as_str()),
            Self::RateLimitEvent(msg) => msg.session_id.as_deref(),
            Self::ConversationReset(msg) => msg.session_id.as_deref(),
            Self::ToolProgress(msg) => msg.session_id.as_deref(),
            Self::ToolUseSummary(msg) => msg.session_id.as_deref(),
            Self::AuthStatus(msg) => msg.session_id.as_deref(),
            Self::PromptSuggestion(msg) => msg.session_id.as_deref(),
            Self::Unknown(value) => value.get("session_id").and_then(Value::as_str),
        }
    }
}

/// System message frame (`type = "system"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemMessage {
    pub subtype: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SystemMessage {
    /// Task identifier in a background task event, for use with
    /// [`ClaudeClient::stop_task`](crate::ClaudeClient::stop_task).
    pub fn task_id(&self) -> Option<&str> {
        self.extra
            .get("task_id")?
            .as_str()
            .filter(|id| !id.trim().is_empty())
    }

    /// Returns the event `uuid` field, if present and a string.
    pub fn uuid(&self) -> Option<&str> {
        self.extra.get("uuid").and_then(Value::as_str)
    }

    /// Parses this system message into a strongly-typed [`SystemEvent`].
    ///
    /// Known subtypes validate their expected schema and fail with
    /// [`crate::Error::Protocol`] without leaking untrusted frame contents.
    /// Unrecognized subtypes decode into [`SystemEvent::Unknown`].
    pub fn typed(&self) -> crate::Result<SystemEvent> {
        SystemEvent::try_from(self)
    }
}

/// Assistant message frame (`type = "assistant"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub message: AssistantMessageBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl AssistantMessage {
    /// Returns the text of the first [`ContentBlock::Text`] block, if any.
    pub fn text(&self) -> Option<&str> {
        first_text_block(&self.message.content)
    }
}

/// Nested `message` object inside an [`AssistantMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessageBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default = "default_assistant_role")]
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// User message frame (`type = "user"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub message: UserMessageBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl UserMessage {
    /// The UUID of a replayed top-level prompt, suitable for file rewind
    /// when checkpointing is enabled. Tool results have their own UUIDs.
    pub fn checkpoint_id(&self) -> Option<&str> {
        if self.extra.get("isReplay") != Some(&Value::Bool(true))
            || self.parent_tool_use_id.is_some()
            || self.tool_use_result.is_some()
            || matches!(&self.message.content, UserContent::Blocks(blocks)
                if blocks.iter().any(|b| matches!(b, ContentBlock::ToolResult { .. })))
        {
            return None;
        }
        self.uuid.as_deref().filter(|id| !id.trim().is_empty())
    }
}

/// Nested `message` object inside a [`UserMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessageBody {
    #[serde(default = "default_user_role")]
    pub role: String,
    pub content: UserContent,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Content payload that may be either a plain string or an array of [`ContentBlock`]s.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

/// Content payload inside a [`ContentBlock::ToolResult`] block.
pub type ToolResultContent = UserContent;

impl UserContent {
    /// Returns the plain text string, or the text of the first [`ContentBlock::Text`] block.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            Self::Blocks(blocks) => first_text_block(blocks),
        }
    }
}

impl From<String> for UserContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for UserContent {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<&String> for UserContent {
    fn from(value: &String) -> Self {
        Self::Text(value.clone())
    }
}

impl From<Vec<ContentBlock>> for UserContent {
    fn from(blocks: Vec<ContentBlock>) -> Self {
        Self::Blocks(blocks)
    }
}

/// Streaming event frame (`type = "stream_event"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamEvent {
    pub event: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl StreamEvent {
    /// Return text only for a content_block_delta containing a text_delta.
    /// Other event kinds remain available in `event`, including partial tool JSON.
    pub fn text_delta(&self) -> Option<&str> {
        if self.event["type"] == "content_block_delta"
            && self.event["delta"]["type"] == "text_delta"
        {
            self.event["delta"]["text"].as_str()
        } else {
            None
        }
    }
}

/// Terminal result frame (`type = "result"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultMessage {
    pub subtype: String,
    pub is_error: bool,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_api_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Value>,
    #[serde(
        rename = "modelUsage",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub model_usage: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Box<MessageOrigin>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_reason: Option<TerminalReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_error_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_uuids: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Structured content block inside assistant or user messages.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text block (`type = "text"`).
    Text {
        text: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// Extended thinking block (`type = "thinking"`).
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// Tool invocation block (`type = "tool_use"`).
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// Executed by the API. The host must not send a tool result for this call.
    ServerToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// Tool execution result block (`type = "tool_result"`).
    ToolResult {
        tool_use_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<ToolResultContent>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// Preserve the specific result type and the tool's opaque response.
    #[serde(untagged)]
    ServerToolResult(ServerToolResultBlock),
    /// Unrecognized content block preserved verbatim.
    #[serde(untagged)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerToolResultBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub tool_use_id: String,
    pub content: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ContentBlock {
    /// Creates a [`ContentBlock::Text`] with empty `extra` fields.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            extra: Map::new(),
        }
    }

    /// Returns the text slice if this block is [`ContentBlock::Text`].
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }
    }
}

fn default_assistant_role() -> String {
    "assistant".to_owned()
}

fn default_user_role() -> String {
    "user".to_owned()
}

fn first_text_block(blocks: &[ContentBlock]) -> Option<&str> {
    blocks.iter().find_map(ContentBlock::as_text)
}

// Decode only after selecting the tag. A malformed known message must never
// fall through to the unknown variant. Move large strings out of the frame.
fn payload<T: DeserializeOwned>(mut frame: Value) -> serde_json::Result<T> {
    if let Some(object) = frame.as_object_mut() {
        object.remove("type");
    }
    serde_json::from_value(frame)
}

impl TryFrom<Value> for Message {
    type Error = serde_json::Error;

    fn try_from(frame: Value) -> Result<Self, Self::Error> {
        match frame.get("type").and_then(Value::as_str) {
            Some("system") => payload(frame).map(Self::System),
            Some("assistant") => payload(frame).map(Self::Assistant),
            Some("user") => payload(frame).map(Self::User),
            Some("stream_event") => payload(frame).map(Self::StreamEvent),
            Some("result") => payload(frame).map(Self::Result),
            Some("rate_limit_event") => payload(frame).map(Self::RateLimitEvent),
            Some("conversation_reset") => payload(frame).map(Self::ConversationReset),
            Some("tool_progress") => payload(frame).map(Self::ToolProgress),
            Some("tool_use_summary") => payload(frame).map(Self::ToolUseSummary),
            Some("auth_status") => payload(frame).map(Self::AuthStatus),
            Some("prompt_suggestion") => payload(frame).map(Self::PromptSuggestion),
            Some(_) => Ok(Self::Unknown(frame)),
            None => Err(de::Error::custom("message requires a string type")),
        }
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(Value::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for UserContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UserContentVisitor;

        impl<'de> Visitor<'de> for UserContentVisitor {
            type Value = UserContent;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string or an array of content blocks")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UserContent::Text(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(UserContent::Text(value))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut blocks = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(block) = seq.next_element::<ContentBlock>()? {
                    blocks.push(block);
                }
                Ok(UserContent::Blocks(blocks))
            }
        }

        deserializer.deserialize_any(UserContentVisitor)
    }
}

#[derive(Deserialize)]
struct TextBlockWire {
    text: String,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize)]
struct ThinkingBlockWire {
    thinking: String,
    #[serde(default)]
    signature: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize)]
struct ToolUseBlockWire {
    id: String,
    name: String,
    input: Value,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize)]
struct ToolResultBlockWire {
    tool_use_id: String,
    #[serde(default)]
    content: Option<ToolResultContent>,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| de::Error::custom("content block requires a string type"))?;
        match kind {
            "text" => {
                let raw: TextBlockWire = payload(value).map_err(de::Error::custom)?;
                Ok(Self::Text {
                    text: raw.text,
                    extra: raw.extra,
                })
            }
            "thinking" => {
                let raw: ThinkingBlockWire = payload(value).map_err(de::Error::custom)?;
                Ok(Self::Thinking {
                    thinking: raw.thinking,
                    signature: raw.signature,
                    extra: raw.extra,
                })
            }
            "server_tool_use" => {
                let raw: ToolUseBlockWire = payload(value).map_err(de::Error::custom)?;
                Ok(Self::ServerToolUse {
                    id: raw.id,
                    name: raw.name,
                    input: raw.input,
                    extra: raw.extra,
                })
            }
            "advisor_tool_result"
            | "web_search_tool_result"
            | "web_fetch_tool_result"
            | "code_execution_tool_result"
            | "bash_code_execution_tool_result"
            | "text_editor_code_execution_tool_result"
            | "tool_search_tool_result"
            | "server_tool_result" => serde_json::from_value(value)
                .map(Self::ServerToolResult)
                .map_err(de::Error::custom),
            "tool_use" => {
                let raw: ToolUseBlockWire = payload(value).map_err(de::Error::custom)?;
                Ok(Self::ToolUse {
                    id: raw.id,
                    name: raw.name,
                    input: raw.input,
                    extra: raw.extra,
                })
            }
            "tool_result" => {
                let raw: ToolResultBlockWire = payload(value).map_err(de::Error::custom)?;
                Ok(Self::ToolResult {
                    tool_use_id: raw.tool_use_id,
                    content: raw.content,
                    is_error: raw.is_error,
                    extra: raw.extra,
                })
            }
            _ => Ok(Self::Unknown(value)),
        }
    }
}
