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

fn is_false(value: &bool) -> bool {
    !*value
}

/// A single content item returned from an MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum McpContent {
    /// Plain text output.
    Text { text: String },
    /// Base64-encoded image output with its MIME type.
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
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
}

/// Tool invocation result returned by an in-process [`McpServer`] tool handler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolResult {
    /// Content blocks returned to the client and model.
    pub content: Vec<McpContent>,
    /// Marks this result as a tool-level error shown to the model.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
}

impl McpToolResult {
    /// Creates a non-error tool result with the given content blocks.
    pub fn new(content: Vec<McpContent>) -> Self {
        Self {
            content,
            is_error: false,
        }
    }

    /// Creates a successful single-block text result.
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(vec![McpContent::text(text)])
    }

    /// Creates a tool-level error result (`isError: true`) with a text message.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![McpContent::text(message)],
            is_error: true,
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

    /// Sets the `isError` flag on this result.
    pub fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }
}

struct RegisteredTool {
    name: String,
    description: String,
    input_schema: Value,
    validator: Validator,
    handler: Callback<Value, Result<McpToolResult>>,
}

/// In-process MCP tool server that validates tool inputs against JSON Schema
/// before invoking async tool handlers.
#[derive(Clone)]
pub struct McpServer {
    name: String,
    version: String,
    tools: Vec<Arc<RegisteredTool>>,
    tool_index: HashMap<String, usize>,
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
            tools: Vec::new(),
            tool_index: HashMap::new(),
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

    /// Registers a tool and compiles its JSON Schema input validator.
    ///
    /// Fails if the tool name is invalid or duplicated, or if `input_schema` fails
    /// compilation (including schemas whose root is not `"type": "object"`).
    pub fn tool<F, Fut>(
        mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        handler: F,
    ) -> Result<Self>
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<McpToolResult>> + Send + 'static,
    {
        let name = name.into();
        if !(1..=128).contains(&name.len())
            || !name
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-' | b'.'))
        {
            return Err(Error::InvalidOption("invalid MCP tool name"));
        }
        if self.tool_index.contains_key(&name) {
            return Err(Error::InvalidOption("duplicate MCP tool name"));
        }
        let validator = crate::compile_schema(&input_schema)?;
        let index = self.tools.len();
        self.tool_index.insert(name.clone(), index);
        self.tools.push(Arc::new(RegisteredTool {
            name,
            description: description.into(),
            input_schema,
            validator,
            handler: Arc::new(move |args| Box::pin(handler(args))),
        }));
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
            Some(id) if id.is_string() || id.is_i64() || id.is_u64() => Some(id),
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

        jsonrpc_result(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": self.name,
                    "version": self.version,
                }
            }),
        )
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
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                })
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
            Ok(result) => match serde_json::to_value(result) {
                Ok(payload) => jsonrpc_result(id, payload),
                Err(_) => jsonrpc_error(id, INTERNAL_ERROR, "failed to serialize tool result"),
            },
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
