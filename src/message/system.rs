//! Strongly-typed `type = "system"` message subtype payloads parsed from
//! [`SystemMessage`](super::SystemMessage).

use serde::de::{self, DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ConversationResetMessage, SystemMessage};
use crate::{Error, Result};

string_enum! {
    /// Session execution state reported in [`SessionStateChangedMessage`].
    pub enum SessionState {
        /// Session is idle and waiting for input.
        Idle => "idle",
        /// Session is actively processing a turn or background work.
        Running => "running",
        /// Session is blocked awaiting external user or host action.
        RequiresAction => "requires_action",
    }
}

string_enum! {
    /// Trigger cause reported in [`CompactMetadata`].
    pub enum CompactTrigger {
        /// Compaction triggered automatically by context window pressure.
        Auto => "auto",
        /// Compaction triggered manually (e.g. `/compact`).
        Manual => "manual",
    }
}

string_enum! {
    /// Lifecycle status of a background task in [`TaskUpdatePatch`].
    pub enum TaskStatus {
        /// Task is queued and has not started running yet.
        Pending => "pending",
        /// Task is actively running.
        Running => "running",
        /// Task completed successfully.
        Completed => "completed",
        /// Task terminated with an error.
        Failed => "failed",
        /// Task was killed before completion.
        Killed => "killed",
        /// Task was stopped before completion.
        Stopped => "stopped",
    }
}

string_enum! {
    /// Terminal status reported in [`TaskNotificationMessage`].
    pub enum TaskNotificationStatus {
        /// Task completed successfully.
        Completed => "completed",
        /// Task failed.
        Failed => "failed",
        /// Task was stopped.
        Stopped => "stopped",
    }
}

string_enum! {
    /// Completion outcome reported in [`HookResponseMessage`].
    pub enum HookOutcome {
        /// Hook exited successfully.
        Success => "success",
        /// Hook failed with an error.
        Error => "error",
        /// Hook execution was cancelled.
        Cancelled => "cancelled",
    }
}

/// Strongly-typed view of a [`SystemMessage`] (`type = "system"`).
///
/// Known subtypes validate their expected schema and fail with
/// [`Error::Protocol`] without leaking untrusted frame contents. Unrecognized
/// subtypes preserve their wire `subtype`, `session_id`, and fields in
/// [`SystemEvent::Unknown`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum SystemEvent {
    /// Session initialization metadata (`subtype = "init"`).
    Init(SystemInitMessage),
    /// Runtime status update (`subtype = "status"`).
    Status(StatusMessage),
    /// Session execution state transition (`subtype = "session_state_changed"`).
    SessionStateChanged(SessionStateChangedMessage),
    /// Context window compaction boundary (`subtype = "compact_boundary"`).
    CompactBoundary(CompactBoundaryMessage),
    /// Conversation reset emitted as a system event (`subtype = "conversation_reset"`).
    ConversationReset(ConversationResetMessage),
    /// Background task or subagent started (`subtype = "task_started"`).
    TaskStarted(TaskStartedMessage),
    /// Background task or subagent progress update (`subtype = "task_progress"`).
    TaskProgress(TaskProgressMessage),
    /// Incremental background task state patch (`subtype = "task_updated"`).
    TaskUpdated(TaskUpdatedMessage),
    /// Terminal background task notification (`subtype = "task_notification"`).
    TaskNotification(TaskNotificationMessage),
    /// Automatic API retry diagnostic (`subtype = "api_retry"`).
    ApiRetry(ApiRetryMessage),
    /// File checkpoint persistence notification (`subtype = "files_persisted"`).
    FilesPersisted(FilesPersistedMessage),
    /// Hook execution started (`subtype = "hook_started"`).
    HookStarted(HookStartedMessage),
    /// Hook execution streaming progress (`subtype = "hook_progress"`).
    HookProgress(HookProgressMessage),
    /// Hook execution finished (`subtype = "hook_response"`).
    HookResponse(HookResponseMessage),
    /// MCP server elicitation completed (`subtype = "elicitation_complete"`).
    ElicitationComplete(ElicitationCompleteMessage),
    /// Local command output frame (`subtype = "local_command_output"`).
    LocalCommandOutput(LocalCommandOutputMessage),
    /// End-of-turn summary frame (`subtype = "post_turn_summary"`).
    PostTurnSummary(PostTurnSummaryMessage),
    /// Forward-compatible unrecognized system subtype preserved verbatim.
    #[serde(untagged)]
    Unknown(SystemMessage),
}

