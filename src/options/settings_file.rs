//! Preserve the CLI's file-relative rules and source-file protections when a
//! sandbox override requires delivering the contents as a settings object.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::{ClaudeOptions, PermissionMode, SandboxSettings};
use crate::{Error, Result, sessions::strip_windows_verbatim_prefix};

pub(super) fn read(
    options: &ClaudeOptions,
    path: &Path,
    sandbox: &SandboxSettings,
) -> Result<(Value, PathBuf)> {
    let path = options.cwd.as_deref().unwrap_or(Path::new("")).join(path);
    let file = path
        .canonicalize()
        .map_err(|_| Error::InvalidOption("cannot resolve settings file"))?;
    let content = std::fs::read_to_string(&file)
        .map_err(|_| Error::InvalidOption("cannot read UTF-8 settings file"))?;
    let mut settings: Value = serde_json::from_str(content.trim_start_matches('\u{feff}'))
        .map_err(|_| Error::InvalidOption("invalid settings file JSON"))?;
    if !settings.is_object() {
        return Err(Error::InvalidOption(
            "settings file must contain a JSON object",
        ));
    }
    let file = PathBuf::from(strip_windows_verbatim_prefix(
        file.to_str()
            .ok_or(Error::InvalidOption("settings file path must be UTF-8"))?,
    ));
    let folder = file
        .parent()
        .ok_or(Error::InvalidOption("invalid settings file path"))?;
    let drop_allows = sandbox
        .filesystem
        .as_ref()
        .and_then(|fs| fs.deny_read.as_ref())
        .is_some_and(|paths| !paths.is_empty());
    rebase(&mut settings, folder, drop_allows);
    Ok((settings, file))
}

fn absolute_path(folder: &Path, text: &str) -> Option<String> {
    let text = text.trim();
    let path = Path::new(text);
    // Paths beginning with ~ or a Windows environment variable are expanded by the CLI.
    if text.is_empty()
        || path.has_root()
        || matches!(path.components().next(), Some(Component::Prefix(_)))
        || text == "~"
        || text.starts_with("~/")
        || cfg!(windows)
            && (text.starts_with("~\\")
                || text
                    .strip_prefix('%')
                    .and_then(|s| s.split_once('%'))
                    .is_some_and(|(key, _)| {
                        !key.is_empty() && key.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
                    }))
    {
        return None;
    }
    Some(folder.join(path).display().to_string())
}

fn rule_path(path: &Path) -> String {
    let mut text = path.display().to_string();
    if cfg!(windows) {
        text = text.replace('\\', "/");
    }
    if text.starts_with('/') {
        text = format!("//{}", text.trim_start_matches('/'));
    }
    // Escape the gitignore-style pattern first, then the Tool(...) wrapper.
    text.replace('\\', r"\\\\")
        .replace('*', r"\\*")
        .replace('[', "[[]")
        .replace('(', r"\(")
        .replace(')', r"\)")
}

fn rebase(settings: &mut Value, folder: &Path, drop_allows: bool) {
    // Inherited relative grants could reopen a denied location through a symlink.
    for key in ["allowRead", "allowWrite", "denyRead", "denyWrite"] {
        if let Some(entries) = settings
            .pointer_mut(&format!("/sandbox/filesystem/{key}"))
            .and_then(Value::as_array_mut)
        {
            entries.retain_mut(|entry| {
                if let Some(path) = entry.as_str().and_then(|s| absolute_path(folder, s)) {
                    if drop_allows && key.starts_with("allow") {
                        return false;
                    }
                    *entry = path.into();
                }
                true
            });
        }
    }
    if let Some(files) = settings
        .pointer_mut("/sandbox/credentials/files")
        .and_then(Value::as_array_mut)
    {
        for entry in files {
            if let Some(path) = entry["path"]
                .as_str()
                .and_then(|s| absolute_path(folder, s))
            {
                entry["path"] = path.into();
            }
        }
    }
    let base = rule_path(folder);
    for key in ["allow", "ask", "deny"] {
        if let Some(rules) = settings
            .pointer_mut(&format!("/permissions/{key}"))
            .and_then(Value::as_array_mut)
        {
            rules.retain_mut(|rule| {
                if let Some((tool @ ("Read" | "Edit"), path)) =
                    rule.as_str().and_then(|s| s.split_once('('))
                    && path.starts_with('/')
                    && !path.starts_with("//")
                {
                    if drop_allows && key == "allow" {
                        return false;
                    }
                    *rule = format!("{tool}({}{path}", base.trim_end_matches('/')).into();
                }
                true
            });
        }
    }
}

fn bypasses_approval(options: &ClaudeOptions, settings: &Value) -> bool {
    let args = &options.launch.extra;
    args.iter().any(|s| s == "--dangerously-skip-permissions")
        || args
            .iter()
            .rev()
            .find_map(|s| s.strip_prefix("--permission-mode="))
            .or_else(|| options.permission_mode.map(PermissionMode::as_str))
            .or_else(|| settings["permissions"]["defaultMode"].as_str())
            == Some("bypassPermissions")
}

fn add_rule(mut node: &mut Value, parents: &[&str], key: &str, rule: String) -> Result<()> {
    let invalid = Error::InvalidOption("invalid settings file policy");
    for part in parents {
        node = &mut node[*part];
        if node.is_null() {
            *node = json!({});
        }
        if !node.is_object() {
            return Err(invalid);
        }
    }
    let list = &mut node[key];
    if list.is_null() {
        *list = json!([]);
    }
    let list = list.as_array_mut().ok_or(invalid)?;
    if !list.iter().any(|s| s == &rule) {
        list.push(rule.into());
    }
    Ok(())
}

pub(super) fn protect(options: &ClaudeOptions, settings: &mut Value, file: &Path) -> Result<()> {
    add_rule(
        settings,
        &["sandbox", "filesystem"],
        "denyWrite",
        file.display().to_string(),
    )?;
    if !bypasses_approval(options, settings) {
        add_rule(
            settings,
            &["permissions"],
            "ask",
            format!("Edit({})", rule_path(file)),
        )?;
    }
    Ok(())
}
