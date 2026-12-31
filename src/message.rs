//! Strongly-typed Claude Code CLI stream messages and content blocks.

use std::fmt;

use serde::de::{self, DeserializeOwned, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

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
            Self::System(_) | Self::StreamEvent(_) | Self::Unknown(_) => None,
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
    pub uuid: Option<String>,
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
    /// Unrecognized content block preserved verbatim.
    #[serde(untagged)]
    Unknown(Value),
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn system_message_roundtrip_and_extra() {
        let raw = json!({
            "type": "system",
            "subtype": "init",
            "session_id": "sess-1",
            "cwd": "/workspace",
            "tools": ["Bash", "Read"]
        });

        let msg: Message = serde_json::from_value(raw).unwrap();
        assert!(!msg.is_result());
        assert_eq!(msg.text(), None);

        let Message::System(sys) = &msg else {
            panic!("expected SystemMessage");
        };
        assert_eq!(sys.subtype, "init");
        assert_eq!(sys.session_id.as_deref(), Some("sess-1"));
        assert_eq!(sys.extra.get("cwd"), Some(&json!("/workspace")));
        assert!(!sys.extra.contains_key("type"));

        let encoded = serde_json::to_string(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn assistant_message_blocks_and_text() {
        let raw = json!({
            "type": "assistant",
            "session_id": "sess-2",
            "uuid": "u-1",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_01",
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "stop_reason": "tool_use",
                "usage": { "input_tokens": 10, "output_tokens": 20 },
                "content": [
                    {
                        "type": "thinking",
                        "thinking": "step by step",
                        "signature": "sig-123"
                    },
                    {
                        "type": "text",
                        "text": "Hello world",
                        "citations": []
                    },
                    {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "Read",
                        "input": { "file_path": "src/lib.rs" }
                    },
                    {
                        "type": "redacted_thinking",
                        "data": "opaque"
                    }
                ],
                "custom_inner": true
            },
            "custom_outer": 42
        });

        let msg: Message = serde_json::from_value(raw).unwrap();
        assert!(!msg.is_result());
        assert_eq!(msg.text(), Some("Hello world"));

        let Message::Assistant(assistant) = &msg else {
            panic!("expected AssistantMessage");
        };
        assert_eq!(assistant.message.role, "assistant");
        assert_eq!(
            assistant.message.model.as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(assistant.message.id.as_deref(), Some("msg_01"));
        assert_eq!(assistant.message.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(
            assistant.message.extra.get("custom_inner"),
            Some(&json!(true))
        );
        assert_eq!(assistant.extra.get("custom_outer"), Some(&json!(42)));
        assert!(!assistant.extra.contains_key("type"));

        assert_eq!(assistant.message.content.len(), 4);
        assert!(matches!(
            &assistant.message.content[0],
            ContentBlock::Thinking { thinking, signature, .. }
            if thinking == "step by step" && signature.as_deref() == Some("sig-123")
        ));
        assert!(matches!(
            &assistant.message.content[1],
            ContentBlock::Text { text, extra }
            if text == "Hello world" && extra.contains_key("citations") && !extra.contains_key("type")
        ));
        assert!(matches!(
            &assistant.message.content[2],
            ContentBlock::ToolUse { id, name, input, .. }
            if id == "toolu_1" && name == "Read" && input["file_path"] == "src/lib.rs"
        ));
        assert!(matches!(
            &assistant.message.content[3],
            ContentBlock::Unknown(v) if v["type"] == "redacted_thinking" && v["data"] == "opaque"
        ));

        let encoded = serde_json::to_string(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn only_replayed_prompts_are_checkpoint_candidates() {
        let mut user = json!({
            "uuid":"u1","message":{"role":"user","content":"edit"},
        });
        let parse = |value: &Value| serde_json::from_value::<UserMessage>(value.clone()).unwrap();
        assert!(parse(&user).checkpoint_id().is_none());
        user["isReplay"] = json!(true);
        assert_eq!(parse(&user).checkpoint_id(), Some("u1"));
        user["parent_tool_use_id"] = json!("t");
        assert!(parse(&user).checkpoint_id().is_none());
        user["parent_tool_use_id"] = Value::Null;
        user["message"]["content"] =
            json!([{"type":"tool_result","tool_use_id":"t","content":"ok"}]);
        assert!(parse(&user).checkpoint_id().is_none());
    }

    #[test]
    fn user_message_string_and_block_content() {
        let str_msg: Message = serde_json::from_value(json!({
            "type": "user",
            "session_id": "sess-3",
            "message": {
                "role": "user",
                "content": "ping"
            }
        }))
        .unwrap();
        assert_eq!(str_msg.text(), Some("ping"));
        let decoded: Message =
            serde_json::from_str(&serde_json::to_string(&str_msg).unwrap()).unwrap();
        assert_eq!(decoded, str_msg);

        let blocks_msg: Message = serde_json::from_value(json!({
            "type": "user",
            "parent_tool_use_id": "toolu_1",
            "tool_use_result": { "stdout": "ok" },
            "message": {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_1",
                        "content": [{ "type": "text", "text": "output" }],
                        "is_error": false
                    },
                    {
                        "type": "text",
                        "text": "follow up"
                    }
                ]
            }
        }))
        .unwrap();
        assert_eq!(blocks_msg.text(), Some("follow up"));

        let Message::User(user) = &blocks_msg else {
            panic!("expected UserMessage");
        };
        assert_eq!(user.parent_tool_use_id.as_deref(), Some("toolu_1"));
        assert_eq!(user.tool_use_result, Some(json!({ "stdout": "ok" })));
        let decoded: Message =
            serde_json::from_str(&serde_json::to_string(&blocks_msg).unwrap()).unwrap();
        assert_eq!(decoded, blocks_msg);
    }

    #[test]
    fn stream_event_preserves_event_payload() {
        let raw = json!({
            "type": "stream_event",
            "session_id": "sess-4",
            "uuid": "u-4",
            "parent_tool_use_id": "toolu_9",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "hi" }
            }
        });

        let msg: Message = serde_json::from_value(raw).unwrap();
        assert!(!msg.is_result());
        assert_eq!(msg.text(), None);

        let Message::StreamEvent(ev) = &msg else {
            panic!("expected StreamEvent");
        };
        assert_eq!(ev.event["type"], "content_block_delta");
        assert_eq!(ev.text_delta(), Some("hi"));
        assert_eq!(ev.parent_tool_use_id.as_deref(), Some("toolu_9"));

        let decoded: Message = serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn result_message_success_and_error() {
        let success_raw = json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "sess-5",
            "duration_ms": 1200,
            "duration_api_ms": 950,
            "num_turns": 2,
            "total_cost_usd": 0.0125,
            "usage": { "input_tokens": 100, "output_tokens": 50 },
            "result": "All done",
            "structured_output": { "ok": true },
            "modelUsage": { "claude-sonnet-4-5": { "costUSD": 0.0125 } },
            "permission_denials": []
        });

        let msg: Message = serde_json::from_value(success_raw).unwrap();
        assert!(msg.is_result());
        assert_eq!(msg.text(), Some("All done"));

        let Message::Result(res) = &msg else {
            panic!("expected ResultMessage");
        };
        assert_eq!(res.subtype, "success");
        assert!(!res.is_error);
        assert_eq!(res.num_turns, Some(2));
        assert_eq!(res.total_cost_usd, Some(0.0125));
        assert!(res.model_usage.is_some());
        assert!(res.extra.contains_key("permission_denials"));

        let encoded = serde_json::to_value(&msg).unwrap();
        assert!(encoded.get("modelUsage").is_some());
        let decoded: Message = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, msg);

        let err_raw = json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "session_id": "sess-5",
            "duration_ms": 50,
            "duration_api_ms": 0,
            "num_turns": 0,
            "errors": ["boom"]
        });
        let err_msg: Message = serde_json::from_value(err_raw).unwrap();
        assert!(err_msg.is_result());
        assert_eq!(err_msg.text(), None);
        let Message::Result(err_res) = err_msg else {
            panic!("expected ResultMessage");
        };
        assert!(err_res.is_error);
        assert_eq!(err_res.errors, Some(vec!["boom".to_owned()]));
    }

    #[test]
    fn unknown_message_type_preserved_verbatim() {
        let raw = json!({
            "type": "future_protocol_event",
            "nested": { "a": 1 }
        });
        let msg: Message = serde_json::from_value(raw.clone()).unwrap();
        assert!(!msg.is_result());
        assert_eq!(msg.text(), None);
        assert_eq!(msg, Message::Unknown(raw.clone()));
        assert_eq!(serde_json::to_value(&msg).unwrap(), raw);
    }

    #[test]
    fn malformed_known_frames_return_error() {
        let cases = [
            json!(null),
            json!({ "type": 2 }),
            json!({ "type": "assistant", "message": { "content": [false] } }),
            json!({ "type": "system" }),
            json!({ "type": "assistant", "message": "corrupt" }),
            json!({ "type": "assistant", "message": { "role": "assistant" } }),
            json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "tool_use", "id": "toolu_1" }]
                }
            }),
            json!({ "type": "user", "message": { "role": "user", "content": 123 } }),
            json!({ "type": "stream_event" }),
            json!({ "type": "result", "subtype": "success" }),
        ];

        for case in cases {
            let parsed = serde_json::from_value::<Message>(case.clone());
            assert!(
                parsed.is_err(),
                "expected error for malformed frame: {case}"
            );
        }
    }
}
