//! Typed Claude Code sandbox settings. Enforcement belongs to the CLI and OS.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{Error, Result};

/// Map from command pattern (`"*"` for every command) to violation substrings to leave unreported.
pub type SandboxIgnoreViolations = BTreeMap<String, Vec<String>>;

/// Backwards-compatible alias matching the Python SDK type name.
pub type SandboxRipgrepConfig = SandboxRipgrep;

/// Lists in a sandbox block, by dotted path, that the sandbox option adds to
/// instead of replacing. Every other list is replaced so tightening an
/// allowlist, `excludedCommands` or an `ignoreViolations` entry cannot retain
/// broader rules from base settings.
const SANDBOX_COMBINED_LISTS: &[&str] = &[
    "filesystem.denyRead",
    "filesystem.denyWrite",
    "network.deniedDomains",
    "network.deny",
    "credentials.files",
    "credentials.envVars",
];

/// Nested objects in a sandbox block that the sandbox option replaces whole
/// rather than merging key by key, avoiding mixed command/args or cert/key pairs.
const SANDBOX_REPLACED_WHOLE: &[&str] = &["ripgrep", "network.tlsTerminate"];

/// Settings are omitted unless supplied. When enabling the sandbox through
/// the SDK, failure to start it is fatal unless explicitly opted out.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fail_if_unavailable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_allow_bash_if_sandboxed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_unsandboxed_commands: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<SandboxNetworkConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<SandboxFilesystemConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<SandboxCredentialsConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_violations: Option<SandboxIgnoreViolations>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_weaker_nested_sandbox: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_nested_user_namespaces: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_weaker_network_isolation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_apple_events: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ripgrep: Option<SandboxRipgrep>,
}

impl SandboxSettings {
    /// Require sandbox startup and keep tool approval checks enabled.
    pub fn enabled() -> Self {
        Self {
            enabled: Some(true),
            ..Self::default()
        }
    }
}

/// TLS termination settings for the sandbox's network proxy.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxTlsTerminateConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_key_path: Option<String>,
}

/// One domain or path pattern, or a nonempty list of alternatives.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SandboxNetworkPattern {
    One(String),
    Many(Vec<String>),
}

impl SandboxNetworkPattern {
    fn valid(&self) -> bool {
        match self {
            Self::One(s) => !s.trim().is_empty(),
            Self::Many(list) => !list.is_empty() && list.iter().all(|s| !s.trim().is_empty()),
        }
    }
}

/// Omit `access` to match both reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxNetworkAccess {
    Write,
}

/// Lifetime of an affirmative response for rules that can prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxNetworkYesLasts {
    Request,
    Session,
}

/// An exception to a network rule, as a path or a set of request conditions.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum SandboxNetworkException {
    Path(String),
    Rule {
        #[serde(skip_serializing_if = "Option::is_none")]
        domain: Option<SandboxNetworkPattern>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<SandboxNetworkPattern>,
        #[serde(skip_serializing_if = "Option::is_none")]
        when: Option<String>,
        /// An empty list matches GraphQL queries without mutations.
        #[serde(skip_serializing_if = "Option::is_none")]
        mutations: Option<Vec<String>>,
    },
}

/// A domain or a structured `sandbox.network.deny` rule interpreted by the CLI.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum SandboxNetworkDeny {
    Domain(String),
    Rule {
        domain: SandboxNetworkPattern,
        #[serde(skip_serializing_if = "Option::is_none")]
        access: Option<SandboxNetworkAccess>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<SandboxNetworkPattern>,
        #[serde(skip_serializing_if = "Option::is_none")]
        when: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        unless: Option<Vec<SandboxNetworkException>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        yes_lasts: Option<SandboxNetworkYesLasts>,
        #[serde(skip_serializing_if = "Option::is_none")]
        yes_covers: Option<SandboxNetworkPattern>,
    },
}

impl From<String> for SandboxNetworkDeny {
    fn from(domain: String) -> Self {
        Self::Domain(domain)
    }
}

