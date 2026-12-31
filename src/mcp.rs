//! In-process tool servers for Claude Code's SDK MCP transport.

use std::{collections::HashMap, fmt, sync::Arc};

use jsonschema::Validator;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    Error, Result,
    options::{Callback, McpCallback},
};

/// Latest MCP handshake protocol version supported by this server.
const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";

/// MCP handshake protocol versions accepted during `initialize` negotiation.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

// Standard JSON-RPC 2.0 error codes.
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const REQUEST_CANCELLED: i64 = -32800;

pub(crate) fn valid_request_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

pub(crate) fn duplicate_request(id: Value) -> Value {
    jsonrpc_error(id, INVALID_REQUEST, "request id is already in flight")
}

pub(crate) fn cancelled_request(id: Value) -> Value {
    jsonrpc_error(id, REQUEST_CANCELLED, "request cancelled")
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn validate_tool_name(name: &str) -> Result<()> {
    if !(1..=128).contains(&name.len())
        || !name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-' | b'.'))
    {
        return Err(Error::InvalidOption("invalid MCP tool name"));
    }
    Ok(())
}

/// Embedded resource payload for [`McpContent::Resource`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpEmbeddedResource {
    /// UTF-8 text resource.
    Text {
        uri: String,
        text: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    /// Base64-encoded binary resource.
    Blob {
        uri: String,
        blob: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
}

impl McpEmbeddedResource {
    /// Creates a text embedded resource.
    pub fn text(uri: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Text {
            uri: uri.into(),
            text: text.into(),
            mime_type: None,
        }
    }

    /// Creates a base64 binary embedded resource.
    pub fn blob(
        uri: impl Into<String>,
        blob: impl Into<String>,
        mime_type: impl Into<String>,
    ) -> Self {
        Self::Blob {
            uri: uri.into(),
            blob: blob.into(),
            mime_type: Some(mime_type.into()),
        }
    }
}

/// A single content item returned from an MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpContent {
    /// Plain text output.
    Text { text: String },
    /// Base64-encoded image output with its MIME type.
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    /// Base64-encoded audio output with its MIME type.
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    /// Link to an external or server-hosted resource.
    ResourceLink {
        uri: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    /// Embedded text or binary resource payload.
    Resource { resource: McpEmbeddedResource },
}

impl McpContent {
    /// Creates a text content block.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Creates a base64 image content block.
    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Image {
            data: data.into(),
            mime_type: mime_type.into(),
        }
    }

    /// Creates a base64 audio content block.
    pub fn audio(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Audio {
            data: data.into(),
            mime_type: mime_type.into(),
        }
    }

    /// Creates a `resource_link` content block.
    pub fn resource_link(uri: impl Into<String>, name: impl Into<String>) -> Self {
        Self::ResourceLink {
            uri: uri.into(),
            name: name.into(),
            description: None,
            mime_type: None,
        }
    }

    /// Creates an embedded resource content block.
    pub fn resource(resource: McpEmbeddedResource) -> Self {
        Self::Resource { resource }
    }
}

/// MCP tool annotations advertised in `tools/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    /// Human-readable display title for the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Indicates the tool does not modify its environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    /// Indicates the tool may perform destructive updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    /// Indicates repeated calls with the same arguments have no extra effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    /// Indicates the tool may interact with an open world of external entities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

impl McpToolAnnotations {
    /// Creates empty tool annotations.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the tool display title.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Sets `readOnlyHint`.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only_hint = Some(read_only);
        self
    }

    /// Sets `destructiveHint`.
    pub fn with_destructive(mut self, destructive: bool) -> Self {
        self.destructive_hint = Some(destructive);
        self
    }

    /// Sets `idempotentHint`.
    pub fn with_idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent_hint = Some(idempotent);
        self
    }

    /// Sets `openWorldHint`.
    pub fn with_open_world(mut self, open_world: bool) -> Self {
        self.open_world_hint = Some(open_world);
        self
    }

    /// Returns `true` when no annotation fields are set.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.read_only_hint.is_none()
            && self.destructive_hint.is_none()
            && self.idempotent_hint.is_none()
            && self.open_world_hint.is_none()
    }
}

