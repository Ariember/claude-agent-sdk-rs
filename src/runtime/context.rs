//! Typed payload for the CLI's `get_context_usage` control.

use serde::Deserialize;
use serde_json::{Map, Value};

use super::ContextUsageDetail;
use crate::{ApiUsage, ClaudeClient, Error, Result, message::string_enum};

impl ClaudeClient {
    /// Get typed context-window counts and metadata for this session.
    /// `None` uses the CLI default. Summary requests use local estimates.
    /// For raw JSON use [`Self::get_context_usage`] or
    /// [`Self::get_context_usage_with_detail`].
    pub async fn get_context_usage_typed(
        &self,
        detail: Option<ContextUsageDetail>,
    ) -> Result<ContextUsage> {
        let reply = self.get_context_usage_inner(detail).await?;
        serde_json::from_value(reply)
            .map_err(|_| Error::Protocol("invalid get_context_usage response"))
    }
}

/// Current context window, including the CLI's estimates for individual rows.
/// Paths, tool names, and additional metadata may be private. Debug output
/// shows only aggregate counts.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub categories: Vec<ContextUsageCategory>,
    pub total_tokens: u64,
    /// Effective capacity, accounting for any reserved space.
    pub max_tokens: u64,
    /// Model capacity before adjustments.
    pub raw_max_tokens: u64,
    pub percentage: f64,
    pub grid_rows: Vec<Vec<ContextGridCell>>,
    pub model: String,
    pub memory_files: Vec<ContextMemoryFile>,
    pub mcp_tools: Vec<ContextMcpTool>,
    pub mcp_instructions: Option<Vec<ContextMcpInstructions>>,
    pub deferred_builtin_tools: Option<Vec<ContextDeferredBuiltinTool>>,
    pub system_tools: Option<Vec<ContextNamedTokens>>,
    pub system_prompt_sections: Option<Vec<ContextNamedTokens>>,
    pub agents: Vec<ContextAgent>,
    pub slash_commands: Option<ContextSlashCommands>,
    pub skills: Option<ContextSkills>,
    pub auto_compact_threshold: Option<u64>,
    pub is_auto_compact_enabled: bool,
    pub message_breakdown: Option<ContextMessageBreakdown>,
    pub api_usage: Option<ApiUsage>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl std::fmt::Debug for ContextUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextUsage")
            .field("total_tokens", &self.total_tokens)
            .field("max_tokens", &self.max_tokens)
            .field("raw_max_tokens", &self.raw_max_tokens)
            .field("percentage", &self.percentage)
            .finish_non_exhaustive()
    }
}

string_enum! {
    /// Stable category identifiers supplied by newer CLIs.
    pub enum ContextUsageCategoryId {
        SystemPrompt => "system_prompt",
        SystemTools => "system_tools",
        McpTools => "mcp_tools",
        McpInstructions => "mcp_instructions",
        McpToolsDeferred => "mcp_tools_deferred",
        SystemToolsDeferred => "system_tools_deferred",
        CustomAgents => "custom_agents",
        MemoryFiles => "memory_files",
        Skills => "skills",
        Messages => "messages",
        AutocompactBuffer => "autocompact_buffer",
        CompactBuffer => "compact_buffer",
        FreeSpace => "free_space",
    }
}

