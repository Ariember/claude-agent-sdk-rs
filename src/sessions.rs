//! Local filesystem management for Claude Code session transcripts.
//!
//! Claude Code persists sessions as append-only JSONL transcripts under
//! `<config_dir>/projects/<sanitized-cwd>/<session-id>.jsonl`. This module
//! reads, queries, renames, tags, forks, and deletes those local transcripts
//! using synchronous standard-library filesystem APIs without spawning the CLI.

mod external;
mod mirror;
pub use external::*;
pub(crate) use mirror::SessionMirror;

#[cfg(test)]
mod tests;
mod transcript;

use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{Error, Result};

const MAX_SANITIZED_LENGTH: usize = 200;

/// Local filesystem store rooted at a Claude Code configuration directory
/// (typically `~/.claude` or `$CLAUDE_CONFIG_DIR`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStore {
    config_dir: PathBuf,
}

/// Directory filter and pagination for session listings and conversation history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionQuery {
    /// Restrict listing to sessions belonging to this working directory.
    pub directory: Option<PathBuf>,
    /// Maximum number of results to return.
    pub limit: Option<usize>,
    /// Number of results to skip after ordering and filtering.
    pub offset: usize,
}

impl SessionQuery {
    pub fn directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }
}

/// Options for offline [`SessionStore::fork_session`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkSessionOptions {
    /// Restrict source session lookup to this working directory.
    pub directory: Option<PathBuf>,
    /// Slice the forked conversation chain up to this message UUID (inclusive).
    pub up_to_message_id: Option<String>,
    /// Optional custom title appended to the forked transcript.
    pub title: Option<String>,
}

impl ForkSessionOptions {
    pub fn directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    pub fn up_to_message_id(mut self, message_id: impl Into<String>) -> Self {
        self.up_to_message_id = Some(message_id.into());
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

/// Metadata extracted from a local Claude Code session transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Canonical session UUID matching the `<session_id>.jsonl` file stem.
    pub session_id: String,
    /// Display summary (`custom_title`, else `summary`/`ai_title`, else `last_prompt`, else `first_prompt`).
    pub summary: String,
    /// File modification timestamp in milliseconds since the Unix epoch.
    pub last_modified: u64,
    /// Transcript file size in bytes.
    pub file_size: u64,
    /// User-assigned custom title (`type = "custom-title"`), if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    /// First meaningful user prompt extracted from the transcript, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    /// Most recent git branch recorded in the transcript, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Working directory recorded in the transcript, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Session tag (`type = "tag"`), if present and non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Creation timestamp in milliseconds since the Unix epoch, parsed from the first entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
}

/// Role of a visible conversation message returned by [`SessionStore::get_session_messages`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMessageKind {
    User,
    Assistant,
}

/// A visible conversation message reconstructed along the active `parentUuid` chain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMessage {
    /// Message type (`"user"` or `"assistant"`).
    #[serde(rename = "type")]
    pub kind: SessionMessageKind,
    /// Message UUID in the transcript.
    pub uuid: String,
    /// Session UUID this message belongs to.
    pub session_id: String,
    /// Parent message UUID in the transcript tree, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_uuid: Option<String>,
    /// Raw ISO-8601 timestamp recorded on the entry, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Parent tool use ID when associated with a tool invocation, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    /// Raw Anthropic API message object (`{ "role": ..., "content": ... }`).
    pub message: Value,
}

impl SessionMessage {
    /// Returns the plain text content or the text of the first `"text"` block, if any.
    pub fn text(&self) -> Option<&str> {
        transcript::message_text(&self.message)
    }
}

/// Result of an offline [`SessionStore::fork_session`] operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkSessionResult {
    /// Newly generated UUIDv4 for the forked session transcript.
    pub session_id: String,
}

