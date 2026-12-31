//! Result provenance, termination and token accounting.
use super::{AssistantMessageBody, ResultMessage, UserMessage};
use crate::{Error, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

string_enum! {
    pub enum MessageOriginKind {
        Human => "human",
        Channel => "channel",
        Peer => "peer",
        TaskNotification => "task-notification",
        Coordinator => "coordinator",
        Unclassified => "unclassified",
        Observer => "observer",
        AutoContinuation => "auto-continuation",
        ObserverActivity => "observer-activity",
    }
}

/// What started a turn. Sender information is for display, not authentication.
/// Use the result's prompt UUIDs to match prompts merged into the turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageOrigin {
    pub kind: MessageOriginKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subkind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_peer_pid: Option<u32>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

string_enum! {
    /// Reason the agent loop ended, distinct from the last model response.
    pub enum TerminalReason {
        BlockingLimit => "blocking_limit",
        RapidRefillBreaker => "rapid_refill_breaker",
        PromptTooLong => "prompt_too_long",
        ImageError => "image_error",
        ModelError => "model_error",
        ApiError => "api_error",
        MalformedToolUseExhausted => "malformed_tool_use_exhausted",
        AbortedStreaming => "aborted_streaming",
        AbortedTools => "aborted_tools",
        StopHookPrevented => "stop_hook_prevented",
        HookStopped => "hook_stopped",
        ToolDeferred => "tool_deferred",
        MaxTurns => "max_turns",
        BackgroundRequested => "background_requested",
        ConversationEnded => "conversation_ended",
        Completed => "completed",
        BudgetExhausted => "budget_exhausted",
        FiveHourLineReached => "five_hour_line_reached",
        StructuredOutputRetryExhausted => "structured_output_retry_exhausted",
        ToolDeferredUnavailable => "tool_deferred_unavailable",
        TurnSetupFailed => "turn_setup_failed",
    }
}

string_enum! {
    pub enum StopReason {
        EndTurn => "end_turn",
        MaxTokens => "max_tokens",
        StopSequence => "stop_sequence",
        ToolUse => "tool_use",
        PauseTurn => "pause_turn",
        Refusal => "refusal",
        ModelContextWindowExceeded => "model_context_window_exceeded",
    }
}

/// Per-response API counters. Missing fields are not assumed to be zero.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ApiUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub service_tier: Option<String>,
    pub server_tool_use: Option<ServerToolUsage>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ServerToolUsage {
    pub web_search_requests: Option<u64>,
    pub web_fetch_requests: Option<u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Cumulative counters. Read the latest result instead of summing turns.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub thinking_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(rename = "cacheCreationEphemeral5mInputTokens")]
    pub cache_creation_ephemeral_5m_input_tokens: Option<u64>,
    #[serde(rename = "cacheCreationEphemeral1hInputTokens")]
    pub cache_creation_ephemeral_1h_input_tokens: Option<u64>,
    pub web_search_requests: Option<u64>,
    #[serde(rename = "costUSD")]
    pub cost_usd: Option<f64>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub canonical_model: Option<String>,
    pub provider: Option<String>,
    pub cost_basis: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Deserialize)]
pub struct PermissionDenial {
    pub tool_name: String,
    pub tool_use_id: String,
    pub tool_input: Map<String, Value>,
    pub auto_mode_unchecked: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Deserialize)]
pub struct DeferredToolUse {
    pub id: String,
    pub name: String,
    pub input: Map<String, Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn decode<T: DeserializeOwned>(value: Option<&Value>, error: &'static str) -> Result<Option<T>> {
    value
        .filter(|v| !v.is_null())
        .map(T::deserialize)
        .transpose()
        .map_err(|_| Error::Protocol(error))
}

impl ResultMessage {
    pub fn typed_usage(&self) -> Result<Option<ApiUsage>> {
        decode(self.usage.as_ref(), "invalid result usage")
    }

    pub fn typed_model_usage(&self) -> Result<Option<BTreeMap<String, ModelUsage>>> {
        decode(self.model_usage.as_ref(), "invalid modelUsage")
    }

    pub fn permission_denials(&self) -> Result<Option<Vec<PermissionDenial>>> {
        decode(
            self.extra.get("permission_denials"),
            "invalid permission_denials",
        )
    }

    pub fn deferred_tool_use(&self) -> Result<Option<DeferredToolUse>> {
        decode(
            self.extra.get("deferred_tool_use"),
            "invalid deferred_tool_use",
        )
    }
}

impl AssistantMessageBody {
    pub fn typed_usage(&self) -> Result<Option<ApiUsage>> {
        decode(self.usage.as_ref(), "invalid assistant usage")
    }
}

impl UserMessage {
    pub fn origin(&self) -> Result<Option<MessageOrigin>> {
        decode(self.extra.get("origin"), "invalid user origin")
    }
}
