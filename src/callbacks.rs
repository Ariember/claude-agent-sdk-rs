//! Strongly typed callback request and response types for tool permissions and hooks.

mod elicitation;
mod input;
mod permissions;
#[cfg(test)]
mod tests;

use std::fmt;

use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use elicitation::*;
pub use input::*;
pub use permissions::*;

fn is_false(value: &bool) -> bool {
    !*value
}

/// A blocking dialog declared by the host. Payloads are specific to each kind.
#[derive(Clone, PartialEq, Deserialize)]
pub struct UserDialogRequest {
    /// Stable across redeliveries, including after reconnecting.
    pub request_id: String,
    pub dialog_kind: String,
    pub payload: Map<String, Value>,
    pub tool_use_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A user's choice. Cancellation explicitly dismisses a dialog for all hosts.
#[derive(Clone, PartialEq, Serialize)]
#[serde(tag = "behavior", rename_all = "snake_case")]
pub enum UserDialogResult {
    Completed { result: Value },
    Cancelled,
}

/// Origin of an MCP tool. Treat unknown sources as untrusted configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerProvenance {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_in: Option<bool>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// An explicit ask rule that caused a prompt, possibly under another tool name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchedAskRule {
    pub source: String,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_content: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Incoming control request for tool permission checks (`subtype = "can_use_tool"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolPermissionRequest {
    /// Name of the tool requesting permission.
    pub tool_name: String,
    /// Trust the server source independently of the tool name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<McpServerProvenance>,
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
    /// Structured reason such as `safetyCheck` or `subcommandResults`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason_type: Option<String>,
    /// False requires manual consent. Absent when there is no safety check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier_approvable: Option<bool>,
    /// User policy requires an explicit prompt, regardless of the reason text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_ask_rule: Option<MatchedAskRule>,
    /// Optional subagent identifier if triggered inside a subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Optional permission prompt title provided by the CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional short display name for the tool action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional human-readable subtitle for the permission UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Open the prompt on its decline action and avoid one-key approval.
    #[serde(default, skip_serializing_if = "is_false")]
    pub default_to_no: bool,
    /// Do not offer to persist a grant for this request.
    #[serde(default, skip_serializing_if = "is_false")]
    pub suppress_always_allow_rule: bool,
    /// The user must open the session to answer this request.
    #[serde(default, skip_serializing_if = "is_false")]
    pub requires_user_interaction: bool,
    /// The CLI can continue before the host replies.
    #[serde(default, skip_serializing_if = "is_false")]
    pub non_blocking: bool,
    /// `true` when auto mode's safety check did not run and the CLI fell back to `can_use_tool`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_mode_unchecked: bool,
    /// Additional unmodeled protocol fields (such as `subtype`).
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl ToolPermissionRequest {
    /// The outer control request ID. Redelivered approvals keep this ID.
    pub fn request_id(&self) -> Option<&str> {
        self.extra.get("request_id").and_then(Value::as_str)
    }

    /// Parses `permission_suggestions` into typed [`PermissionSuggestion`] items.
    ///
    /// Returns an empty `Vec` when `permission_suggestions` is absent.
    /// Known official update types validate strictly and fail with
    /// [`crate::Error::Protocol`] without leaking untrusted input.
    /// Unrecognized suggestion types decode losslessly into
    /// [`PermissionSuggestion::Unknown`].
    pub fn typed_permission_suggestions(&self) -> crate::Result<Vec<PermissionSuggestion>> {
        parse_permission_suggestions(self.permission_suggestions.as_deref())
    }

    /// Parses every entry in `permission_suggestions` as a known [`PermissionUpdate`].
    ///
    /// Returns an empty `Vec` when `permission_suggestions` is absent.
    /// Fails with [`crate::Error::Protocol`] if any entry is malformed or has an
    /// unrecognized `type`.
    pub fn permission_updates(&self) -> crate::Result<Vec<PermissionUpdate>> {
        parse_permission_updates(self.permission_suggestions.as_deref())
    }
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

/// Origin of a permission answer recorded by the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionClassification {
    /// A person approved this invocation.
    UserTemporary,
    /// A person granted persistent permission, including reuse of that grant.
    UserPermanent,
    /// A person declined this invocation.
    UserReject,
    /// Host policy decided without asking a person.
    Config,
}

/// Decision returned by a tool permission callback.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    /// Allow tool execution, optionally overriding the tool input object.
    Allow {
        /// Replacement tool input object. `None` keeps the original input.
        updated_input: Option<Value>,
    },
    /// Allow and ask the CLI to apply updates to the specified scopes.
    AllowWithPermissions {
        updated_input: Option<Value>,
        updated_permissions: Vec<PermissionUpdate>,
    },
    /// Deny tool execution with a non-empty message and optional interrupt flag.
    Deny {
        /// Explanation shown to the model.
        message: String,
        /// When `true`, interrupts the current turn.
        interrupt: bool,
    },
    /// Attach the origin of a decision without changing its effect.
    Classified {
        decision: Box<Self>,
        classification: PermissionDecisionClassification,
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

    /// Allows the tool call using its original input and returns CLI permission updates.
    ///
    /// An empty iterator omits `updatedPermissions` on the wire.
    pub fn allow_with_permissions(updates: impl IntoIterator<Item = PermissionUpdate>) -> Self {
        let updates: Vec<_> = updates.into_iter().collect();
        if updates.is_empty() {
            Self::allow()
        } else {
            Self::AllowWithPermissions {
                updated_input: None,
                updated_permissions: updates,
            }
        }
    }

    /// Allows the tool call with a modified JSON object input and CLI permission updates.
    ///
    /// An empty iterator omits `updatedPermissions` on the wire.
    pub fn allow_with_input_and_permissions(
        input: Value,
        updates: impl IntoIterator<Item = PermissionUpdate>,
    ) -> Self {
        let updates: Vec<_> = updates.into_iter().collect();
        if updates.is_empty() {
            Self::allow_with_input(input)
        } else {
            Self::AllowWithPermissions {
                updated_input: Some(input),
                updated_permissions: updates,
            }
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

    /// Record how this decision was made. Omit to use the CLI's inference.
    pub fn with_classification(self, classification: PermissionDecisionClassification) -> Self {
        let decision = match self {
            Self::Classified { decision, .. } => decision,
            other => Box::new(other),
        };
        Self::Classified {
            decision,
            classification,
        }
    }

    /// Converts this decision into the control protocol wire payload.
    ///
    /// Returns a static error without leaking argument contents if the input is not a JSON object,
    /// if any permission update is invalid, or if a deny message is empty/whitespace.
    pub(crate) fn into_wire(self, original_input: Value) -> Result<Value, &'static str> {
        match self {
            Self::Classified {
                decision,
                classification,
            } => {
                let mut reply = decision.into_wire(original_input)?;
                reply["decisionClassification"] = serde_json::json!(classification);
                Ok(reply)
            }
            Self::AllowWithPermissions {
                updated_input,
                updated_permissions,
            } => {
                let mut reply = Self::Allow { updated_input }.into_wire(original_input)?;
                if !updated_permissions.is_empty() {
                    for update in &updated_permissions {
                        update.validate()?;
                    }
                    reply["updatedPermissions"] = serde_json::to_value(updated_permissions)
                        .map_err(|_| "failed to serialize updatedPermissions")?;
                }
                Ok(reply)
            }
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
                let mut obj = Map::new();
                obj.insert("behavior".to_owned(), Value::String("allow".to_owned()));
                obj.insert("updatedInput".to_owned(), effective_input);
                Ok(Value::Object(obj))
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

impl From<&str> for HookEvent {
    fn from(value: &str) -> Self {
        Self::from_known(value).unwrap_or_else(|| Self::Other(value.to_owned()))
    }
}

impl From<String> for HookEvent {
    fn from(value: String) -> Self {
        Self::from_known(&value).unwrap_or(Self::Other(value))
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
    /// Parses `input` into a strongly typed [`HookInput`].
    ///
    /// Known events validate their expected schema and fail with
    /// [`crate::Error::Protocol`] without leaking untrusted input contents.
    /// Unrecognized `hook_event_name` values decode into [`HookInput::Unknown`].
    pub fn typed_input(&self) -> crate::Result<HookInput> {
        HookInput::try_from(self.input.clone())
    }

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

    /// Responds to an `Elicitation` hook programmatically before `on_elicitation` runs.
    pub fn elicitation(result: ElicitationResult) -> Self {
        Self::elicitation_for(HookEvent::Elicitation, result)
    }

    /// Overrides the response in an `ElicitationResult` hook before it is sent to the server.
    pub fn elicitation_result(result: ElicitationResult) -> Self {
        Self::elicitation_for(HookEvent::ElicitationResult, result)
    }

    fn elicitation_for(event: HookEvent, result: ElicitationResult) -> Self {
        let mut specific = HookSpecificOutput::new(event);
        specific.extra.insert(
            "action".to_owned(),
            Value::String(result.action.as_str().to_owned()),
        );
        if let Some(content) = result.content {
            specific.extra.insert("content".to_owned(), content);
        }
        Self {
            hook_specific_output: Some(specific),
            ..Self::default()
        }
    }
}