impl SessionStore {
    /// Create a store rooted at the given `.claude` configuration directory.
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
        }
    }

    /// Discover the default Claude Code configuration directory from
    /// `CLAUDE_CONFIG_DIR` or `<home>/.claude`.
    pub fn discover() -> Result<Self> {
        Self::discover_from(env::var_os("CLAUDE_CONFIG_DIR"), env::home_dir())
    }

    fn discover_from(env_dir: Option<OsString>, home_dir: Option<PathBuf>) -> Result<Self> {
        if let Some(dir) = env_dir
            && !dir.is_empty()
        {
            return Ok(Self::new(PathBuf::from(dir)));
        }
        let home = home_dir.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "could not determine Claude config directory",
            )
        })?;
        Ok(Self::new(home.join(".claude")))
    }

    /// Root `.claude` configuration directory.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Directory containing per-project session transcript subdirectories.
    pub fn projects_dir(&self) -> PathBuf {
        self.config_dir.join("projects")
    }

    /// Order newest first. For a UUID present in several projects, the newest
    /// transcript supplies the listing. A lookup by UUID alone rejects ambiguity.
    pub fn list_sessions(&self, options: SessionQuery) -> Result<Vec<SessionInfo>> {
        let mut by_id = HashMap::<String, SessionInfo>::new();
        for file in self.files(options.directory.as_deref(), None)? {
            let Some(info) = file.info else { continue };
            if by_id
                .get(&file.id)
                .is_none_or(|old| old.last_modified < info.last_modified)
            {
                by_id.insert(file.id, info);
            }
        }
        let mut sessions: Vec<_> = by_id.into_values().collect();
        sessions.sort_by(|a, b| {
            b.last_modified
                .cmp(&a.last_modified)
                .then_with(|| b.session_id.cmp(&a.session_id))
        });
        Ok(options.page(sessions.into_iter()))
    }

    /// Read metadata by UUID. A missing, empty or sidechain transcript yields None.
    pub fn get_session_info(
        &self,
        session_id: &str,
        directory: Option<&Path>,
    ) -> Result<Option<SessionInfo>> {
        Ok(self.find(session_id, directory)?.and_then(|file| file.info))
    }

    /// Reconstruct the current conversation in chronological order, including
    /// parallel tool calls and results. Applies pagination to visible messages.
    pub fn get_session_messages(
        &self,
        session_id: &str,
        options: SessionQuery,
    ) -> Result<Vec<SessionMessage>> {
        let file = self
            .find(session_id, options.directory.as_deref())?
            .ok_or_else(session_not_found)?;
        let chain = transcript::chain(&file.path, None, transcript::ChainMode::Main)?;
        Ok(options.page(
            chain.into_iter().filter_map(|entry| {
                transcript::message(entry, &file.id, transcript::ChainMode::Main)
            }),
        ))
    }

    /// List subagent IDs persisted under `<session_id>/subagents/agent-<id>.jsonl`,
    /// sorted alphabetically. Returns an empty list when no subagent transcripts exist.
    pub fn list_subagents(
        &self,
        session_id: &str,
        directory: Option<&Path>,
    ) -> Result<Vec<String>> {
        let file = self
            .find(session_id, directory)?
            .ok_or_else(session_not_found)?;
        let Some(subagents_dir) = self.subagents_dir(&file)? else {
            return Ok(Vec::new());
        };
        let mut ids = Vec::new();
        for entry in fs::read_dir(&subagents_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(agent_id) = name
                .to_str()
                .and_then(|s| s.strip_prefix("agent-"))
                .and_then(|s| s.strip_suffix(".jsonl"))
                .filter(|id| validate_agent_id(id).is_ok())
            else {
                continue;
            };
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if is_link(&meta) || !meta.is_file() {
                continue;
            }
            ids.push(agent_id.to_owned());
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Reconstruct a subagent's independent conversation history in chronological
    /// order, including sidechain entries and parallel tool calls/results.
    /// Applies pagination to visible messages.
    pub fn get_subagent_messages(
        &self,
        session_id: &str,
        agent_id: &str,
        options: SessionQuery,
    ) -> Result<Vec<SessionMessage>> {
        let agent_id = validate_agent_id(agent_id)?;
        let file = self
            .find(session_id, options.directory.as_deref())?
            .ok_or_else(session_not_found)?;
        let subagents_dir = self.subagents_dir(&file)?.ok_or_else(subagent_not_found)?;
        let expected_name = format!("agent-{agent_id}.jsonl");
        let target = subagents_dir.join(&expected_name);
        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(subagent_not_found());
            }
            Err(err) => return Err(err.into()),
        };
        if is_link(&meta) || !meta.is_file() {
            return Err(symlink_or_invalid_error());
        }
        let canonical_dir = fs::canonicalize(&subagents_dir)?;
        let canonical_target = fs::canonicalize(&target)?;
        let actual_name = canonical_target.file_name().and_then(|s| s.to_str());
        let name_matches = actual_name.is_some_and(|name| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(&expected_name)
            } else {
                name == expected_name
            }
        });
        if canonical_target.parent() != Some(canonical_dir.as_path()) || !name_matches {
            return Err(symlink_or_invalid_error());
        }
        let chain = transcript::chain(&target, None, transcript::ChainMode::Subagent)?;
        Ok(options.page(chain.into_iter().filter_map(|entry| {
            transcript::message(entry, &file.id, transcript::ChainMode::Subagent)
        })))
    }

    /// Permanently delete only the exact UUID transcript. Subagent directories,
    /// checkpoint data, and all other files remain intact.
    pub fn delete_session(&self, session_id: &str, directory: Option<&Path>) -> Result<()> {
        self.delete(session_id, directory, false)
    }

    /// Append a custom title entry (`type = "custom-title"`) to a local session
    /// transcript without overwriting existing content. Later entries take precedence.
    pub fn rename_session(
        &self,
        session_id: &str,
        title: &str,
        directory: Option<&Path>,
    ) -> Result<()> {
        let title = validate_session_title(title)?;
        let file = self
            .find(session_id, directory)?
            .ok_or_else(session_not_found)?;
        file.verify(self)?;
        transcript::append_custom_title(&file.path, &file.id, title)
    }

    /// Append a tag entry (`type = "tag"`) to a local session transcript without
    /// overwriting existing content. Pass `None` to clear the tag; later entries
    /// take precedence.
    pub fn tag_session(
        &self,
        session_id: &str,
        tag: Option<&str>,
        directory: Option<&Path>,
    ) -> Result<()> {
        let sanitized = validate_session_tag(tag)?;
        let file = self
            .find(session_id, directory)?
            .ok_or_else(session_not_found)?;
        file.verify(self)?;
        transcript::append_tag(&file.path, &file.id, &sanitized)
    }

    /// Permanently delete the transcript and its sibling UUID directory, including
    /// subagent transcripts and tool output. This leaves file-history backups intact.
    /// Close active writers first. Removal is not atomic: a filesystem error can
    /// leave a partially removed directory. The main transcript is removed last.
    pub fn delete_session_with_subagents(
        &self,
        session_id: &str,
        directory: Option<&Path>,
    ) -> Result<()> {
        self.delete(session_id, directory, true)
    }

    fn delete(
        &self,
        session_id: &str,
        directory: Option<&Path>,
        include_subagents: bool,
    ) -> Result<()> {
        let file = self
            .find(session_id, directory)?
            .ok_or_else(session_not_found)?;
        let project = file.verify(self)?;
        if include_subagents {
            // Derive the exact sibling from the verified filename. Never use
            // transcript contents or the caller's raw ID to form a removal path.
            let sibling = file.path.with_extension("");
            if ensure_real_dir(&sibling)? {
                let target = fs::canonicalize(&sibling)?;
                if target.parent() != Some(fs::canonicalize(project)?.as_path())
                    || target.file_name() != file.path.file_stem()
                {
                    return Err(symlink_or_invalid_error());
                }
                fs::remove_dir_all(target)?;
                file.verify(self)?;
            }
        }
        fs::remove_file(&file.path)?;
        Ok(())
    }

    /// Copy a resumable branch under a fresh UUID. The original transcript and
    /// its file checkpoints are never modified. The cutoff message is included.
    pub fn fork_session(
        &self,
        session_id: &str,
        options: ForkSessionOptions,
    ) -> Result<ForkSessionResult> {
        if options
            .title
            .as_ref()
            .is_some_and(|title| title.trim().is_empty())
        {
            return Err(Error::InvalidOption("fork title cannot be empty"));
        }
        let cutoff = options
            .up_to_message_id
            .as_deref()
            .map(parse_strict_uuid)
            .transpose()?;
        let file = self
            .find(session_id, options.directory.as_deref())?
            .ok_or_else(session_not_found)?;
        let chain = transcript::chain(&file.path, cutoff, transcript::ChainMode::Main)?;
        let title = options
            .title
            .map(|title| title.trim().to_owned())
            .or_else(|| {
                file.info
                    .as_ref()
                    .map(|info| format!("{} (fork)", info.summary))
            });
        let session_id = Uuid::new_v4().to_string();
        let parent = file.verify(self)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        transcript::write_fork(temp.as_file_mut(), chain, &file.id, &session_id, title)?;
        temp.persist_noclobber(parent.join(format!("{session_id}.jsonl")))
            .map_err(|e| e.error)?;
        Ok(ForkSessionResult { session_id })
    }

    fn find(&self, session_id: &str, directory: Option<&Path>) -> Result<Option<TranscriptFile>> {
        let id = parse_strict_uuid(session_id)?.to_string();
        let mut files = self.files(directory, Some(&id))?;
        if files.len() > 1 {
            return Err(Error::InvalidOption(
                "ambiguous session ID; specify a unique project directory",
            ));
        }
        Ok(files.pop())
    }

    fn subagents_dir(&self, file: &TranscriptFile) -> Result<Option<PathBuf>> {
        let project = file.verify(self)?;
        let sibling = file.path.with_extension("");
        if !ensure_real_dir(&sibling)? {
            return Ok(None);
        }
        let canonical_project = fs::canonicalize(project)?;
        let canonical_sibling = fs::canonicalize(&sibling)?;
        if canonical_sibling.parent() != Some(canonical_project.as_path())
            || canonical_sibling.file_name() != file.path.file_stem()
        {
            return Err(symlink_or_invalid_error());
        }
        let subagents = sibling.join("subagents");
        if !ensure_real_dir(&subagents)? {
            return Ok(None);
        }
        let canonical_subagents = fs::canonicalize(&subagents)?;
        let name_matches = canonical_subagents
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| {
                if cfg!(windows) {
                    name.eq_ignore_ascii_case("subagents")
                } else {
                    name == "subagents"
                }
            });
        if canonical_subagents.parent() != Some(canonical_sibling.as_path()) || !name_matches {
            return Err(symlink_or_invalid_error());
        }
        Ok(Some(subagents))
    }

    // A single path resolver for listing, reads and mutations. Never join
    // user-supplied IDs or transcript contents onto the configuration path.
    fn files(&self, directory: Option<&Path>, id: Option<&str>) -> Result<Vec<TranscriptFile>> {
        let scope = directory.map(normalize_directory).transpose()?;
        let mut files = Vec::new();
        for project in self.project_dirs(scope.as_deref())? {
            for entry in fs::read_dir(project)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jsonl")) else {
                    continue;
                };
                if id.is_some_and(|target| !stem.eq_ignore_ascii_case(target)) {
                    continue;
                }
                let Ok(uuid) = parse_strict_uuid(stem) else {
                    continue;
                };
                let path = entry.path();
                let meta = fs::symlink_metadata(&path)?;
                if is_link(&meta) || !meta.is_file() {
                    if id.is_some() {
                        return Err(symlink_or_invalid_error());
                    }
                    continue;
                }
                let canonical = uuid.to_string();
                let info = transcript::info(&path, &meta, &canonical)?;
                // Sanitization maps different paths (e.g. a-b and a_b) to
                // the same directory. Resolve the scope from the actual cwd.
                if let Some(target) = scope.as_deref()
                    && !info
                        .as_ref()
                        .and_then(|info| info.cwd.as_deref())
                        .is_some_and(|cwd| paths_match(cwd, target))
                {
                    continue;
                }
                files.push(TranscriptFile {
                    id: canonical,
                    path,
                    info,
                });
            }
        }
        Ok(files)
    }

    fn project_dirs(&self, directory: Option<&str>) -> Result<Vec<PathBuf>> {
        let root = self.projects_dir();
        if !ensure_real_dir(&root)? {
            return Ok(Vec::new());
        }
        let prefix = if let Some(target) = directory {
            let name = sanitize_path_str(target);
            let exact = root.join(&name);
            if ensure_real_dir(&exact)? {
                return Ok(vec![exact]);
            }
            if name.len() <= MAX_SANITIZED_LENGTH {
                return Ok(Vec::new());
            }
            // Earlier CLIs used a different hash on long paths. The recorded
            // cwd must still match before any candidate is accepted.
            Some(format!("{}-", &name[..MAX_SANITIZED_LENGTH]))
        } else {
            None
        };
        let mut dirs = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if let Some(prefix) = &prefix
                && !entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.get(..prefix.len()))
                    .is_some_and(|candidate| paths_match(candidate, prefix))
            {
                continue;
            }
            let meta = fs::symlink_metadata(entry.path())?;
            if !is_link(&meta) && meta.is_dir() {
                dirs.push(entry.path());
            }
        }
        dirs.sort();
        Ok(dirs)
    }
}

