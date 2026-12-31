//! Strongly typed hook input payloads matching the Claude Code 2.1.358 and
//! official Claude Agent SDK hook input protocol.

use std::borrow::Cow;

use serde::de::{self, DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::permissions::{
    PermissionSuggestion, PermissionUpdate, parse_permission_suggestions, parse_permission_updates,
};
use crate::{Error, Result, message::string_enum};

/// Base fields shared across Claude Code hook input payloads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookCommonInput {
    /// Unique identifier for the current Claude Code session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Filesystem path to the session JSONL transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    /// Current working directory where the hook fired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Active permission mode name (such as `"default"` or `"acceptEdits"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Optional prompt identifier correlating events to a user prompt turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<String>,
    /// Optional reasoning effort payload (e.g. `{"level":"medium"}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Value>,
}

// Define the event, wire name and payload together. A separate catch-all
// serde variant would also accept a malformed *known* event.
macro_rules! hook_events {
    ($($event:ident($payload:ident)),+ $(,)?) => {
        /// Hook events known to the SDK. CLI support varies by version.
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum HookEvent {
            $($event,)+
            Other(String),
        }

        impl HookEvent {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$event => stringify!($event),)+
                    Self::Other(name) => name,
                }
            }

            pub(super) fn from_known(value: &str) -> Option<Self> {
                match value {
                    $(stringify!($event) => Some(Self::$event),)+
                    _ => None,
                }
            }
        }

        /// Event-specific hook payload. Unknown events retain their wire
        /// name and fields. Malformed known events return [`Error::Protocol`].
        #[derive(Debug, Clone, PartialEq, Serialize)]
        #[serde(tag = "hook_event_name")]
        pub enum HookInput {
            $($event($payload),)+
            #[serde(untagged)]
            Unknown(UnknownHookInput),
        }

        impl HookInput {
            pub fn event(&self) -> HookEvent {
                HookEvent::from(self.event_name())
            }

            pub fn event_name(&self) -> &str {
                match self {
                    $(Self::$event(_) => stringify!($event),)+
                    Self::Unknown(input) => &input.hook_event_name,
                }
            }

            pub fn common(&self) -> &HookCommonInput {
                match self {
                    $(Self::$event(input) => &input.common,)+
                    Self::Unknown(input) => &input.common,
                }
            }

            pub fn extra(&self) -> &Map<String, Value> {
                match self {
                    $(Self::$event(input) => &input.extra,)+
                    Self::Unknown(input) => &input.extra,
                }
            }

            fn decode(name: String, fields: Map<String, Value>) -> Result<Self> {
                match name.as_str() {
                    $(stringify!($event) => {
                        let error = concat!("invalid ", stringify!($event), " hook input");
                        decode_known(fields, error).map(Self::$event)
                    })+
                    _ => Ok(Self::Unknown(decode_unknown(name, fields))),
                }
            }
        }
    };
}

hook_events! {
    PreToolUse(PreToolUseHookInput),
    PostToolUse(PostToolUseHookInput),
    PostToolUseFailure(PostToolUseFailureHookInput),
    PostToolBatch(PostToolBatchHookInput),
    PermissionRequest(PermissionRequestHookInput),
    PermissionDenied(PermissionDeniedHookInput),
    PreSkillShellCommand(PreSkillShellCommandHookInput),
    UserPromptSubmit(UserPromptSubmitHookInput),
    UserPromptExpansion(UserPromptExpansionHookInput),
    MessageDisplay(MessageDisplayHookInput),
    Stop(StopHookInput),
    StopFailure(StopFailureHookInput),
    Interrupt(InterruptHookInput),
    Notification(NotificationHookInput),
    SubagentStart(SubagentStartHookInput),
    SubagentStop(SubagentStopHookInput),
    TeammateIdle(TeammateIdleHookInput),
    TaskCreated(TaskCreatedHookInput),
    TaskCompleted(TaskCompletedHookInput),
    SessionStart(SessionStartHookInput),
    SessionEnd(SessionEndHookInput),
    Setup(SetupHookInput),
    InstructionsLoaded(InstructionsLoadedHookInput),
    PreCompact(PreCompactHookInput),
    PostCompact(PostCompactHookInput),
    PreModelSwitch(PreModelSwitchHookInput),
    PostModelSwitch(PostModelSwitchHookInput),
    ConfigChange(ConfigChangeHookInput),
    CwdChanged(CwdChangedHookInput),
    DirectoryAdded(DirectoryAddedHookInput),
    FileChanged(FileChangedHookInput),
    WorktreeCreate(WorktreeCreateHookInput),
    WorktreeRemove(WorktreeRemoveHookInput),
    Elicitation(ElicitationHookInput),
    ElicitationResult(ElicitationResultHookInput),
}