impl From<&str> for SandboxNetworkDeny {
    fn from(domain: &str) -> Self {
        Self::Domain(domain.to_owned())
    }
}

impl SandboxNetworkDeny {
    fn valid(&self) -> bool {
        match self {
            Self::Domain(domain) => !domain.trim().is_empty(),
            Self::Rule {
                domain,
                path,
                unless,
                yes_covers,
                ..
            } => {
                domain.valid()
                    && path.as_ref().is_none_or(SandboxNetworkPattern::valid)
                    && yes_covers.as_ref().is_none_or(SandboxNetworkPattern::valid)
                    && unless.iter().flatten().all(|except| match except {
                        SandboxNetworkException::Path(path) => !path.trim().is_empty(),
                        SandboxNetworkException::Rule { domain, path, .. } => {
                            domain.as_ref().is_none_or(SandboxNetworkPattern::valid)
                                && path.as_ref().is_none_or(SandboxNetworkPattern::valid)
                        }
                    })
            }
        }
    }
}

/// Network policy for commands run inside the CLI sandbox.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxNetworkConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denied_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<SandboxNetworkDeny>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict_allowlist: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_managed_domains_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_local_binding: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_unix_sockets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_all_unix_sockets: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_mach_lookup: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_proxy_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socks_proxy_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_terminate: Option<SandboxTlsTerminateConfig>,
}

/// Filesystem rules interpreted by Claude Code on the target OS.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxFilesystemConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_read: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_read: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_write: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_write: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_managed_read_paths_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

/// Protection mode for a sandbox credential file or environment variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxCredentialMode {
    Deny,
    Mask,
}

/// Action when a credential `extract` regex finds no match.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxExtractNoMatch {
    Warn,
    Deny,
    Error,
}

/// Structured token format for credential masking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxCredentialDecode {
    Jwt,
}

/// Built-in credential store protection preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxCredentialsPreset {
    Standard,
    None,
}

/// How the sandbox proxy handles AWS requests it cannot re-sign.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxSigv4Policy {
    Deny,
    Passthrough,
}

/// A credential file or directory to protect from sandboxed commands.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxCredentialFileEntry {
    pub path: String,
    pub mode: SandboxCredentialMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_extract_no_match: Option<SandboxExtractNoMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode: Option<SandboxCredentialDecode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask_claims: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask_duplicates: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_hosts: Option<Vec<String>>,
}

impl SandboxCredentialFileEntry {
    pub fn deny(path: impl Into<String>) -> Self {
        Self::with_mode(path, SandboxCredentialMode::Deny)
    }

    pub fn mask(path: impl Into<String>) -> Self {
        Self::with_mode(path, SandboxCredentialMode::Mask)
    }

    fn with_mode(path: impl Into<String>, mode: SandboxCredentialMode) -> Self {
        Self {
            path: path.into(),
            mode,
            extract: None,
            on_extract_no_match: None,
            decode: None,
            mask_claims: None,
            mask_duplicates: None,
            inject_hosts: None,
        }
    }
}

/// An environment variable to protect from sandboxed commands.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxCredentialEnvVarEntry {
    pub name: String,
    pub mode: SandboxCredentialMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_extract_no_match: Option<SandboxExtractNoMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode: Option<SandboxCredentialDecode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask_claims: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_hosts: Option<Vec<String>>,
}

impl SandboxCredentialEnvVarEntry {
    pub fn deny(name: impl Into<String>) -> Self {
        Self::with_mode(name, SandboxCredentialMode::Deny)
    }

    pub fn mask(name: impl Into<String>) -> Self {
        Self::with_mode(name, SandboxCredentialMode::Mask)
    }

    fn with_mode(name: impl Into<String>, mode: SandboxCredentialMode) -> Self {
        Self {
            name: name.into(),
            mode,
            extract: None,
            on_extract_no_match: None,
            decode: None,
            mask_claims: None,
            inject_hosts: None,
        }
    }
}

/// Masked environment variables that together hold one AWS credential.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxAwsPair {
    pub access_key_id_var: String,
    pub secret_access_key_var: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_token_var: Option<String>,
}