impl SessionQuery {
    fn page<T>(&self, items: impl Iterator<Item = T>) -> Vec<T> {
        items
            .skip(self.offset)
            .take(self.limit.unwrap_or(usize::MAX))
            .collect()
    }
}

struct TranscriptFile {
    id: String,
    path: PathBuf,
    info: Option<SessionInfo>,
}

impl TranscriptFile {
    // Recheck the parent path and file immediately before a mutation.
    fn verify(&self, store: &SessionStore) -> Result<&Path> {
        let root = store.projects_dir();
        let project = self.path.parent().ok_or_else(symlink_or_invalid_error)?;
        if project.parent() != Some(root.as_path())
            || !ensure_real_dir(&root)?
            || !ensure_real_dir(project)?
        {
            return Err(symlink_or_invalid_error());
        }
        let meta = fs::symlink_metadata(&self.path)?;
        if is_link(&meta) || !meta.is_file() {
            return Err(symlink_or_invalid_error());
        }
        Ok(project)
    }
}

pub(crate) fn parse_strict_uuid(input: &str) -> Result<Uuid> {
    if input.len() == 36
        && let Ok(id) = Uuid::try_parse(input)
    {
        return Ok(id);
    }
    Err(Error::InvalidOption(
        "session or message ID must be a canonical UUID",
    ))
}