impl HookInput {
    /// Returns `session_id`, if present.
    pub fn session_id(&self) -> Option<&str> {
        self.common().session_id.as_deref()
    }

    /// Returns `transcript_path`, if present.
    pub fn transcript_path(&self) -> Option<&str> {
        self.common().transcript_path.as_deref()
    }

    /// Returns `cwd`, if present.
    pub fn cwd(&self) -> Option<&str> {
        self.common().cwd.as_deref()
    }

    /// Returns `permission_mode`, if present.
    pub fn permission_mode(&self) -> Option<&str> {
        self.common().permission_mode.as_deref()
    }

    /// Returns `prompt_id`, if present.
    pub fn prompt_id(&self) -> Option<&str> {
        self.common().prompt_id.as_deref()
    }

    /// Returns `effort`, if present.
    pub fn effort(&self) -> Option<&Value> {
        self.common().effort.as_ref()
    }

    /// Returns `agent_id`, whether modeled on this event or present in `extra`.
    pub fn agent_id(&self) -> Option<&str> {
        match self {
            Self::PreToolUse(i) => i.agent_id.as_deref(),
            Self::PostToolUse(i) => i.agent_id.as_deref(),
            Self::PostToolUseFailure(i) => i.agent_id.as_deref(),
            Self::PostToolBatch(i) => i.agent_id.as_deref(),
            Self::PermissionRequest(i) => i.agent_id.as_deref(),
            Self::PermissionDenied(i) => i.agent_id.as_deref(),
            Self::PreSkillShellCommand(i) => i.agent_id.as_deref(),
            Self::SubagentStart(i) => Some(i.agent_id.as_str()),
            Self::SubagentStop(i) => Some(i.agent_id.as_str()),
            other => other.extra().get("agent_id").and_then(Value::as_str),
        }
    }

    /// Returns `agent_type`, whether modeled on this event or present in `extra`.
    pub fn agent_type(&self) -> Option<&str> {
        match self {
            Self::PreToolUse(i) => i.agent_type.as_deref(),
            Self::PostToolUse(i) => i.agent_type.as_deref(),
            Self::PostToolUseFailure(i) => i.agent_type.as_deref(),
            Self::PostToolBatch(i) => i.agent_type.as_deref(),
            Self::PermissionRequest(i) => i.agent_type.as_deref(),
            Self::PermissionDenied(i) => i.agent_type.as_deref(),
            Self::PreSkillShellCommand(i) => i.agent_type.as_deref(),
            Self::SubagentStart(i) => Some(i.agent_type.as_str()),
            Self::SubagentStop(i) => Some(i.agent_type.as_str()),
            Self::SessionStart(i) => i.agent_type.as_deref(),
            other => other.extra().get("agent_type").and_then(Value::as_str),
        }
    }
}

/// Payload for `PreToolUse` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreToolUseHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub tool_name: String,
    #[serde(deserialize_with = "deserialize_tool_input")]
    pub tool_input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `PostToolUse` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostToolUseHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub tool_name: String,
    #[serde(deserialize_with = "deserialize_tool_input")]
    pub tool_input: Value,
    pub tool_response: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `PostToolUseFailure` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostToolUseFailureHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub tool_name: String,
    #[serde(deserialize_with = "deserialize_tool_input")]
    pub tool_input: Value,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_interrupt: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// One completed call in a `PostToolBatch` hook. The input can be absent in