impl SandboxAwsPair {
    pub fn new(
        access_key_id_var: impl Into<String>,
        secret_access_key_var: impl Into<String>,
    ) -> Self {
        Self {
            access_key_id_var: access_key_id_var.into(),
            secret_access_key_var: secret_access_key_var.into(),
            session_token_var: None,
        }
    }
}

/// How to handle AWS requests the sandbox proxy cannot re-sign.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxSigv4Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streaming: Option<SandboxSigv4Policy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presigned: Option<SandboxSigv4Policy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sigv4a: Option<SandboxSigv4Policy>,
}

/// Credentials to hide from sandboxed commands.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxCredentialsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<SandboxCredentialsPreset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<SandboxCredentialFileEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_vars: Option<Vec<SandboxCredentialEnvVarEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_plaintext_inject: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_pairs: Option<Vec<SandboxAwsPair>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sigv4: Option<SandboxSigv4Config>,
}

/// A custom ripgrep command for the CLI sandbox.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxRipgrep {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

fn combine_sandbox_lists(base: Vec<Value>, option: Vec<Value>) -> Vec<Value> {
    let mut combined = Vec::with_capacity(base.len() + option.len());
    let mut seen = HashSet::new();
    for entry in base.into_iter().chain(option) {
        if let Some(text) = entry.as_str()
            && !seen.insert(text.to_owned())
        {
            continue;
        }
        combined.push(entry);
    }
    combined
}

fn merge_sandbox_block(
    base: Option<Map<String, Value>>,
    option: Map<String, Value>,
    path: &str,
) -> Map<String, Value> {
    let mut merged = base.unwrap_or_default();
    for (key, value) in option {
        let key_path = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        let merged_value = match (merged.remove(&key), value) {
            (Some(Value::Array(existing)), Value::Array(incoming))
                if SANDBOX_COMBINED_LISTS.contains(&key_path.as_str()) =>
            {
                Value::Array(combine_sandbox_lists(existing, incoming))
            }
            (Some(Value::Object(existing)), Value::Object(incoming))
                if !SANDBOX_REPLACED_WHOLE.contains(&key_path.as_str()) =>
            {
                Value::Object(merge_sandbox_block(Some(existing), incoming, &key_path))
            }
            (_, incoming) => incoming,
        };
        merged.insert(key, merged_value);
    }
    merged
}

#[derive(Clone, PartialEq, Eq)]
struct ComparablePath {
    prefix: Option<String>,
    has_root: bool,
    parts: Vec<String>,
}

impl ComparablePath {
    /// Normalize a sandbox path to lowercase without leading `~` or trailing `/**`.
    fn parse(raw: &str, home: &str) -> Self {
        let trimmed = raw.trim();
        let expanded = if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\")
        {
            format!("{home}{}", &trimmed[1..])
        } else {
            trimmed.to_owned()
        };
        let stripped = if let Some(prefix) = expanded
            .strip_suffix("/**")
            .or_else(|| expanded.strip_suffix("\\**"))
        {
            format!("{prefix}/")
        } else {
            expanded
        };
        let lowered = stripped.to_lowercase();
        let bytes = lowered.as_bytes();

        let (prefix, has_root, rest) =
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                let rest = &lowered[2..];
                let has_root = rest.starts_with('/') || rest.starts_with('\\');
                (Some(lowered[..2].to_owned()), has_root, rest)
            } else if lowered.starts_with('/') || lowered.starts_with('\\') {
                (None, true, lowered.as_str())
            } else {
                (None, false, lowered.as_str())
            };

