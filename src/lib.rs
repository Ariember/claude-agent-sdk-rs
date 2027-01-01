#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod agents;
mod callbacks;
mod client;
mod control;
mod error;
mod mcp;
mod message;
mod options;
mod runtime;
mod sessions;
mod tasks;
mod transport;

pub use agents::*;
pub use callbacks::*;
pub use client::{
    AccountInfo, ClaimOptions, ClaimReceipt, ClaudeClient, ControlledQuery, InterruptReceipt,
    MessageStream, ModelInfo, PrewarmedClient, QueryInput, SpareProcess, prewarm, prewarm_spare,
    query, query_controlled, query_stream,
};
pub use error::{ControlError, Error, Result};
pub use mcp::{
    McpContent, McpEmbeddedResource, McpOrgMaxPermission, McpServer, McpServerToolPolicy,
    McpToolAnnotations, McpToolOptions, McpToolPermissionPolicy, McpToolResult,
};
pub use message::*;
pub use options::{
    ClaudeOptions, ClaudeOptionsBuilder, Effort, HookFailure, McpServersDelivery, PermissionMode,
    PermissionPrompts, SYSTEM_PROMPT_DYNAMIC_BOUNDARY, SandboxAwsPair, SandboxCredentialDecode,
    SandboxCredentialEnvVarEntry, SandboxCredentialFileEntry, SandboxCredentialMode,
    SandboxCredentialsConfig, SandboxCredentialsPreset, SandboxExtractNoMatch,
    SandboxFilesystemConfig, SandboxIgnoreViolations, SandboxNetworkAccess, SandboxNetworkConfig,
    SandboxNetworkDeny, SandboxNetworkException, SandboxNetworkPattern, SandboxNetworkYesLasts,
    SandboxRipgrep, SandboxRipgrepConfig, SandboxSettings, SandboxSigv4Config, SandboxSigv4Policy,
    SandboxTlsTerminateConfig, SettingSource, SettingsDelivery, ThinkingConfig, ThinkingDisplay,
    Tools, ToolsPreset,
};
pub use runtime::*;
pub use sessions::*;
pub use tasks::BackgroundTask;
pub use transport::CustomTransport;

// Do not resolve URLs or file paths, even if another crate enables jsonschema's
// network features. Validation errors can contain schema literals or input.
fn compile_schema(schema: &serde_json::Value) -> Result<jsonschema::Validator> {
    if schema["type"] != "object" {
        return Err(Error::InvalidOption("JSON Schema must have type object"));
    }
    jsonschema::options()
        .offline()
        .build(schema)
        .map_err(|_| Error::InvalidOption("invalid or unresolved JSON Schema"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn schemas_support_local_references_only() {
        let schema = json!({
            "type":"object", "$defs":{"count":{"type":"integer","minimum":1}},
            "properties":{"n":{"$ref":"#/$defs/count"}}
        });
        let validator = compile_schema(&schema).unwrap();
        assert!(validator.is_valid(&json!({"n":1})));
        assert!(!validator.is_valid(&json!({"n":0})));
        for reference in [
            "file:///private.json",
            "https://example.invalid/private.json",
        ] {
            let error = compile_schema(&json!({"type":"object","$ref":reference})).unwrap_err();
            assert!(matches!(error, Error::InvalidOption(_)));
            assert!(!format!("{error:?}").contains("private"));
        }
    }
}
