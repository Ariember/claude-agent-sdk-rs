//! Strongly typed callback request and response types for tool permissions and hooks.

use std::fmt;

use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Incoming control request for tool permission checks (`subtype = "can_use_tool"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolPermissionRequest {
    /// Name of the tool requesting permission.
    pub tool_name: String,
    /// Tool input payload (must be a JSON object).
    #[serde(deserialize_with = "deserialize_json_object")]
    pub input: Value,
    /// Optional tool use identifier associated with this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// Optional permission rule suggestions from the CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_suggestions: Option<Vec<Value>>,
    /// Optional filesystem path that triggered the permission check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_path: Option<String>,
    /// Optional reason describing why the permission check was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,
    /// Optional subagent identifier if triggered inside a subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Additional unmodeled protocol fields (such as `subtype`).
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

fn deserialize_json_object<'de, D>(deserializer: D) -> Result<Value, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(de::Error::custom("expected a JSON object for `input`"))
    }
}

/// Decision returned by a tool permission callback.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    /// Allow tool execution, optionally overriding the tool input object.
    Allow {
        /// Replacement tool input object. `None` keeps the original input.
        updated_input: Option<Value>,
    },
    /// Deny tool execution with a non-empty message and optional interrupt flag.
    Deny {
        /// Explanation shown to the model.
        message: String,
        /// When `true`, interrupts the current turn.
        interrupt: bool,
    },
}

impl PermissionDecision {
    /// Allows the tool call using its original input.
    pub fn allow() -> Self {
        Self::Allow {
            updated_input: None,
        }
    }

    /// Allows the tool call with a modified JSON object input.
    pub fn allow_with_input(input: Value) -> Self {
        Self::Allow {
            updated_input: Some(input),
        }
    }

    /// Denies the tool call with a non-empty message without interrupting the turn.
    pub fn deny(message: impl Into<String>) -> Self {
        Self::Deny {
            message: message.into(),
            interrupt: false,
        }
    }

    /// Denies the tool call with a non-empty message and interrupts the turn.
    pub fn deny_and_interrupt(message: impl Into<String>) -> Self {
        Self::Deny {
            message: message.into(),
            interrupt: true,
        }
    }

    /// Converts this decision into the control protocol wire payload.
    ///
    /// Returns a static error without leaking argument contents if the input is not a JSON object
    /// or if a deny message is empty/whitespace.
    pub(crate) fn into_wire(self, original_input: Value) -> Result<Value, &'static str> {
        match self {
            Self::Allow { updated_input } => {
                let effective_input = match updated_input {
                    Some(input) => {
                        if !input.is_object() {
                            return Err("updated permission input must be a JSON object");
                        }
                        input
                    }
                    None => {
                        if !original_input.is_object() {
                            return Err("original tool input must be a JSON object");
                        }
                        original_input
                    }
                };
                Ok(json!({
                    "behavior": "allow",
                    "updatedInput": effective_input,
                }))
            }
            Self::Deny { message, interrupt } => {
                if message.trim().is_empty() {
                    return Err("permission deny message must not be empty");
                }
                let mut obj = Map::new();
                obj.insert("behavior".to_owned(), Value::String("deny".to_owned()));
                obj.insert("message".to_owned(), Value::String(message));
                if interrupt {
                    obj.insert("interrupt".to_owned(), Value::Bool(true));
                }
                Ok(Value::Object(obj))
            }
        }
    }
}

/// Lifecycle hook event names supported by the Claude Code control protocol.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    UserPromptSubmit,
    Stop,
    SubagentStart,
    SubagentStop,
    PreCompact,
    Notification,
    PermissionRequest,
    SessionStart,
    SessionEnd,
    /// Forward-compatible variant for unrecognized hook event names.
    Other(String),
}

impl HookEvent {
    /// Returns the wire-format string name of this hook event.
    pub fn as_str(&self) -> &str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PostToolUseFailure => "PostToolUseFailure",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::Stop => "Stop",
            Self::SubagentStart => "SubagentStart",
            Self::SubagentStop => "SubagentStop",
            Self::PreCompact => "PreCompact",
            Self::Notification => "Notification",
            Self::PermissionRequest => "PermissionRequest",
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::Other(name) => name.as_str(),
        }
    }
}

impl From<&str> for HookEvent {
    fn from(value: &str) -> Self {
        match value {
            "PreToolUse" => Self::PreToolUse,
            "PostToolUse" => Self::PostToolUse,
            "PostToolUseFailure" => Self::PostToolUseFailure,
            "UserPromptSubmit" => Self::UserPromptSubmit,
            "Stop" => Self::Stop,
            "SubagentStart" => Self::SubagentStart,
            "SubagentStop" => Self::SubagentStop,
            "PreCompact" => Self::PreCompact,
            "Notification" => Self::Notification,
            "PermissionRequest" => Self::PermissionRequest,
            "SessionStart" => Self::SessionStart,
            "SessionEnd" => Self::SessionEnd,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl From<String> for HookEvent {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

impl fmt::Display for HookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for HookEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for HookEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from(raw))
    }
}

/// Incoming control request for hook execution (`subtype = "hook_callback"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookRequest {
    /// Identifier of the registered hook callback to invoke.
    pub callback_id: String,
    /// Hook event input payload.
    pub input: Value,
    /// Optional tool use identifier passed at the request level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// Additional unmodeled protocol fields (such as `subtype`).
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl HookRequest {
    /// Returns `input.hook_event_name` as a string slice, if present.
    pub fn hook_event_name(&self) -> Option<&str> {
        self.input.get("hook_event_name").and_then(Value::as_str)
    }

    /// Parses `input.hook_event_name` into a [`HookEvent`], if present.
    pub fn hook_event(&self) -> Option<HookEvent> {
        self.hook_event_name().map(HookEvent::from)
    }

    /// Returns `input.tool_name`, if present.
    pub fn tool_name(&self) -> Option<&str> {
        self.input.get("tool_name").and_then(Value::as_str)
    }

    /// Returns `input.tool_input`, if present.
    pub fn tool_input(&self) -> Option<&Value> {
        self.input.get("tool_input")
    }

    /// Returns `input.tool_response`, if present.
    pub fn tool_response(&self) -> Option<&Value> {
        self.input.get("tool_response")
    }

    /// Returns `input.session_id`, if present.
    pub fn session_id(&self) -> Option<&str> {
        self.input.get("session_id").and_then(Value::as_str)
    }

    /// Returns `input.cwd`, if present.
    pub fn cwd(&self) -> Option<&str> {
        self.input.get("cwd").and_then(Value::as_str)
    }

    /// Returns `input.transcript_path`, if present.
    pub fn transcript_path(&self) -> Option<&str> {
        self.input.get("transcript_path").and_then(Value::as_str)
    }

    /// Returns `input.permission_mode`, if present.
    pub fn permission_mode(&self) -> Option<&str> {
        self.input.get("permission_mode").and_then(Value::as_str)
    }

    /// Returns `input.prompt`, if present.
    pub fn prompt(&self) -> Option<&str> {
        self.input.get("prompt").and_then(Value::as_str)
    }

    /// Returns the request-level `tool_use_id`, falling back to `input.tool_use_id`.
    pub fn effective_tool_use_id(&self) -> Option<&str> {
        self.tool_use_id
            .as_deref()
            .or_else(|| self.input.get("tool_use_id").and_then(Value::as_str))
    }
}

/// Event-specific hook response payload nested under `hookSpecificOutput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookSpecificOutput {
    /// Name of the hook event this output applies to (e.g. `"PreToolUse"`).
    pub hook_event_name: String,
    /// Optional permission decision (`"allow"`, `"deny"`, or `"ask"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_decision: Option<String>,
    /// Optional human-readable reason for the permission decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_decision_reason: Option<String>,
    /// Optional modified tool input payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_input: Option<Value>,
    /// Optional additional context injected into the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,
    /// Additional unmodeled event-specific fields.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl HookSpecificOutput {
    /// Creates an empty event-specific output for the given hook event.
    pub fn new(event: HookEvent) -> Self {
        Self {
            hook_event_name: event.as_str().to_owned(),
            permission_decision: None,
            permission_decision_reason: None,
            updated_input: None,
            additional_context: None,
            extra: Map::new(),
        }
    }
}

/// Synchronous JSON response returned from a hook callback.
///
/// `HookOutput::default()` serializes to `{}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookOutput {
    /// Whether Claude should continue after hook execution (`"continue"` on the wire).
    #[serde(rename = "continue", default, skip_serializing_if = "Option::is_none")]
    pub continue_: Option<bool>,
    /// Whether to hide hook output from the transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppress_output: Option<bool>,
    /// Optional reason displayed when `continue_` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Optional top-level decision (such as `"block"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    /// Optional warning or system message shown to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,
    /// Optional feedback reason accompanying `decision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional event-specific hook output payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<HookSpecificOutput>,
    /// Additional unmodeled response fields.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl HookOutput {
    /// Denies a `PreToolUse` hook with the given reason.
    pub fn deny(reason: impl Into<String>) -> Self {
        let mut specific = HookSpecificOutput::new(HookEvent::PreToolUse);
        specific.permission_decision = Some("deny".to_owned());
        specific.permission_decision_reason = Some(reason.into());
        Self {
            hook_specific_output: Some(specific),
            ..Self::default()
        }
    }

    /// Allows a `PreToolUse` hook.
    pub fn allow() -> Self {
        let mut specific = HookSpecificOutput::new(HookEvent::PreToolUse);
        specific.permission_decision = Some("allow".to_owned());
        Self {
            hook_specific_output: Some(specific),
            ..Self::default()
        }
    }

    /// Allows a `PreToolUse` hook while replacing the tool input.
    pub fn allow_with_input(updated_input: Value) -> Self {
        let mut specific = HookSpecificOutput::new(HookEvent::PreToolUse);
        specific.permission_decision = Some("allow".to_owned());
        specific.updated_input = Some(updated_input);
        Self {
            hook_specific_output: Some(specific),
            ..Self::default()
        }
    }

    /// Prompts the user for a `PreToolUse` hook with the given reason.
    pub fn ask(reason: impl Into<String>) -> Self {
        let mut specific = HookSpecificOutput::new(HookEvent::PreToolUse);
        specific.permission_decision = Some("ask".to_owned());
        specific.permission_decision_reason = Some(reason.into());
        Self {
            hook_specific_output: Some(specific),
            ..Self::default()
        }
    }

    /// Blocks execution at the top level (`{"decision":"block","reason":...}`).
    pub fn block(reason: impl Into<String>) -> Self {
        Self {
            decision: Some("block".to_owned()),
            reason: Some(reason.into()),
            ..Self::default()
        }
    }

    /// Stops execution by setting `continue = false` and `stopReason`.
    pub fn stop(reason: impl Into<String>) -> Self {
        Self {
            continue_: Some(false),
            stop_reason: Some(reason.into()),
            ..Self::default()
        }
    }

    /// Creates a hook output carrying `additionalContext` for the given event.
    pub fn additional_context(event: HookEvent, context: impl Into<String>) -> Self {
        Self::default().with_additional_context(event, context)
    }

    /// Sets `updatedInput` inside `hookSpecificOutput` (defaulting to `PreToolUse`).
    pub fn with_updated_input(mut self, updated_input: Value) -> Self {
        let specific = self
            .hook_specific_output
            .get_or_insert_with(|| HookSpecificOutput::new(HookEvent::PreToolUse));
        specific.updated_input = Some(updated_input);
        self
    }

    /// Sets `additionalContext` inside `hookSpecificOutput` for the specified event.
    pub fn with_additional_context(mut self, event: HookEvent, context: impl Into<String>) -> Self {
        let specific = self
            .hook_specific_output
            .get_or_insert_with(|| HookSpecificOutput::new(event.clone()));
        specific.hook_event_name = event.as_str().to_owned();
        specific.additional_context = Some(context.into());
        self
    }

    /// Sets the `continue` flag.
    pub fn with_continue(mut self, should_continue: bool) -> Self {
        self.continue_ = Some(should_continue);
        self
    }

    /// Sets the `stopReason` field.
    pub fn with_stop_reason(mut self, stop_reason: impl Into<String>) -> Self {
        self.stop_reason = Some(stop_reason.into());
        self
    }

    /// Sets the `suppressOutput` flag.
    pub fn with_suppress_output(mut self, suppress: bool) -> Self {
        self.suppress_output = Some(suppress);
        self
    }

    /// Sets the `systemMessage` field.
    pub fn with_system_message(mut self, message: impl Into<String>) -> Self {
        self.system_message = Some(message.into());
        self
    }

    /// Replaces `hookSpecificOutput`.
    pub fn with_hook_specific_output(mut self, output: HookSpecificOutput) -> Self {
        self.hook_specific_output = Some(output);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_permission_request_deserializes_can_use_tool_and_extra() {
        let raw = json!({
            "subtype": "can_use_tool",
            "tool_name": "Bash",
            "input": { "command": "ls -la" },
            "tool_use_id": "toolu_123",
            "permission_suggestions": [{ "type": "addRules", "behavior": "allow" }],
            "blocked_path": "/etc/passwd",
            "decision_reason": "Sensitive path",
            "agent_id": "agent_42",
            "custom_flag": true
        });

        let req: ToolPermissionRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.tool_name, "Bash");
        assert_eq!(req.input, json!({ "command": "ls -la" }));
        assert_eq!(req.tool_use_id.as_deref(), Some("toolu_123"));
        assert_eq!(req.permission_suggestions.as_ref().map(Vec::len), Some(1));
        assert_eq!(req.blocked_path.as_deref(), Some("/etc/passwd"));
        assert_eq!(req.decision_reason.as_deref(), Some("Sensitive path"));
        assert_eq!(req.agent_id.as_deref(), Some("agent_42"));
        assert_eq!(req.extra.get("subtype"), Some(&json!("can_use_tool")));
        assert_eq!(req.extra.get("custom_flag"), Some(&json!(true)));
    }

    #[test]
    fn tool_permission_request_rejects_non_object_input_without_leaking() {
        for invalid in [json!("secret-token"), json!(42), json!([1, 2]), json!(null)] {
            let raw = json!({
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "input": invalid
            });
            let err = serde_json::from_value::<ToolPermissionRequest>(raw).unwrap_err();
            assert!(!err.to_string().contains("secret-token"));
        }
    }

    #[test]
    fn permission_decision_allow_into_wire() {
        let original = json!({ "command": "pwd" });
        let wire = PermissionDecision::allow()
            .into_wire(original.clone())
            .unwrap();
        assert_eq!(
            wire,
            json!({
                "behavior": "allow",
                "updatedInput": original
            })
        );

        let updated = json!({ "command": "echo ok" });
        let wire_updated = PermissionDecision::allow_with_input(updated.clone())
            .into_wire(json!({ "command": "echo original" }))
            .unwrap();
        assert_eq!(
            wire_updated,
            json!({
                "behavior": "allow",
                "updatedInput": updated
            })
        );
    }

    #[test]
    fn permission_decision_deny_into_wire() {
        let deny = PermissionDecision::deny("Not permitted")
            .into_wire(json!({}))
            .unwrap();
        assert_eq!(
            deny,
            json!({
                "behavior": "deny",
                "message": "Not permitted"
            })
        );
        assert!(deny.get("interrupt").is_none());

        let deny_interrupt = PermissionDecision::deny_and_interrupt("Stop now")
            .into_wire(json!({}))
            .unwrap();
        assert_eq!(
            deny_interrupt,
            json!({
                "behavior": "deny",
                "message": "Stop now",
                "interrupt": true
            })
        );
    }

    #[test]
    fn permission_decision_invalid_inputs_return_static_errors() {
        let err_orig = PermissionDecision::allow()
            .into_wire(json!("secret-original"))
            .unwrap_err();
        assert!(!err_orig.contains("secret-original"));

        let err_updated = PermissionDecision::allow_with_input(json!(["secret-updated"]))
            .into_wire(json!({}))
            .unwrap_err();
        assert!(!err_updated.contains("secret-updated"));

        assert!(PermissionDecision::deny("").into_wire(json!({})).is_err());
        assert!(
            PermissionDecision::deny_and_interrupt("   \t\n")
                .into_wire(json!({}))
                .is_err()
        );
    }

    #[test]
    fn hook_event_roundtrip_and_other_variant() {
        assert_eq!(HookEvent::PreToolUse.as_str(), "PreToolUse");
        assert_eq!(HookEvent::PostToolUse.as_str(), "PostToolUse");
        assert_eq!(HookEvent::Stop.as_str(), "Stop");

        let custom: HookEvent = serde_json::from_value(json!("FutureEvent")).unwrap();
        assert_eq!(custom, HookEvent::Other("FutureEvent".to_owned()));
        assert_eq!(custom.as_str(), "FutureEvent");
        assert_eq!(serde_json::to_value(&custom).unwrap(), json!("FutureEvent"));

        let known: HookEvent = serde_json::from_value(json!("PreToolUse")).unwrap();
        assert_eq!(known, HookEvent::PreToolUse);
        assert_eq!(serde_json::to_value(&known).unwrap(), json!("PreToolUse"));
    }

    #[test]
    fn hook_request_deserializes_and_exposes_accessors() {
        let raw = json!({
            "subtype": "hook_callback",
            "callback_id": "hook_0",
            "tool_use_id": "toolu_top",
            "input": {
                "hook_event_name": "PreToolUse",
                "session_id": "sess_1",
                "cwd": "E:/code",
                "transcript_path": "/tmp/transcript.jsonl",
                "permission_mode": "default",
                "tool_name": "Write",
                "tool_input": { "file_path": "a.rs" },
                "tool_use_id": "toolu_inner"
            }
        });

        let req: HookRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.callback_id, "hook_0");
        assert_eq!(req.tool_use_id.as_deref(), Some("toolu_top"));
        assert_eq!(req.hook_event_name(), Some("PreToolUse"));
        assert_eq!(req.hook_event(), Some(HookEvent::PreToolUse));
        assert_eq!(req.tool_name(), Some("Write"));
        assert_eq!(req.tool_input(), Some(&json!({ "file_path": "a.rs" })));
        assert_eq!(req.session_id(), Some("sess_1"));
        assert_eq!(req.cwd(), Some("E:/code"));
        assert_eq!(req.transcript_path(), Some("/tmp/transcript.jsonl"));
        assert_eq!(req.permission_mode(), Some("default"));
        assert_eq!(req.effective_tool_use_id(), Some("toolu_top"));
        assert_eq!(req.extra.get("subtype"), Some(&json!("hook_callback")));
    }

    #[test]
    fn hook_output_serializes_default_deny_block_and_builders() {
        assert_eq!(
            serde_json::to_value(HookOutput::default()).unwrap(),
            json!({})
        );

        assert_eq!(
            serde_json::to_value(HookOutput::deny("Blocked by policy")).unwrap(),
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": "Blocked by policy"
                }
            })
        );

        assert_eq!(
            serde_json::to_value(HookOutput::block("Cannot stop yet")).unwrap(),
            json!({
                "decision": "block",
                "reason": "Cannot stop yet"
            })
        );

        let complex = HookOutput::allow_with_input(json!({ "command": "echo safe" }))
            .with_additional_context(HookEvent::PreToolUse, "Sanitized command")
            .with_continue(true)
            .with_stop_reason("manual")
            .with_suppress_output(true)
            .with_system_message("Checked");

        assert_eq!(
            serde_json::to_value(complex).unwrap(),
            json!({
                "continue": true,
                "suppressOutput": true,
                "stopReason": "manual",
                "systemMessage": "Checked",
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "updatedInput": { "command": "echo safe" },
                    "additionalContext": "Sanitized command"
                }
            })
        );
    }
}