string_enum! {
    /// How the row contributes to the context window.
    pub enum ContextUsageKind {
        Used => "used",
        Free => "free",
        Buffer => "buffer",
        Deferred => "deferred",
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageCategory {
    pub id: Option<ContextUsageCategoryId>,
    pub name: String,
    pub tokens: u64,
    pub color: String,
    pub is_deferred: Option<bool>,
    /// Older CLIs can omit this classification.
    pub kind: Option<ContextUsageKind>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextGridCell {
    pub color: String,
    pub is_filled: bool,
    pub category_name: String,
    pub tokens: f64,
    pub percentage: f64,
    pub square_fullness: f64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ContextMemoryFile {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMcpTool {
    pub name: String,
    pub server_name: String,
    pub tokens: u64,
    pub is_loaded: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Estimated share of the total instructions row for one server.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMcpInstructions {
    pub server_name: String,
    pub tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextDeferredBuiltinTool {
    pub name: String,
    pub tokens: u64,
    pub is_loaded: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An individual system tool, prompt section, or attachment type.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ContextNamedTokens {
    pub name: String,
    pub tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextAgent {
    pub agent_type: String,
    pub source: String,
    pub plugin_id: Option<String>,
    pub path: Option<String>,
    pub tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSlashCommands {
    pub total_commands: u64,
    pub included_commands: u64,
    pub tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSkills {
    pub total_skills: u64,
    pub included_skills: u64,
    pub tokens: u64,
    pub skill_frontmatter: Vec<ContextSkillFrontmatter>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSkillFrontmatter {
    pub name: String,
    pub source: String,
    pub plugin_name: Option<String>,
    pub plugin_id: Option<String>,
    pub path: Option<String>,
    pub tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMessageBreakdown {
    pub tool_call_tokens: u64,
    pub tool_result_tokens: u64,
    pub attachment_tokens: u64,
    pub assistant_message_tokens: u64,
    pub user_message_tokens: u64,
    pub redirected_context_tokens: u64,
    pub unattributed_tokens: u64,
    pub tool_calls_by_type: Vec<ContextToolCallTokens>,
    pub attachments_by_type: Vec<ContextNamedTokens>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextToolCallTokens {
    pub name: String,
    pub call_tokens: u64,
    pub result_tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClaudeOptions, runtime::runtime_tests::script_transport};
    use serde_json::json;

    #[tokio::test]
    async fn typed_context_keeps_nested_details_and_rejects_malformed_counts() {
        let summary = json!({
            "categories":[{"name":"Messages","tokens":50,"color":"blue"}],
            "totalTokens":50,"maxTokens":400,"rawMaxTokens":500,"percentage":12.5,
            "gridRows":[],"model":"demo","memoryFiles":[],"mcpTools":[],"agents":[],
            "isAutoCompactEnabled":true,"apiUsage":null
        });
        let mut full = summary.clone();
        full["categories"] = json!([
            {"id":"messages","name":"Messages","kind":"used","tokens":50,"color":"blue","later":1},
            {"id":"new_row","name":"Future","kind":"new_kind","tokens":0,"color":"green"}
        ]);
        full["gridRows"] = json!([[{"color":"blue","isFilled":true,"categoryName":"Messages",
            "tokens":50,"percentage":12.5,"squareFullness":0.5}]]);
        full["memoryFiles"] = json!([{"path":"private-path","type":"Project","tokens":0}]);
        full["mcpTools"] = json!([{"name":"tool","serverName":"demo","tokens":0,"isLoaded":false}]);
        full["skills"] = json!({"totalSkills":2,"includedSkills":1,"tokens":0,
            "skillFrontmatter":[{"name":"test","source":"plugin","pluginId":"plug","tokens":0}]});
        full["messageBreakdown"] = json!({
            "toolCallTokens":10,"toolResultTokens":5,"attachmentTokens":3,
            "assistantMessageTokens":20,"userMessageTokens":12,
            "redirectedContextTokens":0,"unattributedTokens":0,
            "toolCallsByType":[{"name":"tool","callTokens":10,"resultTokens":5}],
            "attachmentsByType":[{"name":"image","tokens":3}]
        });
        full["apiUsage"] = json!({"input_tokens":50,"output_tokens":2,
            "cache_creation_input_tokens":0,"cache_read_input_tokens":0});
        full["future"] = json!("private-data");
        let mut invalid = full.clone();
        invalid["mcpTools"][0]["tokens"] = json!("invalid private value");
        let (transport, peer) = script_transport(vec![
            (
                json!({"subtype":"get_context_usage","detail":"summary"}),
                summary,
                false,
            ),
            (
                json!({"subtype":"get_context_usage","detail":"full"}),
                full,
                false,
            ),
            (json!({"subtype":"get_context_usage"}), invalid, false),
        ]);
        let client =
            ClaudeClient::connect(ClaudeOptions::builder().custom_transport(transport).build())
                .await
                .unwrap();
        let brief = client
            .get_context_usage_typed(Some(ContextUsageDetail::Summary))
            .await
            .unwrap();
        assert_eq!(brief.categories[0].id, None);
        assert!(brief.api_usage.is_none());
        assert!(brief.skills.is_none());
        let detail = client
            .get_context_usage_typed(Some(ContextUsageDetail::Full))
            .await
            .unwrap();
        assert_eq!(
            detail.categories[0].id,
            Some(ContextUsageCategoryId::Messages)
        );
        assert_eq!(detail.categories[0].kind, Some(ContextUsageKind::Used));
        assert_eq!(detail.categories[0].extra["later"], 1);
        assert_eq!(
            detail.categories[1].kind,
            Some(ContextUsageKind::Other("new_kind".into()))
        );
        assert_eq!(detail.grid_rows[0][0].square_fullness, 0.5);
        assert_eq!(detail.memory_files[0].kind, "Project");
        assert_eq!(detail.mcp_tools[0].is_loaded, Some(false));
        assert_eq!(
            detail.skills.as_ref().unwrap().skill_frontmatter[0]
                .plugin_id
                .as_deref(),
            Some("plug")
        );
        assert_eq!(
            detail
                .message_breakdown
                .as_ref()
                .unwrap()
                .tool_calls_by_type[0]
                .result_tokens,
            5
        );
        assert_eq!(detail.api_usage.as_ref().unwrap().output_tokens, Some(2));
        assert_eq!(detail.extra["future"], "private-data");
        assert!(!format!("{detail:?}").contains("private"));
        assert!(matches!(
            client.get_context_usage_typed(None).await,
            Err(Error::Protocol("invalid get_context_usage response"))
        ));
        client.close().await.unwrap();
        peer.await.unwrap();
    }
}