        Self::from_segments(prefix, has_root, rest.split(['/', '\\']))
    }

    fn from_segments<'a>(
        prefix: Option<String>,
        has_root: bool,
        segments: impl Iterator<Item = &'a str>,
    ) -> Self {
        let mut parts: Vec<String> = Vec::new();
        for seg in segments {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if parts.last().is_some_and(|last| last != "..") {
                    parts.pop();
                } else if !has_root {
                    parts.push("..".into());
                }
            } else {
                parts.push(seg.to_owned());
            }
        }
        Self {
            prefix,
            has_root,
            parts,
        }
    }

    fn is_relative_to(&self, other: &Self) -> bool {
        self.prefix == other.prefix
            && self.has_root == other.has_root
            && self.parts.len() >= other.parts.len()
            && self.parts[..other.parts.len()] == other.parts[..]
    }

    /// Split at the first segment containing glob metacharacters (`*`, `?`, `[`).
    fn folder_before_wildcard(&self) -> (Self, bool) {
        if let Some(index) = self
            .parts
            .iter()
            .position(|part| part.contains(['*', '?', '[']))
        {
            (
                Self {
                    prefix: self.prefix.clone(),
                    has_root: self.has_root,
                    parts: self.parts[..index].to_vec(),
                },
                true,
            )
        } else {
            (self.clone(), false)
        }
    }
}

/// Whether Claude Code would let `allowed` reopen any path in `denied_paths`.
fn reopens_any(allowed: &ComparablePath, denied_paths: &[ComparablePath]) -> bool {
    let (folder, has_wildcard) = allowed.folder_before_wildcard();
    denied_paths.iter().any(|denied| {
        !allowed.has_root
            || folder.is_relative_to(denied)
            || (has_wildcard && denied.is_relative_to(&folder))
    })
}

fn merge_sandbox_settings(
    base: Option<Map<String, Value>>,
    option: Map<String, Value>,
    home: &str,
) -> Map<String, Value> {
    let mut merged = base.unwrap_or_default();

    let option_filesystem = option.get("filesystem").and_then(Value::as_object);
    let credentials = option.get("credentials").and_then(Value::as_object);
    let files = credentials
        .and_then(|c| c.get("files"))
        .and_then(Value::as_array);
    let preset = credentials
        .and_then(|c| c.get("preset"))
        .and_then(Value::as_str);
    // Mask entries count too: Claude Code falls back to denying reads when it
    // cannot mask a target (such as a directory, glob, or binary file).
    let configures_filesystem = option.contains_key("filesystem")
        || preset == Some("standard")
        || files.is_some_and(|list| !list.is_empty());
    let sets_disabled = option_filesystem.is_some_and(|fs| fs.contains_key("disabled"));
    if configures_filesystem
        && !sets_disabled
        && let Some(merged_fs) = merged.get_mut("filesystem").and_then(Value::as_object_mut)
        && merged_fs.get("disabled") == Some(&Value::Bool(true))
    {
        merged_fs.remove("disabled");
    }

    if let Some(opt_fs) = option_filesystem
        && !opt_fs.contains_key("allowRead")
        && let Some(deny_read) = opt_fs.get("denyRead").and_then(Value::as_array)
        && let Some(merged_fs) = merged.get_mut("filesystem").and_then(Value::as_object_mut)
        && let Some(allow_read) = merged_fs.get_mut("allowRead").and_then(Value::as_array_mut)
    {
        let denied_paths: Vec<_> = deny_read
            .iter()
            .filter_map(Value::as_str)
            .map(|path| ComparablePath::parse(path, home))
            .collect();
        allow_read.retain(|entry| {
            entry
                .as_str()
                .is_none_or(|path| !reopens_any(&ComparablePath::parse(path, home), &denied_paths))
        });
    }

    if let Some(opt_net) = option.get("network").and_then(Value::as_object)
        && let Some(merged_net) = merged.get_mut("network").and_then(Value::as_object_mut)
    {
        let has_denied = ["deniedDomains", "deny"].iter().any(|key| {
            opt_net
                .get(*key)
                .and_then(Value::as_array)
                .is_some_and(|list| !list.is_empty())
        });
        // Traffic routed through an inherited custom proxy would bypass domain lists.
        if opt_net.contains_key("allowedDomains")
            || has_denied
            || opt_net.get("strictAllowlist") == Some(&Value::Bool(true))
        {
            for port in ["httpProxyPort", "socksProxyPort"] {
                if !opt_net.contains_key(port) {
                    merged_net.remove(port);
                }
            }
        }
    }

    merge_sandbox_block(Some(merged), option, "")
}