/// Per-tool permission policy for an MCP server tool.
///
/// On in-process SDK MCP servers, the CLI honors `AlwaysAsk` and `AlwaysDeny`;
/// `AlwaysAllow` is only honored on remote HTTP/SSE servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolPermissionPolicy {
    AlwaysAllow,
    AlwaysAsk,
    AlwaysDeny,
}

/// Organization admin per-tool permission ceiling (remote HTTP/SSE servers only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpOrgMaxPermission {
    Allow,
    Ask,
    Blocked,
}

/// Per-tool permission policy entry sent in `initialize` (`sdkMcpServerConfigs`)
/// and `mcp_set_servers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerToolPolicy {
    /// Unqualified MCP tool name on this server.
    pub name: String,
    /// Per-tool permission rule (`always_allow`, `always_ask`, or `always_deny`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<McpToolPermissionPolicy>,
    /// Optional org ceiling for remote HTTP/SSE servers (`allow`, `ask`, or `blocked`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_max_permission: Option<McpOrgMaxPermission>,
}

impl McpServerToolPolicy {
    /// Creates a policy entry naming a tool without an explicit policy override.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            permission_policy: None,
            org_max_permission: None,
        }
    }

    /// Creates an `always_ask` policy entry for the named tool.
    pub fn always_ask(name: impl Into<String>) -> Self {
        Self::new(name).with_permission_policy(McpToolPermissionPolicy::AlwaysAsk)
    }

    /// Creates an `always_deny` policy entry for the named tool.
    pub fn always_deny(name: impl Into<String>) -> Self {
        Self::new(name).with_permission_policy(McpToolPermissionPolicy::AlwaysDeny)
    }

    /// Creates an `always_allow` policy entry for a remote HTTP/SSE server tool.
    pub fn always_allow(name: impl Into<String>) -> Self {
        Self::new(name).with_permission_policy(McpToolPermissionPolicy::AlwaysAllow)
    }

    /// Sets the `permission_policy` field.
    pub fn with_permission_policy(mut self, policy: McpToolPermissionPolicy) -> Self {
        self.permission_policy = Some(policy);
        self
    }

    /// Sets the `org_max_permission` ceiling (remote HTTP/SSE servers only).
    pub fn with_org_max_permission(mut self, max: McpOrgMaxPermission) -> Self {
        self.org_max_permission = Some(max);
        self
    }

    pub(crate) fn validate(&self, sdk_server: bool) -> Result<()> {
        validate_tool_name(&self.name)?;
        if sdk_server {
            if self.permission_policy == Some(McpToolPermissionPolicy::AlwaysAllow) {
                return Err(Error::InvalidOption(
                    "SDK MCP tool policies only support always_ask and always_deny",
                ));
            }
            if self.org_max_permission.is_some() {
                return Err(Error::InvalidOption(
                    "org_max_permission is not supported on SDK MCP servers",
                ));
            }
        }
        Ok(())
    }
}

/// Optional metadata, search hints, output schema, and permission policy for an
/// in-process [`McpServer`] tool registered with [`McpServer::tool_with_options`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpToolOptions {
    /// MCP tool annotations advertised in `tools/list`.
    pub annotations: Option<McpToolAnnotations>,
    /// Short phrase placed in `_meta["anthropic/searchHint"]` to aid tool search.
    pub search_hint: Option<String>,
    /// Sets `_meta["anthropic/alwaysLoad"]` to opt this tool into/out of deferred loading.
    pub always_load: Option<bool>,
    /// Sets `_meta["anthropic/maxResultSizeChars"]` inline result threshold for Claude Code.
    pub max_result_size_chars: Option<u64>,
    /// Optional JSON Schema (`"type": "object"`) describing `structuredContent` outputs.
    pub output_schema: Option<Value>,
    /// Optional per-tool permission policy (`AlwaysAsk` or `AlwaysDeny` on SDK servers).
    pub permission_policy: Option<McpToolPermissionPolicy>,
    /// Additional `_meta` entries advertised in `tools/list`.
    pub meta: Map<String, Value>,
}