/// legacy batch results. An explicit JSON null is distinct from absence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostToolBatchToolCall {
    pub tool_name: String,
    pub tool_use_id: String,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_input: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_response: Option<Value>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

fn present_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// Payload for `PostToolBatch` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostToolBatchHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<PostToolBatchToolCall>>,
    /// Legacy wire field. Use [`Self::tool_calls()`] to read either format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_results: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl PostToolBatchHookInput {
    /// Prefer the current `tool_calls` list, even if empty. When only
    /// `batch_results` is present, parse its entries into the same typed form.
    /// Both fields retain their original wire names on serialization.
    pub fn tool_calls(&self) -> Result<Cow<'_, [PostToolBatchToolCall]>> {
        if let Some(calls) = &self.tool_calls {
            return Ok(Cow::Borrowed(calls));
        }
        self.batch_results
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(PostToolBatchToolCall::deserialize)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map(Cow::Owned)
            .map_err(|_| Error::Protocol("invalid PostToolBatch batch_results entry"))
    }
}

/// Payload for `PermissionRequest` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequestHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub tool_name: String,
    #[serde(deserialize_with = "deserialize_tool_input")]
    pub tool_input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_suggestions: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<super::McpServerProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl PermissionRequestHookInput {
    /// Parses `permission_suggestions` into typed [`PermissionSuggestion`] items.
    ///
    /// Returns an empty `Vec` when `permission_suggestions` is absent.
    /// Known official update types validate strictly and fail with
    /// [`Error::Protocol`] without leaking untrusted input.
    /// Unrecognized suggestion types decode losslessly into
    /// [`PermissionSuggestion::Unknown`].
    pub fn typed_permission_suggestions(&self) -> Result<Vec<PermissionSuggestion>> {
        parse_permission_suggestions(self.permission_suggestions.as_deref())
    }

    /// Parses every entry in `permission_suggestions` as a known [`PermissionUpdate`].
    ///
    /// Returns an empty `Vec` when `permission_suggestions` is absent.
    /// Fails with [`Error::Protocol`] if any entry is malformed or has an
    /// unrecognized `type`.
    pub fn permission_updates(&self) -> Result<Vec<PermissionUpdate>> {
        parse_permission_updates(self.permission_suggestions.as_deref())
    }
}

/// Payload for `PermissionDenied` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionDeniedHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub tool_name: String,
    #[serde(deserialize_with = "deserialize_tool_input")]
    pub tool_input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `PreSkillShellCommand` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreSkillShellCommandHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub tool_name: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_tool_input",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `UserPromptSubmit` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserPromptSubmitHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub prompt: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `UserPromptExpansion` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserPromptExpansionHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_prompt: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `MessageDisplay` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageDisplayHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `Stop` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub stop_hook_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_assistant_message: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `StopFailure` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopFailureHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_details: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_assistant_message: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

string_enum! {
    /// Who ended the main turn.
    pub enum InterruptSource {
        User => "user",
        Session => "session",
        System => "system",
    }
}

string_enum! {
    /// What ended the main turn.
    pub enum InterruptReason {
        Stop => "stop",
        PermissionDenied => "permission_denied",
        Rewind => "rewind",
        OtherReason => "other",
    }
}

string_enum! {
    /// How an interrupt reached the session.
    pub enum InterruptVia {
        Terminal => "terminal",
        Client => "client",
    }
}

/// Payload for `Interrupt` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterruptHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<InterruptSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<InterruptReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<InterruptVia>,
    /// Legacy wire field. Use [`Self::source()`] to read either format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt_source: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl InterruptHookInput {
    /// Prefer `source` when a peer includes both spellings.
    pub fn source(&self) -> Option<&str> {
        self.source
            .as_ref()
            .map(InterruptSource::as_str)
            .or(self.interrupt_source.as_deref())
    }
}