fn validate_sandbox(config: &SandboxSettings) -> Result<()> {
    if let Some(network) = &config.network {
        if !network.deny.iter().flatten().all(SandboxNetworkDeny::valid) {
            return Err(Error::InvalidOption(
                "sandbox network deny patterns cannot be empty",
            ));
        }
        if network.http_proxy_port == Some(0) || network.socks_proxy_port == Some(0) {
            return Err(Error::InvalidOption("sandbox proxy ports must be positive"));
        }
        if let Some(tls) = &network.tls_terminate
            && (tls
                .ca_cert_path
                .as_deref()
                .is_some_and(|path| path.trim().is_empty())
                || tls
                    .ca_key_path
                    .as_deref()
                    .is_some_and(|path| path.trim().is_empty()))
        {
            return Err(Error::InvalidOption("sandbox TLS path cannot be empty"));
        }
    }
    if let Some(credentials) = &config.credentials {
        if credentials
            .files
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|entry| entry.path.trim().is_empty())
        {
            return Err(Error::InvalidOption(
                "sandbox credential file path cannot be empty",
            ));
        }
        if credentials
            .env_vars
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|entry| entry.name.trim().is_empty())
        {
            return Err(Error::InvalidOption(
                "sandbox credential env var name cannot be empty",
            ));
        }
        if credentials
            .aws_pairs
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|pair| {
                pair.access_key_id_var.trim().is_empty()
                    || pair.secret_access_key_var.trim().is_empty()
                    || pair
                        .session_token_var
                        .as_deref()
                        .is_some_and(|var| var.trim().is_empty())
            })
        {
            return Err(Error::InvalidOption(
                "sandbox AWS credential variable name cannot be empty",
            ));
        }
    }
    if config
        .ripgrep
        .as_ref()
        .is_some_and(|rg| rg.command.trim().is_empty())
    {
        return Err(Error::InvalidOption(
            "sandbox ripgrep command cannot be empty",
        ));
    }
    Ok(())
}

pub(super) fn settings_json_with_home(
    settings: Option<&Value>,
    sandbox: Option<&SandboxSettings>,
    home: &str,
) -> Result<Option<Value>> {
    if settings.is_none() && sandbox.is_none() {
        return Ok(None);
    }
    let mut settings = settings.cloned().unwrap_or_else(|| json!({}));
    let object = settings
        .as_object_mut()
        .ok_or(Error::InvalidOption("settings must be a JSON object"))?;

    if let Some(existing) = object.get("sandbox") {
        let base_config: SandboxSettings = serde_json::from_value(existing.clone())
            .map_err(|_| Error::InvalidOption("invalid sandbox settings"))?;
        validate_sandbox(&base_config)?;
    }

    if let Some(config) = sandbox {
        validate_sandbox(config)?;
        let option = match serde_json::to_value(config)? {
            Value::Object(map) => map,
            _ => return Err(Error::InvalidOption("invalid sandbox settings")),
        };
        let base = match object.remove("sandbox") {
            Some(Value::Object(map)) => Some(map),
            Some(_) => return Err(Error::InvalidOption("invalid sandbox settings")),
            None => None,
        };
        let merged = merge_sandbox_settings(base, option, home);
        object.insert("sandbox".into(), Value::Object(merged));
    }

    if let Some(block) = object.get_mut("sandbox") {
        let config: SandboxSettings = serde_json::from_value(block.clone())
            .map_err(|_| Error::InvalidOption("invalid sandbox settings"))?;
        validate_sandbox(&config)?;
        if config.enabled == Some(true) {
            block["failIfUnavailable"] = json!(config.fail_if_unavailable.unwrap_or(true));
            block["autoAllowBashIfSandboxed"] =
                json!(config.auto_allow_bash_if_sandboxed.unwrap_or(false));
        }
    }
    Ok(Some(settings))
}