impl SystemEvent {
    /// Returns the wire `subtype` name of this system event.
    pub fn subtype(&self) -> &str {
        match self {
            Self::Init(_) => "init",
            Self::Status(_) => "status",
            Self::SessionStateChanged(_) => "session_state_changed",
            Self::CompactBoundary(_) => "compact_boundary",
            Self::ConversationReset(_) => "conversation_reset",
            Self::TaskStarted(_) => "task_started",
            Self::TaskProgress(_) => "task_progress",
            Self::TaskUpdated(_) => "task_updated",
            Self::TaskNotification(_) => "task_notification",
            Self::ApiRetry(_) => "api_retry",
            Self::FilesPersisted(_) => "files_persisted",
            Self::HookStarted(_) => "hook_started",
            Self::HookProgress(_) => "hook_progress",
            Self::HookResponse(_) => "hook_response",
            Self::ElicitationComplete(_) => "elicitation_complete",
            Self::LocalCommandOutput(_) => "local_command_output",
            Self::PostTurnSummary(_) => "post_turn_summary",
            Self::Unknown(msg) => msg.subtype.as_str(),
        }
    }

    /// Returns the `session_id` associated with this system event, if present.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Init(m) => m.session_id.as_deref(),
            Self::Status(m) => m.session_id.as_deref(),
            Self::SessionStateChanged(m) => m.session_id.as_deref(),
            Self::CompactBoundary(m) => m.session_id.as_deref(),
            Self::ConversationReset(m) => m.session_id.as_deref(),
            Self::TaskStarted(m) => m.session_id.as_deref(),
            Self::TaskProgress(m) => m.session_id.as_deref(),
            Self::TaskUpdated(m) => m.session_id.as_deref(),
            Self::TaskNotification(m) => m.session_id.as_deref(),
            Self::ApiRetry(m) => m.session_id.as_deref(),
            Self::FilesPersisted(m) => m.session_id.as_deref(),
            Self::HookStarted(m) => m.session_id.as_deref(),
            Self::HookProgress(m) => m.session_id.as_deref(),
            Self::HookResponse(m) => m.session_id.as_deref(),
            Self::ElicitationComplete(m) => m.session_id.as_deref(),
            Self::LocalCommandOutput(m) => m.session_id.as_deref(),
            Self::PostTurnSummary(m) => m.session_id.as_deref(),
            Self::Unknown(m) => m.session_id.as_deref(),
        }
    }

    /// Returns the `uuid` associated with this system event, if present.
    pub fn uuid(&self) -> Option<&str> {
        match self {
            Self::Init(m) => m.uuid.as_deref(),
            Self::Status(m) => m.uuid.as_deref(),
            Self::SessionStateChanged(m) => m.uuid.as_deref(),
            Self::CompactBoundary(m) => m.uuid.as_deref(),
            Self::ConversationReset(m) => m.uuid.as_deref(),
            Self::TaskStarted(m) => m.uuid.as_deref(),
            Self::TaskProgress(m) => m.uuid.as_deref(),
            Self::TaskUpdated(m) => m.uuid.as_deref(),
            Self::TaskNotification(m) => m.uuid.as_deref(),
            Self::ApiRetry(m) => m.uuid.as_deref(),
            Self::FilesPersisted(m) => m.uuid.as_deref(),
            Self::HookStarted(m) => m.uuid.as_deref(),
            Self::HookProgress(m) => m.uuid.as_deref(),
            Self::HookResponse(m) => m.uuid.as_deref(),
            Self::ElicitationComplete(m) => m.uuid.as_deref(),
            Self::LocalCommandOutput(m) => m.uuid.as_deref(),
            Self::PostTurnSummary(m) => m.uuid.as_deref(),
            Self::Unknown(m) => m.uuid(),
        }
    }

    /// Returns the non-empty `task_id` for task lifecycle events (or from `extra`
    /// on unrecognized subtypes), matching [`SystemMessage::task_id`].
    pub fn task_id(&self) -> Option<&str> {
        let id = match self {
            Self::TaskStarted(m) => Some(m.task_id.as_str()),
            Self::TaskProgress(m) => Some(m.task_id.as_str()),
            Self::TaskUpdated(m) => Some(m.task_id.as_str()),
            Self::TaskNotification(m) => Some(m.task_id.as_str()),
            other => other.extra().get("task_id").and_then(Value::as_str),
        };
        id.filter(|id| !id.trim().is_empty())
    }

    /// Returns unmodeled extra fields preserved on this system event.
    pub fn extra(&self) -> &Map<String, Value> {
        match self {
            Self::Init(m) => &m.extra,
            Self::Status(m) => &m.extra,
            Self::SessionStateChanged(m) => &m.extra,
            Self::CompactBoundary(m) => &m.extra,
            Self::ConversationReset(m) => &m.extra,
            Self::TaskStarted(m) => &m.extra,
            Self::TaskProgress(m) => &m.extra,
            Self::TaskUpdated(m) => &m.extra,
            Self::TaskNotification(m) => &m.extra,
            Self::ApiRetry(m) => &m.extra,
            Self::FilesPersisted(m) => &m.extra,
            Self::HookStarted(m) => &m.extra,
            Self::HookProgress(m) => &m.extra,
            Self::HookResponse(m) => &m.extra,
            Self::ElicitationComplete(m) => &m.extra,
            Self::LocalCommandOutput(m) => &m.extra,
            Self::PostTurnSummary(m) => &m.extra,
            Self::Unknown(m) => &m.extra,
        }
    }

    fn decode_parts(
        subtype: String,
        session_id: Option<String>,
        extra: Map<String, Value>,
    ) -> Result<Self> {
        if subtype.trim().is_empty() {
            return Err(Error::Protocol("system event subtype must not be empty"));
        }

        match subtype.as_str() {
            "init" => {
                decode_known(session_id, extra, "invalid init system message").map(Self::Init)
            }
            "status" => {
                decode_known(session_id, extra, "invalid status system message").map(Self::Status)
            }
            "session_state_changed" => decode_known(
                session_id,
                extra,
                "invalid session_state_changed system message",
            )
            .map(Self::SessionStateChanged),
            "compact_boundary" => {
                decode_known(session_id, extra, "invalid compact_boundary system message")
                    .map(Self::CompactBoundary)
            }
            "conversation_reset" => decode_known(
                session_id,
                extra,
                "invalid conversation_reset system message",
            )
            .map(Self::ConversationReset),
            "task_started" => {
                decode_known(session_id, extra, "invalid task_started system message")
                    .map(Self::TaskStarted)
            }
            "task_progress" => {
                decode_known(session_id, extra, "invalid task_progress system message")
                    .map(Self::TaskProgress)
            }
            "task_updated" => {
                decode_known(session_id, extra, "invalid task_updated system message")
                    .map(Self::TaskUpdated)
            }
            "task_notification" => decode_known(
                session_id,
                extra,
                "invalid task_notification system message",
            )
            .map(Self::TaskNotification),
            "api_retry" => decode_known(session_id, extra, "invalid api_retry system message")
                .map(Self::ApiRetry),
            "files_persisted" => {
                decode_known(session_id, extra, "invalid files_persisted system message")
                    .map(Self::FilesPersisted)
            }
            "hook_started" => {
                decode_known(session_id, extra, "invalid hook_started system message")
                    .map(Self::HookStarted)
            }
            "hook_progress" => {
                decode_known(session_id, extra, "invalid hook_progress system message")
                    .map(Self::HookProgress)
            }
            "hook_response" => {
                decode_known(session_id, extra, "invalid hook_response system message")
                    .map(Self::HookResponse)
            }
            "elicitation_complete" => decode_known(
                session_id,
                extra,
                "invalid elicitation_complete system message",
            )
            .map(Self::ElicitationComplete),
            "local_command_output" => decode_known(
                session_id,
                extra,
                "invalid local_command_output system message",
            )
            .map(Self::LocalCommandOutput),
            "post_turn_summary" => decode_known(
                session_id,
                extra,
                "invalid post_turn_summary system message",
            )
            .map(Self::PostTurnSummary),
            _ => Ok(Self::Unknown(SystemMessage {
                subtype,
                session_id,
                extra,
            })),
        }
    }
}

