//! Strongly-typed top-level event message frames emitted by the Claude Code CLI.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

string_enum! {
    /// Rate limit state reported in [`RateLimitInfo`].
    pub enum RateLimitStatus {
        /// Within the current rate limit window.
        Allowed => "allowed",
        /// Approaching the rate limit threshold.
        AllowedWarning => "allowed_warning",
        /// Rate limit has been reached and requests are rejected.
        Rejected => "rejected",
    }
}

string_enum! {
    /// Rate limit window / quota bucket reported in [`RateLimitInfo`].
    pub enum RateLimitType {
        /// Rolling five-hour quota window.
        FiveHour => "five_hour",
        /// Rolling seven-day quota window.
        SevenDay => "seven_day",
        /// Rolling seven-day Opus quota window.
        SevenDayOpus => "seven_day_opus",
        /// Rolling seven-day Sonnet quota window.
        SevenDaySonnet => "seven_day_sonnet",
        /// Extra-usage / overage quota bucket.
        Overage => "overage",
    }
}

/// Rate limit telemetry carried inside a [`RateLimitEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateLimitInfo {
    /// Current rate limit status (`"allowed"`, `"allowed_warning"`, or `"rejected"`).
    pub status: RateLimitStatus,
    /// Unix epoch timestamp (seconds) when the current rate limit window resets.
    #[serde(
        rename = "resetsAt",
        alias = "resets_at",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub resets_at: Option<i64>,
    /// Rate limit window bucket (e.g. `"five_hour"`, `"seven_day"`).
    #[serde(
        rename = "rateLimitType",
        alias = "rate_limit_type",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub rate_limit_type: Option<RateLimitType>,
    /// Fraction of the rate limit window consumed (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
    /// Overage / pay-as-you-go status, if applicable.
    #[serde(
        rename = "overageStatus",
        alias = "overage_status",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub overage_status: Option<RateLimitStatus>,
    /// Unix epoch timestamp (seconds) when the overage window resets.
    #[serde(
        rename = "overageResetsAt",
        alias = "overage_resets_at",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub overage_resets_at: Option<i64>,
    /// Reason why overage usage is unavailable when overage is rejected.
    #[serde(
        rename = "overageDisabledReason",
        alias = "overage_disabled_reason",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub overage_disabled_reason: Option<String>,
    /// Whether the session is currently drawing from overage/extra usage.
    #[serde(
        rename = "isUsingOverage",
        alias = "is_using_overage",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub is_using_overage: Option<bool>,
    /// Warning utilization threshold that was surpassed, if any.
    #[serde(
        rename = "surpassedThreshold",
        alias = "surpassed_threshold",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub surpassed_threshold: Option<f64>,
    /// Additional unmodeled rate limit fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Rate limit status update frame (`type = "rate_limit_event"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateLimitEvent {
    /// Current rate limit status and utilization telemetry.
    pub rate_limit_info: RateLimitInfo,
    /// Unique identifier for this event frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Session identifier associated with this event, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Additional unmodeled protocol fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

string_enum! {
    /// Trigger reason reported in a [`ConversationResetMessage`].
    pub enum ConversationResetTrigger {
        /// User or client cleared the conversation (e.g. `/clear`).
        Clear => "clear",
        /// Conversation was reset when exiting plan mode.
        PlanModeExit => "plan_mode_exit",
        /// Conversation was reset for a fresh session.
        FreshSession => "fresh_session",
        /// Conversation was reset during onboarding.
        Onboarding => "onboarding",
    }
}

/// Conversation reset frame (`type = "conversation_reset"`, or system
/// `subtype = "conversation_reset"`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConversationResetMessage {
    /// Identifier of the new conversation/transcript started after the reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_conversation_id: Option<String>,
    /// Cause of the conversation reset (such as `"clear"` or `"plan_mode_exit"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<ConversationResetTrigger>,
    /// UUID of the user message that triggered the reset, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_uuid: Option<String>,
    /// UTC ISO-8601 timestamp recording when the reset occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Unique identifier for this reset frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Session identifier associated with the reset, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Additional unmodeled protocol fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Periodic progress frame for an active tool invocation (`type = "tool_progress"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolProgressMessage {
    /// Identifier of the running tool use block.
    pub tool_use_id: String,
    /// Name of the tool currently executing.
    pub tool_name: String,
    /// Parent tool use identifier if running inside a nested tool or subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    /// Elapsed wall-clock time in seconds for this tool call.
    pub elapsed_time_seconds: f64,
    /// Optional background task identifier linked to this tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Unique identifier for this progress frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Session identifier associated with this progress frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Additional unmodeled protocol fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Summary frame for preceding tool calls (`type = "tool_use_summary"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolUseSummaryMessage {
    /// Human-readable summary of the preceding tool calls.
    pub summary: String,
    /// Identifiers of the tool use blocks covered by `summary`.
    #[serde(default)]
    pub preceding_tool_use_ids: Vec<String>,
    /// Unique identifier for this summary frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Session identifier associated with this summary frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Additional unmodeled protocol fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Authentication status frame (`type = "auth_status"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthStatusMessage {
    /// Whether an authentication flow is currently in progress.
    #[serde(rename = "isAuthenticating", alias = "is_authenticating")]
    pub is_authenticating: bool,
    /// Output lines emitted during authentication.
    #[serde(default)]
    pub output: Vec<String>,
    /// Error message if authentication failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unique identifier for this status frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Session identifier associated with this status frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Additional unmodeled protocol fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

/// Follow-up prompt suggestion frame (`type = "prompt_suggestion"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptSuggestionMessage {
    /// Suggested next user prompt text.
    pub suggestion: String,
    /// Unique identifier for this suggestion frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Session identifier associated with this suggestion frame, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Additional unmodeled protocol fields preserved verbatim.
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}
