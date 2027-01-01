//! Local filesystem management for Claude Code session transcripts.
//!
//! Claude Code persists sessions as append-only JSONL transcripts under
//! `<config_dir>/projects/<sanitized-cwd>/<session-id>.jsonl`. This module
//! reads, queries, renames, tags, archives, forks, and deletes those local transcripts
//! using synchronous standard-library filesystem APIs without spawning the CLI.

mod archive;
mod external;
mod import;
mod mirror;
pub use external::*;
pub use import::{ImportSessionOptions, ImportSessionResult, import_session_to_store};
pub(crate) use mirror::SessionMirror;
pub use mirror::{
    SessionMirrorError, SessionMirrorFlushMode, SessionMirrorMode, SessionMirrorOptions,
};

#[cfg(test)]
mod management_tests;
#[cfg(test)]
mod tests;
mod transcript;

use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::{Error, Result};

const MAX_SANITIZED_LENGTH: usize = 200;
pub(super) const MAX_SUBAGENT_DEPTH: usize = 16;
const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

/// Local filesystem store rooted at a Claude Code configuration directory
/// (typically `~/.claude` or `$CLAUDE_CONFIG_DIR`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStore {
    config_dir: PathBuf,
}

/// Directory filter and pagination for session listings and conversation history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionQuery {
    /// Restrict listing to sessions belonging to this working directory.
    pub directory: Option<PathBuf>,
    /// Maximum number of results to return.
    pub limit: Option<usize>,
    /// Number of results to skip after ordering and filtering.
    pub offset: usize,
    /// When `directory` is inside a git repository, include sessions from all
    /// git worktrees of that repository. Defaults to `true` (local store only).
    pub include_worktrees: bool,
    /// Include SDK, daemon and nested terminal sessions in local listings.
    /// Defaults to `true`. External stores ignore this filter.
    pub include_programmatic: bool,
    /// Show system notices and compaction boundaries in conversation history.
    /// Defaults to `false`. Pagination applies after this filter.
    pub include_system_messages: bool,
}

impl Default for SessionQuery {
    fn default() -> Self {
        Self {
            directory: None,
            limit: None,
            offset: 0,
            include_worktrees: true,
            include_programmatic: true,
            include_system_messages: false,
        }
    }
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

    pub fn include_worktrees(mut self, include: bool) -> Self {
        self.include_worktrees = include;
        self
    }

    pub fn include_programmatic(mut self, include: bool) -> Self {
        self.include_programmatic = include;
        self
    }

    pub fn include_system_messages(mut self, include: bool) -> Self {
        self.include_system_messages = include;
        self
    }
}

/// Options for offline [`SessionStore::fork_session`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkSessionOptions {
    /// Restrict source session lookup to this working directory.
    pub directory: Option<PathBuf>,
    /// Include the message at this UUID. A compaction summary excludes later
    /// retained messages. A compaction boundary or a prompt queued before its
    /// summary cuts the fork just before that boundary.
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
    /// Display summary, preferring custom title, AI title, last prompt,
    /// summary hint, then first prompt.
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
    /// Local archive mark. A new prompt after archiving makes this `Some(false)`.
    /// Absent for unmarked sessions and external stores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

/// Role of a visible conversation message returned by [`SessionStore::get_session_messages`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMessageKind {
    User,
    Assistant,
    System,
}