pub(super) fn validate_agent_id(agent_id: &str) -> Result<&str> {
    if !agent_id.is_empty()
        && agent_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        Ok(agent_id)
    } else {
        Err(Error::InvalidOption("invalid subagent ID"))
    }
}

// Never use subpaths supplied by storage as arbitrary local file paths.
pub(super) fn agent_filename(subpath: &str) -> Result<&str> {
    let name = subpath.strip_prefix("subagents/").filter(|s| {
        s.strip_prefix("agent-")
            .is_some_and(|id| validate_agent_id(id).is_ok())
    });
    name.ok_or(Error::Protocol("invalid stored subagent path"))
}

pub(super) fn subpath_to_agent_id(subpath: &str) -> Result<&str> {
    agent_filename(subpath)?
        .strip_prefix("agent-")
        .ok_or(Error::Protocol("invalid stored subagent path"))
}

pub(super) fn validate_session_title(title: &str) -> Result<&str> {
    let title = title.trim();
    if title.is_empty() {
        return Err(Error::InvalidOption("session title cannot be empty"));
    }
    Ok(title)
}

pub(super) fn validate_session_tag(tag: Option<&str>) -> Result<String> {
    match tag {
        Some(raw) => {
            let cleaned = sanitize_tag(raw);
            if cleaned.is_empty() {
                return Err(Error::InvalidOption(
                    "session tag cannot be empty; pass None to clear",
                ));
            }
            Ok(cleaned)
        }
        None => Ok(String::new()),
    }
}