/// Payload for `Notification` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotificationHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub notification_type: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `SubagentStart` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentStartHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub agent_id: String,
    pub agent_type: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `SubagentStop` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentStopHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub stop_hook_active: bool,
    pub agent_id: String,
    pub agent_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_transcript_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_assistant_message: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `TeammateIdle` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeammateIdleHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub teammate_name: String,
    pub team_name: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `TaskCreated` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskCreatedHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub task_id: String,
    pub task_subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teammate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `TaskCompleted` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskCompletedHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub task_id: String,
    pub task_subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teammate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `SessionStart` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStartHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `SessionEnd` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEndHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub reason: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `Setup` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetupHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub trigger: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `InstructionsLoaded` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstructionsLoadedHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub file_path: String,
    pub memory_type: String,
    pub load_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub globs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_file_path: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `PreCompact` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreCompactHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub trigger: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `PostCompact` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostCompactHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub trigger: String,
    pub compact_summary: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `PreModelSwitch` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreModelSwitchHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub from_model: String,
    pub to_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_warm: Option<bool>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `PostModelSwitch` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostModelSwitchHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub from_model: String,
    pub to_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `ConfigChange` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigChangeHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `CwdChanged` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CwdChangedHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub old_cwd: String,
    pub new_cwd: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `DirectoryAdded` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectoryAddedHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `FileChanged` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileChangedHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub file_path: String,
    pub event: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `WorktreeCreate` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeCreateHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub name: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `WorktreeRemove` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeRemoveHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub worktree_path: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `Elicitation` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub mcp_server_name: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_schema: Option<Value>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `ElicitationResult` hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationResultHookInput {
    #[serde(flatten)]
    pub common: HookCommonInput,
    pub mcp_server_name: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Forward-compatible payload for unrecognized hook events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnknownHookInput {
    pub hook_event_name: String,
    #[serde(flatten)]
    pub common: HookCommonInput,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

fn deserialize_tool_input<'de, D>(deserializer: D) -> std::result::Result<Value, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(de::Error::custom("expected a JSON object for `tool_input`"))
    }
}

fn deserialize_optional_tool_input<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        Some(v) if v.is_object() => Ok(Some(v)),
        Some(_) => Err(de::Error::custom("expected a JSON object for `tool_input`")),
        None => Ok(None),
    }
}

// Decode only after selecting the tag. A malformed known hook input must never
// fall through to `Unknown` and must never leak untrusted payload contents.
fn decode_known<T: DeserializeOwned>(object: Map<String, Value>, error: &'static str) -> Result<T> {
    serde_json::from_value(Value::Object(object)).map_err(|_| Error::Protocol(error))
}

fn take_string_field(object: &mut Map<String, Value>, key: &str) -> Option<String> {
    if object.get(key).is_some_and(Value::is_string) {
        match object.remove(key) {
            Some(Value::String(s)) => Some(s),
            _ => None,
        }
    } else {
        None
    }
}

fn decode_unknown(hook_event_name: String, mut object: Map<String, Value>) -> UnknownHookInput {
    let common = HookCommonInput {
        session_id: take_string_field(&mut object, "session_id"),
        transcript_path: take_string_field(&mut object, "transcript_path"),
        cwd: take_string_field(&mut object, "cwd"),
        permission_mode: take_string_field(&mut object, "permission_mode"),
        prompt_id: take_string_field(&mut object, "prompt_id"),
        effort: object.remove("effort"),
    };
    UnknownHookInput {
        hook_event_name,
        common,
        extra: object,
    }
}

impl TryFrom<Value> for HookInput {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let mut object = match value {
            Value::Object(map) => map,
            _ => return Err(Error::Protocol("hook input must be a JSON object")),
        };

        let event_name = match object.remove("hook_event_name") {
            Some(Value::String(name)) if !name.trim().is_empty() => name,
            Some(Value::String(_)) => {
                return Err(Error::Protocol(
                    "hook input hook_event_name must not be empty",
                ));
            }
            _ => {
                return Err(Error::Protocol(
                    "hook input requires a string hook_event_name",
                ));
            }
        };

        Self::decode(event_name, object)
    }
}

impl<'de> Deserialize<'de> for HookInput {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::try_from(value).map_err(de::Error::custom)
    }
}