/// A visible conversation message reconstructed along the active `parentUuid` chain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMessage {
    /// Message type (`"user"`, `"assistant"` or `"system"`).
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
    /// Spawning subagent ID for nested subagent messages, if present in metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    /// Raw message object. System rows without a nested message retain the
    /// whole transcript entry, including subtype and compaction metadata.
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
        let scopes = options
            .directory
            .as_deref()
            .map(|dir| resolve_directory_scopes(dir, options.include_worktrees))
            .transpose()?;
        for file in self.files_in_scopes(scopes.as_deref(), None, Lookup::Session)? {
            if !options.include_programmatic && file.local.programmatic() {
                continue;
            }
            let Some(info) = file.local_info(self)? else {
                continue;
            };
            if by_id
                .get(&info.session_id)
                .is_none_or(|old| old.last_modified < info.last_modified)
            {
                by_id.insert(info.session_id.clone(), info);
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
        match self.find_in_scope(session_id, directory, true)? {
            Some(file) => file.local_info(self),
            None => Ok(None),
        }
    }

    /// Reconstruct the current conversation in chronological order, including
    /// parallel tool calls and results. Applies pagination to visible messages.
    pub fn get_session_messages(
        &self,
        session_id: &str,
        options: SessionQuery,
    ) -> Result<Vec<SessionMessage>> {
        let file = self
            .find_in_scope(
                session_id,
                options.directory.as_deref(),
                options.include_worktrees,
            )?
            .ok_or_else(session_not_found)?;
        let chain = transcript::chain(&file.path, None, transcript::ChainMode::Main)?;
        Ok(options.page(chain.into_iter().filter_map(|entry| {
            transcript::message(
                entry,
                &file.id,
                transcript::ChainMode::Main,
                None,
                options.include_system_messages,
            )
        })))
    }

    /// List subagent IDs persisted under `<session_id>/subagents/**`
    /// (`agent-<id>.jsonl`, including nested subdirectories), sorted
    /// alphabetically. Returns an empty list when no subagent transcripts exist.
    pub fn list_subagents(
        &self,
        session_id: &str,
        directory: Option<&Path>,
    ) -> Result<Vec<String>> {
        let file = self
            .find_in_scope(session_id, directory, true)?
            .ok_or_else(session_not_found)?;
        let Some(subagents_dir) = self.subagents_dir(&file)? else {
            return Ok(Vec::new());
        };
        let (found, _) = walk_subagents(&subagents_dir, None)?;
        let mut ids: Vec<String> = found.into_iter().map(|entry| entry.agent_id).collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Reconstruct a subagent's independent conversation history in chronological
    /// order, including sidechain entries, parallel tool calls/results, and
    /// parent linkage from sibling `agent-<id>.meta.json` sidecars.
    /// Applies pagination to visible messages.
    pub fn get_subagent_messages(
        &self,
        session_id: &str,
        agent_id: &str,
        options: SessionQuery,
    ) -> Result<Vec<SessionMessage>> {
        let agent_id = validate_agent_id(agent_id)?;
        let file = self
            .find_in_scope(
                session_id,
                options.directory.as_deref(),
                options.include_worktrees,
            )?
            .ok_or_else(session_not_found)?;
        let subagents_dir = self.subagents_dir(&file)?.ok_or_else(subagent_not_found)?;
        let (mut matches, saw_symlink_dir) = walk_subagents(&subagents_dir, Some(agent_id))?;
        if matches.len() > 1 {
            return Err(Error::InvalidOption(
                "ambiguous subagent ID across nested subagent directories",
            ));
        }
        let found = match matches.pop() {
            Some(found) => found,
            None if saw_symlink_dir => return Err(symlink_or_invalid_error()),
            None => return Err(subagent_not_found()),
        };
        let parent = read_subagent_sidecar(&found.path, &found.canonical_parent, agent_id)?
            .as_ref()
            .map(transcript::parse_subagent_parent)
            .transpose()?
            .unwrap_or_default();
        let chain = transcript::chain(&found.path, None, transcript::ChainMode::Subagent)?;
        Ok(options.page(chain.into_iter().filter_map(|entry| {
            transcript::message(
                entry,
                &file.id,
                transcript::ChainMode::Subagent,
                Some(&parent),
                options.include_system_messages,
            )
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
    /// its file checkpoints are never modified. See [`ForkSessionOptions`]
    /// for cutoffs around compaction.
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
        let chain = transcript::chain(&file.path, cutoff, transcript::ChainMode::Fork)?;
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
        self.find_in_scope(session_id, directory, false)
    }

    fn find_in_scope(
        &self,
        session_id: &str,
        directory: Option<&Path>,
        include_worktrees: bool,
    ) -> Result<Option<TranscriptFile>> {
        self.resolve_session(session_id, directory, include_worktrees, Lookup::Session)
    }

    fn resolve_session(
        &self,
        session_id: &str,
        directory: Option<&Path>,
        include_worktrees: bool,
        lookup: Lookup,
    ) -> Result<Option<TranscriptFile>> {
        let id = parse_strict_uuid(session_id)?.to_string();
        let Some(dir) = directory else {
            let mut files = self.files_in_scopes(None, Some(&id), lookup)?;
            if files.len() > 1 {
                return Err(Error::InvalidOption(
                    "ambiguous session ID; specify a unique project directory",
                ));
            }
            return Ok(files.pop());
        };
        let primary = normalize_directory(dir)?;
        let mut primary_files =
            self.files_in_scopes(Some(std::slice::from_ref(&primary)), Some(&id), lookup)?;
        if primary_files.len() > 1 {
            return Err(Error::InvalidOption(
                "ambiguous session ID; specify a unique project directory",
            ));
        }
        if let Some(file) = primary_files.pop() {
            return Ok(Some(file));
        }
        if !include_worktrees {
            return Ok(None);
        }
        let siblings = discover_sibling_worktrees(&primary);
        if siblings.is_empty() {
            return Ok(None);
        }
        let mut sibling_files = self.files_in_scopes(Some(&siblings), Some(&id), lookup)?;
        if sibling_files.len() > 1 {
            return Err(Error::InvalidOption(
                "ambiguous session ID; specify a unique project directory",
            ));
        }
        Ok(sibling_files.pop())
    }

    fn session_dir(&self, file: &TranscriptFile) -> Result<Option<PathBuf>> {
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
        Ok(Some(canonical_sibling))
    }

    fn subagents_dir(&self, file: &TranscriptFile) -> Result<Option<PathBuf>> {
        let Some(canonical_sibling) = self.session_dir(file)? else {
            return Ok(None);
        };
        let subagents = canonical_sibling.join("subagents");
        if !ensure_real_dir(&subagents)? {
            return Ok(None);
        }
        let canonical_subagents = fs::canonicalize(&subagents)?;
        if canonical_subagents.parent() != Some(canonical_sibling.as_path())
            || !filename_matches(canonical_subagents.file_name(), "subagents")
        {
            return Err(symlink_or_invalid_error());
        }
        Ok(Some(subagents))
    }

    // A single path resolver for listing, reads and mutations. Never join
    // user-supplied IDs or transcript contents onto the configuration path.
    fn files_in_scopes(
        &self,
        scopes: Option<&[String]>,
        id: Option<&str>,
        lookup: Lookup,
    ) -> Result<Vec<TranscriptFile>> {
        let mut files = Vec::new();
        for project in self.project_dirs_for_scopes(scopes)? {
            for entry in fs::read_dir(&project)? {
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
                let (transcript::ExtractedMetadata { info, cwd }, local) =
                    transcript::info(&path, &meta, &canonical)?;
                // Sanitization maps different paths (e.g. a-b and a_b) to
                // the same directory. Raw imports can lack a display summary
                // or even a cwd. In that case require an exact project key,
                // never a legacy hash-prefix match.
                if let Some(allowed) = scopes {
                    let matches = match (lookup, cwd.as_deref()) {
                        (Lookup::Session, _) if info.is_none() => false,
                        (_, Some(cwd)) => allowed.iter().any(|target| paths_match(cwd, target)),
                        (Lookup::Import, None) => allowed.iter().any(|target| {
                            filename_matches(project.file_name(), &sanitize_path_str(target))
                        }),
                        _ => false,
                    };
                    if !matches {
                        continue;
                    }
                }
                files.push(TranscriptFile {
                    id: canonical,
                    path,
                    info,
                    local,
                });
            }
        }
        Ok(files)
    }

    fn project_dirs_for_scopes(&self, scopes: Option<&[String]>) -> Result<Vec<PathBuf>> {
        let Some(scopes) = scopes else {
            return self.project_dirs(None);
        };
        let mut seen = HashSet::new();
        let mut dirs = Vec::new();
        for target in scopes {
            for dir in self.project_dirs(Some(target))? {
                let key = dir.file_name().and_then(|n| n.to_str()).map(|name| {
                    if cfg!(windows) {
                        name.to_ascii_lowercase()
                    } else {
                        name.to_owned()
                    }
                });
                if let Some(key) = key
                    && seen.insert(key)
                {
                    dirs.push(dir);
                }
            }
        }
        Ok(dirs)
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

#[derive(Clone, Copy)]
enum Lookup {
    Session,
    Import,
}

struct TranscriptFile {
    id: String,
    path: PathBuf,
    info: Option<SessionInfo>,
    local: transcript::LocalMetadata,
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

pub(super) struct ParsedSubagentSubpath<'a> {
    pub(super) dir_segments: Vec<&'a str>,
    pub(super) agent_id: &'a str,
}

// Never use subpaths supplied by storage as arbitrary local file paths.
pub(super) fn parse_subagent_subpath(subpath: &str) -> Result<ParsedSubagentSubpath<'_>> {
    let invalid = || Error::Protocol("invalid stored subagent path");
    if subpath.is_empty()
        || subpath
            .bytes()
            .any(|b| matches!(b, b'\\' | b'\0') || b.is_ascii_control())
    {
        return Err(invalid());
    }
    let rest = subpath.strip_prefix("subagents/").ok_or_else(invalid)?;
    let segments: Vec<&str> = rest.split('/').collect();
    let Some((last, dirs)) = segments.split_last() else {
        return Err(invalid());
    };
    if dirs.len() > MAX_SUBAGENT_DEPTH {
        return Err(invalid());
    }
    for &seg in dirs {
        if !is_safe_subagent_dir_segment(seg) {
            return Err(invalid());
        }
    }
    let agent_id = last
        .strip_prefix("agent-")
        .filter(|id| validate_agent_id(id).is_ok())
        .ok_or_else(invalid)?;
    Ok(ParsedSubagentSubpath {
        dir_segments: dirs.to_vec(),
        agent_id,
    })
}

pub(super) fn subpath_to_agent_id(subpath: &str) -> Result<&str> {
    Ok(parse_subagent_subpath(subpath)?.agent_id)
}

fn is_safe_subagent_dir_segment(segment: &str) -> bool {
    if segment.is_empty()
        || segment.starts_with('.')
        || segment.ends_with('.')
        || segment.contains("..")
        || !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    let stem = segment.split('.').next().unwrap_or(segment);
    !is_windows_reserved_name(stem)
}

fn is_windows_reserved_name(stem: &str) -> bool {
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

struct DiscoveredSubagent {
    agent_id: String,
    path: PathBuf,
    canonical_parent: PathBuf,
}

fn walk_subagents(
    subagents_dir: &Path,
    target_agent_id: Option<&str>,
) -> Result<(Vec<DiscoveredSubagent>, bool)> {
    let canonical_root = fs::canonicalize(subagents_dir)?;
    let mut found = Vec::new();
    let mut saw_symlink_dir = false;
    walk_subagents_rec(
        subagents_dir,
        &canonical_root,
        &canonical_root,
        0,
        target_agent_id,
        &mut found,
        &mut saw_symlink_dir,
    )?;
    Ok((found, saw_symlink_dir))
}

fn walk_subagents_rec(
    current_dir: &Path,
    current_canonical: &Path,
    canonical_root: &Path,
    depth: usize,
    target_agent_id: Option<&str>,
    found: &mut Vec<DiscoveredSubagent>,
    saw_symlink_dir: &mut bool,
) -> Result<()> {
    if depth > MAX_SUBAGENT_DEPTH {
        return Err(Error::Protocol("subagent directory nesting exceeds limit"));
    }
    let mut entries: Vec<_> = fs::read_dir(current_dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    let expected_target = target_agent_id.map(|id| format!("agent-{id}.jsonl"));

    for entry in entries {
        let os_name = entry.file_name();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let matches_target_name = expected_target
            .as_deref()
            .is_some_and(|expected| filename_matches(Some(os_name.as_os_str()), expected));

        if is_link(&meta) {
            if matches_target_name {
                return Err(symlink_or_invalid_error());
            }
            if meta.is_dir() || fs::metadata(&path).is_ok_and(|target| target.is_dir()) {
                *saw_symlink_dir = true;
            }
            continue;
        }
        if meta.is_file() {
            let Some(name) = os_name.to_str() else {
                continue;
            };
            let Some(agent_id) = name
                .strip_prefix("agent-")
                .and_then(|s| s.strip_suffix(".jsonl"))
                .filter(|id| validate_agent_id(id).is_ok())
            else {
                continue;
            };
            if target_agent_id.is_some_and(|target| target != agent_id) {
                continue;
            }
            let canonical_target = fs::canonicalize(&path)?;
            if canonical_target.parent() != Some(current_canonical)
                || !canonical_target.starts_with(canonical_root)
                || !filename_matches(canonical_target.file_name(), name)
            {
                return Err(symlink_or_invalid_error());
            }
            found.push(DiscoveredSubagent {
                agent_id: agent_id.to_owned(),
                path,
                canonical_parent: current_canonical.to_path_buf(),
            });
        } else if meta.is_dir() {
            if matches_target_name {
                return Err(symlink_or_invalid_error());
            }
            let canonical_child = fs::canonicalize(&path)?;
            if canonical_child.parent() != Some(current_canonical)
                || !canonical_child.starts_with(canonical_root)
            {
                return Err(symlink_or_invalid_error());
            }
            walk_subagents_rec(
                &path,
                &canonical_child,
                canonical_root,
                depth + 1,
                target_agent_id,
                found,
                saw_symlink_dir,
            )?;
        } else if matches_target_name {
            return Err(symlink_or_invalid_error());
        }
    }
    Ok(())
}

fn read_subagent_sidecar(
    transcript_path: &Path,
    canonical_parent: &Path,
    agent_id: &str,
) -> Result<Option<Value>> {
    let expected_name = format!("agent-{agent_id}.meta.json");
    let sidecar = transcript_path.with_file_name(&expected_name);
    read_sidecar(
        &sidecar,
        canonical_parent,
        &expected_name,
        MAX_SIDECAR_BYTES,
    )
}

fn read_sidecar(
    path: &Path,
    canonical_parent: &Path,
    expected_name: &str,
    limit: u64,
) -> Result<Option<Value>> {
    let file = match open_verified_file(path, canonical_parent, expected_name) {
        Ok(file) => file,
        Err(Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    if file.metadata()?.len() > limit {
        return Err(Error::Protocol("session metadata sidecar exceeds limit"));
    }
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(Error::Protocol("session metadata sidecar exceeds limit"));
    }
    Ok(Some(serde_json::from_slice(&buf)?))
}

fn open_verified_file(
    path: &Path,
    canonical_parent: &Path,
    expected_name: &str,
) -> Result<fs::File> {
    let meta = fs::symlink_metadata(path)?;
    if is_link(&meta) || !meta.is_file() {
        return Err(symlink_or_invalid_error());
    }
    let canonical = fs::canonicalize(path)?;
    if canonical.parent() != Some(canonical_parent)
        || !filename_matches(canonical.file_name(), expected_name)
    {
        return Err(symlink_or_invalid_error());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT avoids following a reparse point if swapped in.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    let opened_meta = file.metadata()?;
    if is_link(&opened_meta) || !opened_meta.is_file() {
        return Err(symlink_or_invalid_error());
    }
    Ok(file)
}

fn filename_matches(actual: Option<&OsStr>, expected: &str) -> bool {
    actual.and_then(|s| s.to_str()).is_some_and(|name| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(expected)
        } else {
            name == expected
        }
    })
}

fn resolve_directory_scopes(directory: &Path, include_worktrees: bool) -> Result<Vec<String>> {
    let primary = normalize_directory(directory)?;
    let mut scopes = vec![primary.clone()];
    if include_worktrees {
        scopes.extend(discover_sibling_worktrees(&primary));
    }
    Ok(scopes)
}

fn discover_sibling_worktrees(primary: &str) -> Vec<String> {
    let dir = Path::new(primary);
    if !dir.is_dir() {
        return Vec::new();
    }
    let output = match Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return Vec::new(),
    };
    let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
        return Vec::new();
    };
    let mut siblings = Vec::<String>::new();
    let paths = parse_worktree_porcelain(stdout);
    if paths.len() <= 1 {
        return siblings;
    }
    for raw in paths {
        if raw.is_empty()
            || raw.bytes().any(|b| b == b'\0' || b.is_ascii_control())
            || !Path::new(raw).is_absolute()
        {
            continue;
        }
        let Ok(normalized) = normalize_directory(Path::new(raw)) else {
            continue;
        };
        if paths_match(&normalized, primary)
            || siblings.iter().any(|seen| paths_match(seen, &normalized))
        {
            continue;
        }
        siblings.push(normalized);
    }
    siblings
}

fn parse_worktree_porcelain(stdout: &str) -> Vec<&str> {
    let mut paths = Vec::new();
    let mut current: Option<&str> = None;
    let mut is_bare = false;
    for line in stdout.lines() {
        if line.is_empty() {
            if let Some(path) = current.take()
                && !is_bare
            {
                paths.push(path);
            }
            is_bare = false;
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(path);
        } else if line == "bare" {
            is_bare = true;
        }
    }
    if let Some(path) = current
        && !is_bare
    {
        paths.push(path);
    }
    paths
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
            let abs = normalize_lexical(&std::path::absolute(dir)?);
            canonicalize_existing_ancestor(&abs)?
        }
        Err(err) => return Err(err.into()),
    };
    let text = resolved
        .to_str()
        .ok_or(Error::InvalidOption("directory path must be valid UTF-8"))?;
    let stripped = strip_windows_verbatim_prefix(text);
    Ok(trim_trailing_separators(&stripped).to_owned())
}

fn canonicalize_existing_ancestor(path: &Path) -> io::Result<PathBuf> {
    let mut current = path;
    let mut tail = Vec::new();
    loop {
        match fs::canonicalize(current) {
            Ok(mut base) => {
                for component in tail.into_iter().rev() {
                    base.push(component);
                }
                return Ok(base);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (current.parent(), current.file_name()) else {
                    return Ok(path.to_path_buf());
                };
                tail.push(name);
                current = parent;
            }
            Err(err) => return Err(err),
        }
    }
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

pub(crate) fn strip_windows_verbatim_prefix(path: &str) -> String {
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
        a_norm
            .nfc()
            .map(|ch| ch.to_ascii_lowercase())
            .eq(b_norm.nfc().map(|ch| ch.to_ascii_lowercase()))
    } else {
        a.nfc().eq(b.nfc())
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
    // Normalize before both sanitization and the long-key hash. Keep the
    // original filesystem path for operations such as worktree discovery.
    let path: String = path.nfc().collect();
    let sanitized = sanitize_raw(&path);
    if sanitized.len() <= MAX_SANITIZED_LENGTH {
        sanitized
    } else {
        format!(
            "{}-{}",
            &sanitized[..MAX_SANITIZED_LENGTH],
            simple_hash(&path)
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