fn sanitize_tag(input: &str) -> String {
    input
        .chars()
        .filter(|&ch| !is_stripped_tag_char(ch))
        .collect::<String>()
        .trim()
        .to_owned()
}

fn is_stripped_tag_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{E000}'..='\u{F8FF}'
            | '\u{FDD0}'..='\u{FDEF}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{FFFE}'..='\u{FFFF}'
            | '\u{E0000}'..='\u{E007F}'
            | '\u{F0000}'..='\u{FFFFD}'
            | '\u{100000}'..='\u{10FFFD}'
    )
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT covers NTFS junctions as well as symlinks.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

fn session_not_found() -> Error {
    io::Error::new(io::ErrorKind::NotFound, "session not found").into()
}

pub(super) fn subagent_not_found() -> Error {
    io::Error::new(io::ErrorKind::NotFound, "subagent not found").into()
}

fn symlink_or_invalid_error() -> Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "refusing to follow symbolic link or non-regular session path",
    )
    .into()
}

fn ensure_real_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                Err(symlink_or_invalid_error())
            } else {
                Ok(true)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn normalize_directory(dir: &Path) -> Result<String> {
    if dir.as_os_str().is_empty() {
        return Err(Error::InvalidOption("directory cannot be empty"));
    }
    let resolved = match fs::canonicalize(dir) {
        Ok(path) => path,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            normalize_lexical(&std::path::absolute(dir)?)
        }
        Err(err) => return Err(err.into()),
    };
    let text = resolved
        .to_str()
        .ok_or(Error::InvalidOption("directory path must be valid UTF-8"))?;
    let stripped = strip_windows_verbatim_prefix(text);
    Ok(trim_trailing_separators(&stripped).to_owned())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

fn trim_trailing_separators(path: &str) -> &str {
    let bytes = path.as_bytes();
    let mut end = bytes.len();
    while end > 1 && (bytes[end - 1] == b'/' || bytes[end - 1] == b'\\') {
        if end == 3 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            break;
        }
        end -= 1;
    }
    &path[..end]
}