impl McpToolOptions {
    /// Creates empty tool options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets MCP tool annotations.
    pub fn with_annotations(mut self, annotations: McpToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// Sets the tool search hint (`_meta["anthropic/searchHint"]`).
    pub fn with_search_hint(mut self, hint: impl Into<String>) -> Self {
        self.search_hint = Some(hint.into());
        self
    }

    /// Sets `_meta["anthropic/alwaysLoad"]`.
    pub fn with_always_load(mut self, always_load: bool) -> Self {
        self.always_load = Some(always_load);
        self
    }

    /// Sets `_meta["anthropic/maxResultSizeChars"]`.
    pub fn with_max_result_size_chars(mut self, max_chars: u64) -> Self {
        self.max_result_size_chars = Some(max_chars);
        self
    }

    /// Sets the tool's `outputSchema` (must have `"type": "object"`).
    pub fn with_output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// Sets the tool's per-tool permission policy (`AlwaysAsk` or `AlwaysDeny`).
    pub fn with_permission_policy(mut self, policy: McpToolPermissionPolicy) -> Self {
        self.permission_policy = Some(policy);
        self
    }

    /// Inserts a custom key-value pair into `_meta`.
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }
}

/// Tool invocation result returned by an in-process [`McpServer`] tool handler.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolResult {
    /// Content blocks returned to the client and model.
    #[serde(default)]
    pub content: Vec<McpContent>,
    /// Optional structured JSON object payload (`structuredContent` on the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// Marks this result as a tool-level error shown to the model.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// Optional MCP `_meta` object attached to the tool result.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

impl McpToolResult {
    /// Creates a non-error tool result with the given content blocks.
    pub fn new(content: Vec<McpContent>) -> Self {
        Self {
            content,
            structured_content: None,
            is_error: false,
            meta: None,
        }
    }

    /// Creates a successful single-block text result.
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(vec![McpContent::text(text)])
    }

    /// Creates a successful structured result carrying `structuredContent`.
    ///
    /// `structured_content` must be a JSON object when serialized over MCP.
    pub fn structured(structured_content: Value) -> Self {
        Self {
            content: Vec::new(),
            structured_content: Some(structured_content),
            is_error: false,
            meta: None,
        }
    }

    /// Creates a tool-level error result (`isError: true`) with a text message.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![McpContent::text(message)],
            structured_content: None,
            is_error: true,
            meta: None,
        }
    }

    /// Creates a successful single-block image result.
    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::new(vec![McpContent::image(data, mime_type)])
    }

    /// Appends another content block to this result.
    pub fn with_content(mut self, block: McpContent) -> Self {
        self.content.push(block);
        self
    }

    /// Attaches a structured JSON object payload (`structuredContent`).
    pub fn with_structured_content(mut self, structured_content: Value) -> Self {
        self.structured_content = Some(structured_content);
        self
    }

    /// Sets the `isError` flag on this result.
    pub fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }

    /// Attaches an MCP `_meta` object to this result.
    pub fn with_meta(mut self, meta: Map<String, Value>) -> Self {
        self.meta = (!meta.is_empty()).then_some(meta);
        self
    }
}

struct RegisteredTool {
    name: String,
    description: String,
    input_schema: Value,
    validator: Validator,
    output_schema: Option<Value>,
    output_validator: Option<Validator>,
    annotations: Option<McpToolAnnotations>,
    meta: Map<String, Value>,
    handler: Callback<Value, Result<McpToolResult>>,
}

/// In-process MCP tool server that validates tool inputs against JSON Schema
/// before invoking async tool handlers.
#[derive(Clone)]
pub struct McpServer {
    name: String,
    version: String,
    instructions: Option<String>,
    always_load: bool,
    tools: Vec<Arc<RegisteredTool>>,
    tool_index: HashMap<String, usize>,
    tool_policies: Vec<McpServerToolPolicy>,
}

impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tool_names: Vec<&str> = self.tools.iter().map(|t| t.name.as_str()).collect();
        f.debug_struct("McpServer")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("tools", &tool_names)
            .finish()
    }
}