/// MCP server status entry inside [`SystemInitMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemInitMcpServer {
    pub name: String,
    pub status: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Plugin metadata entry inside [`SystemInitMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemInitPlugin {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "init"` system messages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemInitMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(
        rename = "permissionMode",
        alias = "permission_mode",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub permission_mode: Option<String>,
    #[serde(
        rename = "apiKeySource",
        alias = "api_key_source",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub api_key_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_mode_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slash_commands: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub betas: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<SystemInitMcpServer>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<Vec<SystemInitPlugin>>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "status"` system messages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusMessage {
    /// Current runtime status (such as `"compacting"`), or `None` when cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Active permission mode, if updated in this status frame.
    #[serde(
        rename = "permissionMode",
        alias = "permission_mode",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "session_state_changed"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStateChangedMessage {
    /// New session execution state (`"idle"`, `"running"`, `"requires_action"`, etc.).
    pub state: SessionState,
    /// Whether this transition is intended for the SDK host rather than end-user display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_host_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Compaction details carried inside [`CompactBoundaryMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactMetadata {
    /// Whether compaction was triggered automatically or manually.
    pub trigger: CompactTrigger,
    /// Token count in the context window immediately before compaction.
    #[serde(alias = "preTokens")]
    pub pre_tokens: u64,
    /// Optional metadata describing any preserved recent conversation segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_segment: Option<Value>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "compact_boundary"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactBoundaryMessage {
    /// Compaction metadata describing trigger and pre-compaction token usage.
    #[serde(alias = "compactMetadata")]
    pub compact_metadata: CompactMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Cumulative resource usage reported in [`TaskProgressMessage`] and
/// [`TaskNotificationMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskUsage {
    pub total_tokens: u64,
    pub tool_uses: u64,
    pub duration_ms: u64,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "task_started"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskStartedMessage {
    pub task_id: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambient: Option<bool>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "task_progress"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskProgressMessage {
    pub task_id: String,
    pub description: String,
    pub usage: TaskUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Incremental state patch inside [`TaskUpdatedMessage`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskUpdatePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_paused_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_backgrounded: Option<bool>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "task_updated"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskUpdatedMessage {
    pub task_id: String,
    pub patch: TaskUpdatePatch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "task_notification"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskNotificationMessage {
    pub task_id: String,
    pub status: TaskNotificationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TaskUsage>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "api_retry"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiRetryMessage {
    pub attempt: u32,
    pub max_retries: u32,
    pub retry_delay_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Persisted file entry inside [`FilesPersistedMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedFile {
    pub filename: String,
    pub file_id: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Failed file persistence entry inside [`FilesPersistedMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailedPersistedFile {
    pub filename: String,
    pub error: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "files_persisted"` system messages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FilesPersistedMessage {
    #[serde(default)]
    pub files: Vec<PersistedFile>,
    #[serde(default)]
    pub failed: Vec<FailedPersistedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "hook_started"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookStartedMessage {
    pub hook_id: String,
    pub hook_name: String,
    pub hook_event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "hook_progress"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookProgressMessage {
    pub hook_id: String,
    pub hook_name: String,
    pub hook_event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "hook_response"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookResponseMessage {
    pub hook_id: String,
    pub hook_name: String,
    pub hook_event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub outcome: HookOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "elicitation_complete"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationCompleteMessage {
    pub mcp_server_name: String,
    pub elicitation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "local_command_output"` system messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalCommandOutputMessage {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Payload for `subtype = "post_turn_summary"` system messages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PostTurnSummaryMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarizes_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_noteworthy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

// Decode only after selecting the subtype tag. A malformed known system event
// must never fall through to `Unknown` and must never leak untrusted payload contents.
fn decode_known<T: DeserializeOwned>(
    session_id: Option<String>,
    mut fields: Map<String, Value>,
    error: &'static str,
) -> Result<T> {
    if let Some(id) = session_id {
        fields.insert("session_id".to_owned(), Value::String(id));
    }
    serde_json::from_value(Value::Object(fields)).map_err(|_| Error::Protocol(error))
}

impl TryFrom<&SystemMessage> for SystemEvent {
    type Error = Error;

    fn try_from(message: &SystemMessage) -> Result<Self> {
        let mut extra = message.extra.clone();
        if let Some(kind) = extra.remove("type")
            && kind.as_str() != Some("system")
        {
            return Err(Error::Protocol("system event type must be \"system\""));
        }
        extra.remove("subtype");
        Self::decode_parts(message.subtype.clone(), message.session_id.clone(), extra)
    }
}

impl TryFrom<SystemMessage> for SystemEvent {
    type Error = Error;

    fn try_from(mut message: SystemMessage) -> Result<Self> {
        if let Some(kind) = message.extra.remove("type")
            && kind.as_str() != Some("system")
        {
            return Err(Error::Protocol("system event type must be \"system\""));
        }
        message.extra.remove("subtype");
        Self::decode_parts(message.subtype, message.session_id, message.extra)
    }
}

impl TryFrom<Value> for SystemEvent {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let mut object = match value {
            Value::Object(map) => map,
            _ => return Err(Error::Protocol("system event must be a JSON object")),
        };

        if let Some(kind) = object.remove("type")
            && kind.as_str() != Some("system")
        {
            return Err(Error::Protocol("system event type must be \"system\""));
        }

        let subtype = match object.remove("subtype") {
            Some(Value::String(subtype)) if !subtype.trim().is_empty() => subtype,
            Some(Value::String(_)) => {
                return Err(Error::Protocol("system event subtype must not be empty"));
            }
            _ => {
                return Err(Error::Protocol("system event requires a string subtype"));
            }
        };

        let session_id = match object.remove("session_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) => Some(id),
            Some(_) => {
                return Err(Error::Protocol("system event session_id must be a string"));
            }
        };

        Self::decode_parts(subtype, session_id, object)
    }
}

impl<'de> Deserialize<'de> for SystemEvent {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::try_from(value).map_err(de::Error::custom)
    }
}

impl TryFrom<SystemEvent> for SystemMessage {
    type Error = Error;

    fn try_from(event: SystemEvent) -> Result<Self> {
        match event {
            SystemEvent::Unknown(message) => Ok(message),
            other => {
                let value = serde_json::to_value(other)
                    .map_err(|_| Error::Protocol("failed to encode system event"))?;
                serde_json::from_value(value)
                    .map_err(|_| Error::Protocol("failed to convert system event"))
            }
        }
    }
}
