use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ClaudeClient, PrewarmedClient};
use crate::{AgentDefinition, ClaudeOptions, Error, PermissionMode, Result, control::Request};

/// Options bound when claiming a spare process. Other options are fixed at startup.
#[derive(Default, Serialize)]
pub struct ClaimOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_directories: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentDefinition>,
    /// Only Claude Code session credentials and the host session ID are accepted.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip)]
    pub model: Option<String>,
    #[serde(skip)]
    pub max_thinking_tokens: Option<u32>,
    /// Session flag settings. Hooks must be installed at prewarm time.
    #[serde(skip)]
    pub settings: Map<String, Value>,
}

/// An experimental CLI parked until a session directory is supplied.
pub struct SpareProcess(ClaudeClient);

/// The CLI's original claim receipt. Metadata may contain private account data.
#[derive(Clone, Deserialize)]
pub struct ClaimReceipt {
    pub session_id: String,
    /// Effective directory, or the requested path if omitted by an older CLI.
    pub cwd: PathBuf,
    pub parked_ms: Option<u64>,
    pub sdk_mcp_settled: Option<bool>,
    pub initialize: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Initialize a process without binding its session. An explicit launch cwd
/// selects the parking directory. Custom transports manage their own location.
pub async fn prewarm_spare(mut options: ClaudeOptions) -> Result<SpareProcess> {
    options.await_claim = true;
    if options.cwd.is_none() && options.custom_transport.is_none() {
        let parking = tempfile::tempdir()?;
        options.cwd = Some(parking.path().to_owned());
        options.restore_dir = Some(Arc::new(parking));
    }
    ClaudeClient::connect(options).await.map(SpareProcess)
}

impl SpareProcess {
    /// The returned future survives claim or drop and does not keep the spare alive.
    pub fn exited(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        self.0.control().transport.finished()
    }

    pub fn process_id(&self) -> u32 {
        self.0.process_id()
    }

    pub async fn close(self) -> Result<()> {
        self.0.close().await
    }

    /// Consume this spare exactly once. A failed claim drops the connection.
    pub async fn claim(
        self,
        cwd: impl AsRef<Path>,
        options: ClaimOptions,
    ) -> Result<PrewarmedClient> {
        self.claim_with_receipt(cwd, options)
            .await
            .map(|(warm, _)| warm)
    }

    /// Claim this process and retain the CLI's claim metadata.
    pub async fn claim_with_receipt(
        mut self,
        cwd: impl AsRef<Path>,
        mut options: ClaimOptions,
    ) -> Result<(PrewarmedClient, ClaimReceipt)> {
        let cwd = cwd.as_ref();
        let path = cwd
            .to_str()
            .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
            .ok_or(Error::InvalidOption("invalid claim directory"))?;
        let cwd = if path == "~" || path.starts_with("~/") {
            cwd.to_owned()
        } else {
            std::path::absolute(cwd)?
        };
        if options.env.keys().any(|s| {
            !matches!(
                s.as_str(),
                "CLAUDE_CODE_OAUTH_TOKEN"
                    | "CLAUDE_CODE_SESSION_ACCESS_TOKEN"
                    | "CLAUDE_CODE_HOST_SESSION_ID"
            )
        }) {
            return Err(Error::InvalidOption("unsupported claim environment key"));
        }
        for (name, agent) in &options.agents {
            crate::options::validate_agent_name(name)?;
            agent.validate()?;
        }
        if options.settings.keys().any(|s| {
            matches!(
                s.as_str(),
                "hooks"
                    | "disableAllHooks"
                    | "allowManagedHooksOnly"
                    | "allowedHttpHookUrls"
                    | "httpHookAllowedEnvVars"
            )
        }) {
            return Err(Error::InvalidOption(
                "hook settings must be supplied before prewarming",
            ));
        }
        // Discovery reads most flag settings at claim. Model and permission
        // controls need the project's settings to have loaded first.
        let (after, before): (Map<_, _>, Map<_, _>) = std::mem::take(&mut options.settings)
            .into_iter()
            .partition(|(key, _)| {
                matches!(
                    key.as_str(),
                    "model"
                        | "agent"
                        | "fastMode"
                        | "permissions"
                        | "availableModels"
                        | "disableAutoMode"
                )
            });
        let client = &mut self.0;
        if !before.is_empty() {
            client.apply_flag_settings(Value::Object(before)).await?;
        }
        let sdk_mcp_servers = client
            .control()
            .handlers
            .borrow()
            .servers
            .keys()
            .cloned()
            .collect();
        let mut receipt = client
            .control()
            .request(Request::ClaimSession {
                cwd: &cwd,
                include_initialize: true,
                sdk_mcp_servers,
                options: &options,
            })
            .await?;
        let fields = receipt
            .as_object_mut()
            .ok_or(Error::Protocol("invalid claim_session receipt"))?;
        if !fields.contains_key("cwd") {
            fields.insert("cwd".into(), serde_json::to_value(&cwd)?);
        }
        let receipt: ClaimReceipt = serde_json::from_value(receipt)
            .map_err(|_| Error::Protocol("invalid claim_session receipt"))?;
        if receipt.session_id.trim().is_empty() || receipt.cwd.as_os_str().is_empty() {
            return Err(Error::Protocol("invalid claim_session receipt"));
        }
        if let Some(mut init) = receipt.initialize.clone() {
            let session = Arc::get_mut(&mut client.0).expect("unclaimed client is exclusive");
            let fields = init
                .as_object_mut()
                .ok_or(Error::Protocol("invalid claim initialization"))?;
            for (key, value) in session.init.as_object().into_iter().flatten() {
                if key.ends_with("_applied") || key == "hook_on_failure_supported" {
                    fields.entry(key).or_insert_with(|| value.clone());
                }
            }
            session.init = init;
        }
        if let Some(model) = options.model {
            client.set_model(model).await?;
        }
        if let Some(tokens) = options.max_thinking_tokens {
            client.set_max_thinking_tokens(Some(tokens)).await?;
        }
        if !after.is_empty() {
            client.apply_flag_settings(Value::Object(after)).await?;
        }
        Ok((PrewarmedClient(self.0), receipt))
    }
}