impl McpServer {
    /// Creates an empty in-process MCP server with a non-empty name and version.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Result<Self> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server name cannot be empty"));
        }
        let version = version.into();
        if version.trim().is_empty() {
            return Err(Error::InvalidOption("MCP server version cannot be empty"));
        }
        Ok(Self {
            name,
            version,
            instructions: None,
            always_load: false,
            tools: Vec::new(),
            tool_index: HashMap::new(),
            tool_policies: Vec::new(),
        })
    }

    /// Returns the registered MCP server name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the MCP server version reported during `initialize`.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns the per-tool permission policies declared on this server.
    pub fn tool_policies(&self) -> &[McpServerToolPolicy] {
        &self.tool_policies
    }

    /// Sets optional server instructions returned from MCP `initialize`.
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        let instructions = instructions.into();
        self.instructions = (!instructions.is_empty()).then_some(instructions);
        self
    }

    /// When `true`, sets `_meta["anthropic/alwaysLoad"] = true` on every tool
    /// unless overridden per tool.
    pub fn always_load(mut self, always_load: bool) -> Self {
        self.always_load = always_load;
        self
    }

    /// Declares or replaces a per-tool permission policy (`AlwaysAsk` or `AlwaysDeny`)
    /// for a tool on this server.
    pub fn tool_policy(
        mut self,
        tool_name: impl Into<String>,
        policy: McpToolPermissionPolicy,
    ) -> Result<Self> {
        let entry = McpServerToolPolicy::new(tool_name).with_permission_policy(policy);
        entry.validate(true)?;
        self.upsert_tool_policy(entry);
        Ok(self)
    }

    /// Declares `always_ask` for the named tool on this server.
    pub fn always_ask_tool(self, tool_name: impl Into<String>) -> Result<Self> {
        self.tool_policy(tool_name, McpToolPermissionPolicy::AlwaysAsk)
    }

    /// Declares `always_deny` for the named tool on this server.
    pub fn always_deny_tool(self, tool_name: impl Into<String>) -> Result<Self> {
        self.tool_policy(tool_name, McpToolPermissionPolicy::AlwaysDeny)
    }

    /// Replaces the server's per-tool permission policies.
    pub fn with_tool_policies(
        mut self,
        policies: impl IntoIterator<Item = McpServerToolPolicy>,
    ) -> Result<Self> {
        let mut validated = Vec::new();
        for policy in policies {
            policy.validate(true)?;
            validated.push(policy);
        }
        self.tool_policies.clear();
        for policy in validated {
            self.upsert_tool_policy(policy);
        }
        Ok(self)
    }

    fn upsert_tool_policy(&mut self, entry: McpServerToolPolicy) {
        if let Some(existing) = self
            .tool_policies
            .iter_mut()
            .find(|existing| existing.name == entry.name)
        {
            *existing = entry;
        } else {
            self.tool_policies.push(entry);
        }
    }

    /// Registers a tool and compiles its JSON Schema input validator.
    ///
    /// Fails if the tool name is invalid or duplicated, or if `input_schema` fails
    /// compilation (including schemas whose root is not `"type": "object"`).
    pub fn tool<F, Fut>(
        self,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        handler: F,
    ) -> Result<Self>
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<McpToolResult>> + Send + 'static,
    {
        self.tool_with_options(
            name,
            description,
            input_schema,
            McpToolOptions::default(),
            handler,
        )
    }

    /// Registers a tool with optional MCP annotations, search hints, output schema,
    /// and per-tool permission policy.
    pub fn tool_with_options<F, Fut>(
        mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        options: McpToolOptions,
        handler: F,
    ) -> Result<Self>
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<McpToolResult>> + Send + 'static,
    {
        let name = name.into();
        validate_tool_name(&name)?;
        if self.tool_index.contains_key(&name) {
            return Err(Error::InvalidOption("duplicate MCP tool name"));
        }
        let validator = crate::compile_schema(&input_schema)?;
        let (output_schema, output_validator) = match options.output_schema {
            Some(schema) => {
                let compiled = crate::compile_schema(&schema)?;
                (Some(schema), Some(compiled))
            }
            None => (None, None),
        };
        if let Some(hint) = &options.search_hint
            && hint.trim().is_empty()
        {
            return Err(Error::InvalidOption("MCP search_hint cannot be empty"));
        }
        if options.max_result_size_chars == Some(0) {
            return Err(Error::InvalidOption(
                "MCP max_result_size_chars must be positive",
            ));
        }
        let policy_entry = match options.permission_policy {
            Some(policy) => {
                let entry = McpServerToolPolicy::new(name.clone()).with_permission_policy(policy);
                entry.validate(true)?;
                Some(entry)
            }
            None => None,
        };
        let mut meta = options.meta;
        if let Some(hint) = options.search_hint {
            meta.insert("anthropic/searchHint".into(), Value::String(hint));
        }
        if let Some(always_load) = options.always_load {
            meta.insert("anthropic/alwaysLoad".into(), Value::Bool(always_load));
        }
        if let Some(max_chars) = options.max_result_size_chars {
            meta.insert("anthropic/maxResultSizeChars".into(), json!(max_chars));
        }
        let annotations = options.annotations.filter(|ann| !ann.is_empty());

        let index = self.tools.len();
        self.tool_index.insert(name.clone(), index);
        self.tools.push(Arc::new(RegisteredTool {
            name,
            description: description.into(),
            input_schema,
            validator,
            output_schema,
            output_validator,
            annotations,
            meta,
            handler: Arc::new(move |args| Box::pin(handler(args))),
        }));
        if let Some(entry) = policy_entry {
            self.upsert_tool_policy(entry);
        }
        Ok(self)
    }

    /// Processes a single JSON-RPC 2.0 MCP message.
    ///
    /// Returns `Ok(None)` for acknowledged notifications and `Ok(Some(response))`
    /// for requests and JSON-RPC error replies.
    pub async fn handle_message(&self, message: Value) -> Result<Option<Value>> {
        let Value::Object(mut obj) = message else {
            return Ok(Some(jsonrpc_error(
                Value::Null,
                INVALID_REQUEST,
                "JSON-RPC message must be an object",
            )));
        };

        let id = match obj.remove("id") {
            None => None,
            Some(id) if valid_request_id(&id) => Some(id),
            Some(_) => {
                return Ok(Some(jsonrpc_error(
                    Value::Null,
                    INVALID_REQUEST,
                    "invalid JSON-RPC request id",
                )));
            }
        };

        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Ok(Some(jsonrpc_error(
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "jsonrpc version must be \"2.0\"",
            )));
        }

        let params = obj.remove("params");
        let Some(method) = obj
            .get("method")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        else {
            return Ok(Some(jsonrpc_error(
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "missing or invalid JSON-RPC method",
            )));
        };

        // JSON-RPC 2.0 notifications omit `id` and expect no reply object.
        let Some(id) = id else {
            return Ok(None);
        };

        let reply = match method {
            "initialize" => self.handle_initialize(id, params),
            "ping" => handle_ping(id, params),
            "tools/list" => self.handle_tools_list(id, params),
            "tools/call" => self.handle_tools_call(id, params).await,
            m if m.starts_with("notifications/") => {
                jsonrpc_error(id, INVALID_REQUEST, "notifications must not include an id")
            }
            _ => jsonrpc_error(id, METHOD_NOT_FOUND, "method not found"),
        };
        Ok(Some(reply))
    }

    fn handle_initialize(&self, id: Value, params: Option<Value>) -> Value {
        let Some(requested) = params
            .as_ref()
            .and_then(|params| params.get("protocolVersion"))
            .and_then(Value::as_str)
            .filter(|version| !version.trim().is_empty())
        else {
            return jsonrpc_error(id, INVALID_PARAMS, "missing or invalid protocolVersion");
        };
        // MCP version negotiation offers the latest supported version when
        // the client proposes a version this server cannot speak.
        let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            DEFAULT_PROTOCOL_VERSION
        };

        let mut result = json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": self.name,
                "version": self.version,
            }
        });
        if let Some(instructions) = &self.instructions {
            result["instructions"] = Value::String(instructions.clone());
        }
        jsonrpc_result(id, result)
    }

    fn handle_tools_list(&self, id: Value, params: Option<Value>) -> Value {
        match params {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                if let Some(cursor) = map.get("cursor")
                    && !cursor.is_null()
                {
                    return jsonrpc_error(id, INVALID_PARAMS, "invalid pagination cursor");
                }
            }
            Some(_) => {
                return jsonrpc_error(id, INVALID_PARAMS, "tools/list params must be an object");
            }
        }

        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|tool| {
                let mut entry = Map::new();
                entry.insert("name".into(), Value::String(tool.name.clone()));
                entry.insert(
                    "description".into(),
                    Value::String(tool.description.clone()),
                );
                entry.insert("inputSchema".into(), tool.input_schema.clone());
                if let Some(output_schema) = &tool.output_schema {
                    entry.insert("outputSchema".into(), output_schema.clone());
                }
                if let Some(annotations) = &tool.annotations {
                    entry.insert("annotations".into(), json!(annotations));
                }
                let mut meta = Map::new();
                if self.always_load {
                    meta.insert("anthropic/alwaysLoad".into(), Value::Bool(true));
                }
                for (key, value) in &tool.meta {
                    meta.insert(key.clone(), value.clone());
                }
                if !meta.is_empty() {
                    entry.insert("_meta".into(), Value::Object(meta));
                }
                Value::Object(entry)
            })
            .collect();

        jsonrpc_result(id, json!({ "tools": tools }))
    }

    async fn handle_tools_call(&self, id: Value, params: Option<Value>) -> Value {
        let Some(Value::Object(mut map)) = params else {
            return jsonrpc_error(id, INVALID_PARAMS, "tools/call params must be an object");
        };

        let Some(name) = map
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return jsonrpc_error(id, INVALID_PARAMS, "missing or invalid tool name");
        };

        let Some(&index) = self.tool_index.get(name) else {
            return jsonrpc_error(id, INVALID_PARAMS, "unknown tool");
        };
        let tool = &self.tools[index];

        let arguments = match map.remove("arguments") {
            None => Value::Object(Map::new()),
            Some(value @ Value::Object(_)) => value,
            Some(_) => {
                return jsonrpc_error(id, INVALID_PARAMS, "tool arguments must be a JSON object");
            }
        };

        // Model-correctable schema failures are MCP tool results. Malformed
        // envelopes and unknown tools have JSON-RPC errors instead.
        let output = if tool.validator.is_valid(&arguments) {
            (tool.handler)(arguments).await
        } else {
            Ok(McpToolResult::error(
                "Tool arguments failed input schema validation",
            ))
        };
        match output {
            Ok(result) => {
                if let Some(structured) = &result.structured_content
                    && !structured.is_object()
                {
                    return jsonrpc_error(
                        id,
                        INTERNAL_ERROR,
                        "tool structuredContent must be a JSON object",
                    );
                }
                if !result.is_error
                    && let Some(output_validator) = &tool.output_validator
                {
                    match &result.structured_content {
                        Some(structured) if output_validator.is_valid(structured) => {}
                        Some(_) => {
                            return jsonrpc_error(
                                id,
                                INTERNAL_ERROR,
                                "tool structuredContent failed output schema validation",
                            );
                        }
                        None => {
                            return jsonrpc_error(
                                id,
                                INTERNAL_ERROR,
                                "tool with outputSchema must return structuredContent",
                            );
                        }
                    }
                }
                match serde_json::to_value(result) {
                    Ok(payload) => jsonrpc_result(id, payload),
                    Err(_) => jsonrpc_error(id, INTERNAL_ERROR, "failed to serialize tool result"),
                }
            }
            // Redact internal SDK errors so private paths or diagnostics never leak over JSON-RPC.
            Err(_) => jsonrpc_error(id, INTERNAL_ERROR, "tool execution failed"),
        }
    }

    pub(crate) fn into_callback(self) -> McpCallback {
        let server = Arc::new(self);
        Arc::new(move |message| {
            let server = server.clone();
            Box::pin(async move { server.handle_message(message).await })
        })
    }
}

fn handle_ping(id: Value, params: Option<Value>) -> Value {
    match params {
        None | Some(Value::Null) | Some(Value::Object(_)) => jsonrpc_result(id, json!({})),
        Some(_) => jsonrpc_error(id, INVALID_PARAMS, "ping params must be an object"),
    }
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &'static str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

#[cfg(test)]
mod tests;