fn paths_match(a: &str, b: &str) -> bool {
    let a = strip_windows_verbatim_prefix(a);
    let b = strip_windows_verbatim_prefix(b);
    let a = trim_trailing_separators(&a);
    let b = trim_trailing_separators(&b);
    if cfg!(windows) {
        let a_norm = a.replace('/', "\\");
        let b_norm = b.replace('/', "\\");
        a_norm.eq_ignore_ascii_case(&b_norm)
    } else {
        a == b
    }
}

fn sanitize_raw(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for unit in path.encode_utf16() {
        if unit <= 0x7f && (unit as u8).is_ascii_alphanumeric() {
            out.push(unit as u8 as char);
        } else {
            out.push('-');
        }
    }
    out
}

fn sanitize_path_str(path: &str) -> String {
    let sanitized = sanitize_raw(path);
    if sanitized.len() <= MAX_SANITIZED_LENGTH {
        sanitized
    } else {
        format!(
            "{}-{}",
            &sanitized[..MAX_SANITIZED_LENGTH],
            simple_hash(path)
        )
    }
}

fn simple_hash(input: &str) -> String {
    let mut hash: i32 = 0;
    for unit in input.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(unit as i32);
    }
    to_base36(hash.unsigned_abs())
}

fn to_base36(mut value: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut buf = Vec::with_capacity(8);
    while value > 0 {
        buf.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).expect("base36 digits are ASCII")
}
