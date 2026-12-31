//! External append-only session persistence, batching, and high-level management.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    panic::AssertUnwindSafe,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::{FutureExt, future::BoxFuture};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
    ForkSessionOptions, ForkSessionResult, SessionInfo, SessionMessage, SessionQuery,
    agent_filename, normalize_directory, parse_strict_uuid, paths_match, sanitize_path_str,
    session_not_found, subagent_not_found, subpath_to_agent_id, transcript, validate_agent_id,
    validate_session_tag, validate_session_title,
};
use crate::{Error, Result, error::deadline};

/// A logical transcript key. Treat these values as data, never as trusted paths.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub project_key: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subpath: Option<String>,
}

impl SessionKey {
    /// Compute the same project key as the local transcript store.
    pub fn project_key(directory: impl AsRef<Path>) -> Result<String> {
        Ok(sanitize_path_str(&normalize_directory(directory.as_ref())?))
    }

    pub fn new(directory: impl AsRef<Path>, session_id: &str) -> Result<Self> {
        Ok(Self {
            project_key: Self::project_key(directory)?,
            session_id: parse_strict_uuid(session_id)?.to_string(),
            subpath: None,
        })
    }

    /// Construct a subagent transcript key (`subpath = Some("subagents/agent-<agent_id>")`).
    pub fn subagent(directory: impl AsRef<Path>, session_id: &str, agent_id: &str) -> Result<Self> {
        Self::new(directory, session_id)?.with_subagent(agent_id)
    }

    /// Derive a subagent transcript key belonging to this session.
    pub fn with_subagent(&self, agent_id: &str) -> Result<Self> {
        let agent_id = validate_agent_id(agent_id)?;
        Ok(Self {
            project_key: self.project_key.clone(),
            session_id: self.session_id.clone(),
            subpath: Some(format!("subagents/agent-{agent_id}")),
        })
    }

    /// Validate and return the subagent ID if this key targets a subagent transcript.
    pub fn agent_id(&self) -> Result<Option<&str>> {
        self.subpath.as_deref().map(subpath_to_agent_id).transpose()
    }
}

/// A batch of transcript entries targeting one [`SessionKey`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAppendBatch {
    pub key: SessionKey,
    pub entries: Vec<Value>,
}

impl SessionAppendBatch {
    pub fn new(key: SessionKey, entries: Vec<Value>) -> Self {
        Self { key, entries }
    }
}

/// A main transcript available for continuation, with modification time in Unix milliseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSession {
    pub session_id: String,
    pub mtime: u64,
}

pub type StoreFuture<'a, T> = BoxFuture<'a, Result<T>>;

/// Storage adapter for raw CLI transcript entries. Append each batch in order,
/// deduplicate UUIDs and retain all UUID-less records, including titles and tags.
/// Implementations must isolate projects and protect stored transcripts as sensitive data.
pub trait ExternalSessionStore: Send + Sync {
    fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()>;
    fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>>;

    /// Append multiple key/entries batches in order. Backends with native batch
    /// or transaction support can override this to perform a single round-trip.
    /// The default implementation calls [`Self::append`] sequentially.
    fn append_batch<'a>(&'a self, batches: &'a [SessionAppendBatch]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            for batch in batches {
                self.append(&batch.key, &batch.entries).await?;
            }
            Ok(())
        })
    }

    /// Required only for continue_conversation or explicit listings.
    fn list_sessions<'a>(&'a self, _project: &'a str) -> StoreFuture<'a, Vec<StoredSession>> {
        Box::pin(async {
            Err(Error::InvalidOption(
                "external store does not support listing",
            ))
        })
    }

    /// Required only for unscoped cross-project listings or lookups (`directory: None`).
    fn list_projects<'a>(&'a self) -> StoreFuture<'a, Vec<String>> {
        Box::pin(async {
            Err(Error::InvalidOption(
                "external store does not support listing projects",
            ))
        })
    }

    /// Modification timestamp in Unix milliseconds for a single key, if known.
    /// Allows metadata lookups without scanning an entire project.
    fn stat<'a>(&'a self, _key: &'a SessionKey) -> StoreFuture<'a, Option<u64>> {
        Box::pin(async { Ok(None) })
    }

    /// If omitted, only the main transcript is restored.
    fn list_subkeys<'a>(&'a self, _main: &'a SessionKey) -> StoreFuture<'a, Vec<String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Deleting a main transcript also removes its subkeys. Never called implicitly.
    fn delete<'a>(&'a self, _key: &'a SessionKey) -> StoreFuture<'a, ()> {
        Box::pin(async {
            Err(Error::InvalidOption(
                "external store does not support deletion",
            ))
        })
    }
}

pub(super) async fn call_store<T>(
    operation: &'static str,
    timeout: Option<Duration>,
    call: impl Future<Output = Result<T>>,
) -> Result<T> {
    let work = async {
        match AssertUnwindSafe(call).catch_unwind().await {
            Ok(Ok(value)) => Ok(value),
            _ => Err(Error::SessionStore { operation }),
        }
    };
    match timeout {
        Some(duration) => deadline(operation, duration, work).await,
        None => work.await,
    }
}

/// High-level asynchronous session manager backed by an [`ExternalSessionStore`],
/// aligned with local [`SessionStore`](super::SessionStore) semantics.
///
/// Adapter errors and panics are redacted to [`Error::SessionStore`] so backend
/// diagnostics and credentials are never leaked.
#[derive(Clone)]
pub struct ExternalSessionManager {
    store: Arc<dyn ExternalSessionStore>,
    timeout: Option<Duration>,
}

impl std::fmt::Debug for ExternalSessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalSessionManager")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl From<Arc<dyn ExternalSessionStore>> for ExternalSessionManager {
    fn from(store: Arc<dyn ExternalSessionStore>) -> Self {
        Self::new(store)
    }
}

struct ExternalTranscript {
    key: SessionKey,
    entries: Vec<Value>,
    info: Option<SessionInfo>,
}

impl ExternalSessionManager {
    /// Create a session manager backed by the given external store.
    pub fn new(store: Arc<dyn ExternalSessionStore>) -> Self {
        Self {
            store,
            timeout: None,
        }
    }

    /// Apply a per-operation timeout to underlying store calls.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Access the underlying external session store.
    pub fn store(&self) -> &Arc<dyn ExternalSessionStore> {
        &self.store
    }

    /// Order newest first. For a UUID present in several projects, the newest
    /// transcript supplies the listing. A lookup by UUID alone rejects ambiguity.
    pub async fn list_sessions(&self, options: SessionQuery) -> Result<Vec<SessionInfo>> {
        let scope = options
            .directory
            .as_deref()
            .map(normalize_directory)
            .transpose()?;
        let projects = if let Some(target) = scope.as_deref() {
            vec![sanitize_path_str(target)]
        } else {
            let mut projects =
                call_store("list_projects", self.timeout, self.store.list_projects()).await?;
            projects.sort();
            projects.dedup();
            projects
        };

        let mut by_id = HashMap::<String, SessionInfo>::new();
        for project_key in projects {
            validate_stored_project_key(&project_key)?;
            let stored_sessions = call_store(
                "list_sessions",
                self.timeout,
                self.store.list_sessions(&project_key),
            )
            .await?;
            for stored in stored_sessions {
                let Ok(uuid) = parse_strict_uuid(&stored.session_id) else {
                    continue;
                };
                let canonical = uuid.to_string();
                let key = SessionKey {
                    project_key: project_key.clone(),
                    session_id: canonical.clone(),
                    subpath: None,
                };
                let Some(entries) = self.load_non_empty(&key).await? else {
                    continue;
                };
                let extracted =
                    transcript::metadata_from_entries(&entries, &canonical, Some(stored.mtime))?;
                if let Some(target) = scope.as_deref()
                    && let Some(cwd) = extracted.cwd.as_deref()
                    && !paths_match(cwd, target)
                {
                    continue;
                }
                let Some(info) = extracted.info else {
                    continue;
                };
                if by_id
                    .get(&canonical)
                    .is_none_or(|old| old.last_modified < info.last_modified)
                {
                    by_id.insert(canonical, info);
                }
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

    /// Read metadata by UUID. A missing, empty or sidechain transcript yields `None`.
    pub async fn get_session_info(
        &self,
        session_id: &str,
        directory: Option<&Path>,
    ) -> Result<Option<SessionInfo>> {
        Ok(self
            .find(session_id, directory, true)
            .await?
            .and_then(|transcript| transcript.info))
    }

    /// Reconstruct the current conversation in chronological order, including
    /// parallel tool calls and results. Applies pagination to visible messages.
    pub async fn get_session_messages(
        &self,
        session_id: &str,
        options: SessionQuery,
    ) -> Result<Vec<SessionMessage>> {
        let found = self
            .find(session_id, options.directory.as_deref(), false)
            .await?
            .ok_or_else(session_not_found)?;
        let chain =
            transcript::chain_from_entries(found.entries, None, transcript::ChainMode::Main)?;
        Ok(options.page(chain.into_iter().filter_map(|entry| {
            transcript::message(entry, &found.key.session_id, transcript::ChainMode::Main)
        })))
    }

    /// List validated subagent IDs persisted for the given session, sorted alphabetically.
    pub async fn list_subagents(
        &self,
        session_id: &str,
        directory: Option<&Path>,
    ) -> Result<Vec<String>> {
        let found = self
            .find(session_id, directory, false)
            .await?
            .ok_or_else(session_not_found)?;
        let subkeys = call_store(
            "list_subkeys",
            self.timeout,
            self.store.list_subkeys(&found.key),
        )
        .await?;
        let mut ids = Vec::with_capacity(subkeys.len());
        for subpath in subkeys {
            ids.push(subpath_to_agent_id(&subpath)?.to_owned());
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Reconstruct a subagent's independent conversation history in chronological
    /// order, including sidechain entries and parallel tool calls/results.
    /// Applies pagination to visible messages.
    pub async fn get_subagent_messages(
        &self,
        session_id: &str,
        agent_id: &str,
        options: SessionQuery,
    ) -> Result<Vec<SessionMessage>> {
        let agent_id = validate_agent_id(agent_id)?;
        let found = self
            .find(session_id, options.directory.as_deref(), false)
            .await?
            .ok_or_else(session_not_found)?;
        let subkey = found.key.with_subagent(agent_id)?;
        let entries = call_store("load", self.timeout, self.store.load(&subkey))
            .await?
            .ok_or_else(subagent_not_found)?;
        let chain = transcript::chain_from_entries(entries, None, transcript::ChainMode::Subagent)?;
        Ok(options.page(chain.into_iter().filter_map(|entry| {
            transcript::message(
                entry,
                &found.key.session_id,
                transcript::ChainMode::Subagent,
            )
        })))
    }

    /// Append a custom title entry (`type = "custom-title"`) to the session
    /// transcript without overwriting existing entries. Later entries take precedence.
    pub async fn rename_session(
        &self,
        session_id: &str,
        title: &str,
        directory: Option<&Path>,
    ) -> Result<()> {
        let title = validate_session_title(title)?;
        let found = self
            .find(session_id, directory, false)
            .await?
            .ok_or_else(session_not_found)?;
        let entry = transcript::custom_title_entry(&found.key.session_id, title);
        call_store(
            "append",
            self.timeout,
            self.store.append(&found.key, std::slice::from_ref(&entry)),
        )
        .await
    }

    /// Append a tag entry (`type = "tag"`) to the session transcript without
    /// overwriting existing entries. Pass `None` to clear the tag; later entries
    /// take precedence.
    pub async fn tag_session(
        &self,
        session_id: &str,
        tag: Option<&str>,
        directory: Option<&Path>,
    ) -> Result<()> {
        let sanitized = validate_session_tag(tag)?;
        let found = self
            .find(session_id, directory, false)
            .await?
            .ok_or_else(session_not_found)?;
        let entry = transcript::tag_entry(&found.key.session_id, &sanitized);
        call_store(
            "append",
            self.timeout,
            self.store.append(&found.key, std::slice::from_ref(&entry)),
        )
        .await
    }

    /// Copy a resumable branch under a fresh UUID in the same project. The
    /// original transcript is never modified, and the cutoff message is included.
    pub async fn fork_session(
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
        let found = self
            .find(session_id, options.directory.as_deref(), false)
            .await?
            .ok_or_else(session_not_found)?;
        let chain =
            transcript::chain_from_entries(found.entries, cutoff, transcript::ChainMode::Main)?;
        let title = options
            .title
            .map(|title| title.trim().to_owned())
            .or_else(|| {
                found
                    .info
                    .as_ref()
                    .map(|info| format!("{} (fork)", info.summary))
            });
        let new_session_id = Uuid::new_v4().to_string();
        let forked_entries =
            transcript::build_fork_entries(chain, &found.key.session_id, &new_session_id, title)?;
        let target = SessionKey {
            project_key: found.key.project_key,
            session_id: new_session_id.clone(),
            subpath: None,
        };
        call_store(
            "append",
            self.timeout,
            self.store.append(&target, &forked_entries),
        )
        .await?;
        Ok(ForkSessionResult {
            session_id: new_session_id,
        })
    }

    /// Permanently delete the session transcript. Per [`ExternalSessionStore::delete`],
    /// deleting a main transcript key also removes its subkeys in conforming backends.
    pub async fn delete_session(&self, session_id: &str, directory: Option<&Path>) -> Result<()> {
        let found = self
            .find(session_id, directory, false)
            .await?
            .ok_or_else(session_not_found)?;
        call_store("delete", self.timeout, self.store.delete(&found.key)).await
    }

    /// Permanently delete the session transcript and all of its validated subagent
    /// transcripts. Subagent keys are validated before any deletion and removed
    /// before the main transcript so the main transcript is removed last.
    pub async fn delete_session_with_subagents(
        &self,
        session_id: &str,
        directory: Option<&Path>,
    ) -> Result<()> {
        let found = self
            .find(session_id, directory, false)
            .await?
            .ok_or_else(session_not_found)?;
        let subkeys = call_store(
            "list_subkeys",
            self.timeout,
            self.store.list_subkeys(&found.key),
        )
        .await?;
        let mut validated = Vec::with_capacity(subkeys.len());
        for subpath in subkeys {
            agent_filename(&subpath)?;
            validated.push(SessionKey {
                subpath: Some(subpath),
                ..found.key.clone()
            });
        }
        for subkey in &validated {
            call_store("delete", self.timeout, self.store.delete(subkey)).await?;
        }
        call_store("delete", self.timeout, self.store.delete(&found.key)).await
    }

    /// Validate keys and entries, then persist multiple batches via
    /// [`ExternalSessionStore::append_batch`].
    pub async fn append_batch(&self, batches: &[SessionAppendBatch]) -> Result<()> {
        for batch in batches {
            validate_session_key(&batch.key)?;
            if !batch.entries.iter().all(Value::is_object) {
                return Err(Error::Protocol("invalid session store entry"));
            }
        }
        if batches.iter().all(|batch| batch.entries.is_empty()) {
            return Ok(());
        }
        call_store(
            "append_batch",
            self.timeout,
            self.store.append_batch(batches),
        )
        .await
    }

    async fn load_non_empty(&self, key: &SessionKey) -> Result<Option<Vec<Value>>> {
        Ok(call_store("load", self.timeout, self.store.load(key))
            .await?
            .filter(|rows| !rows.is_empty()))
    }

    async fn find(
        &self,
        session_id: &str,
        directory: Option<&Path>,
        with_mtime: bool,
    ) -> Result<Option<ExternalTranscript>> {
        let id = parse_strict_uuid(session_id)?.to_string();
        if let Some(dir) = directory {
            let scope = normalize_directory(dir)?;
            let key = SessionKey {
                project_key: sanitize_path_str(&scope),
                session_id: id,
                subpath: None,
            };
            let Some(entries) = self.load_non_empty(&key).await? else {
                return Ok(None);
            };
            let mtime = if with_mtime {
                call_store("stat", self.timeout, self.store.stat(&key)).await?
            } else {
                None
            };
            let extracted = transcript::metadata_from_entries(&entries, &key.session_id, mtime)?;
            if let Some(cwd) = extracted.cwd.as_deref()
                && !paths_match(cwd, &scope)
            {
                return Ok(None);
            }
            return Ok(Some(ExternalTranscript {
                key,
                entries,
                info: extracted.info,
            }));
        }

        let mut projects =
            call_store("list_projects", self.timeout, self.store.list_projects()).await?;
        projects.sort();
        projects.dedup();
        let mut matches = Vec::new();
        for project_key in projects {
            validate_stored_project_key(&project_key)?;
            let sessions = call_store(
                "list_sessions",
                self.timeout,
                self.store.list_sessions(&project_key),
            )
            .await?;
            for stored in sessions {
                if !stored.session_id.eq_ignore_ascii_case(&id) {
                    continue;
                }
                let Ok(parsed) = parse_strict_uuid(&stored.session_id) else {
                    continue;
                };
                let canonical = parsed.to_string();
                let key = SessionKey {
                    project_key: project_key.clone(),
                    session_id: canonical.clone(),
                    subpath: None,
                };
                let Some(entries) = self.load_non_empty(&key).await? else {
                    continue;
                };
                let extracted =
                    transcript::metadata_from_entries(&entries, &canonical, Some(stored.mtime))?;
                matches.push(ExternalTranscript {
                    key,
                    entries,
                    info: extracted.info,
                });
                if matches.len() > 1 {
                    return Err(Error::InvalidOption(
                        "ambiguous session ID; specify a unique project directory",
                    ));
                }
            }
        }
        Ok(matches.pop())
    }
}

fn is_valid_project_key(project_key: &str) -> bool {
    !project_key.is_empty()
        && project_key != "."
        && project_key != ".."
        && !project_key.contains("..")
        && !project_key
            .bytes()
            .any(|b| matches!(b, b'/' | b'\\' | b'\0') || b.is_ascii_control())
}

fn validate_stored_project_key(project_key: &str) -> Result<()> {
    if is_valid_project_key(project_key) {
        Ok(())
    } else {
        Err(Error::Protocol("invalid stored project key"))
    }
}

fn validate_session_key(key: &SessionKey) -> Result<()> {
    if !is_valid_project_key(&key.project_key) {
        return Err(Error::InvalidOption("invalid project key"));
    }
    parse_strict_uuid(&key.session_id)?;
    if let Some(subpath) = key.subpath.as_deref() {
        agent_filename(subpath).map_err(|_| Error::InvalidOption("invalid subagent subpath"))?;
    }
    Ok(())
}

#[derive(Default)]
struct Transcript {
    entries: Vec<Value>,
    ids: HashSet<String>,
    mtime: u64,
}

fn current_unix_millis() -> Result<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Protocol("storage clock predates Unix epoch"))?;
    now.as_millis()
        .try_into()
        .map_err(|_| Error::Protocol("storage timestamp outside supported range"))
}

fn append_transcript_entries(transcript: &mut Transcript, entries: &[Value], mtime: u64) {
    for entry in entries {
        if let Some(id) = entry["uuid"].as_str()
            && !transcript.ids.insert(id.to_owned())
        {
            continue;
        }
        transcript.entries.push(entry.clone());
    }
    transcript.mtime = mtime;
}

/// In-memory reference adapter for tests and short-lived applications.
#[derive(Default)]
pub struct InMemorySessionStore {
    data: Mutex<BTreeMap<SessionKey, Transcript>>,
}

impl InMemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ExternalSessionStore for InMemorySessionStore {
    fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            if entries.is_empty() {
                return Ok(());
            }
            if !entries.iter().all(Value::is_object) {
                return Err(Error::Protocol("invalid session store entry"));
            }
            let now = current_unix_millis()?;
            let mut data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            let transcript = data.entry(key.clone()).or_default();
            append_transcript_entries(transcript, entries, now);
            Ok(())
        })
    }

    fn append_batch<'a>(&'a self, batches: &'a [SessionAppendBatch]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            if batches.iter().all(|batch| batch.entries.is_empty()) {
                return Ok(());
            }
            if !batches
                .iter()
                .all(|batch| batch.entries.iter().all(Value::is_object))
            {
                return Err(Error::Protocol("invalid session store entry"));
            }
            let now = current_unix_millis()?;
            let mut data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            for batch in batches {
                if batch.entries.is_empty() {
                    continue;
                }
                let transcript = data.entry(batch.key.clone()).or_default();
                append_transcript_entries(transcript, &batch.entries, now);
            }
            Ok(())
        })
    }

    fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
        Box::pin(async move {
            let data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            Ok(data.get(key).map(|transcript| transcript.entries.clone()))
        })
    }

    fn list_sessions<'a>(&'a self, project: &'a str) -> StoreFuture<'a, Vec<StoredSession>> {
        Box::pin(async move {
            let data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            Ok(data
                .iter()
                .filter(|(key, _)| key.project_key == project && key.subpath.is_none())
                .map(|(key, transcript)| StoredSession {
                    session_id: key.session_id.clone(),
                    mtime: transcript.mtime,
                })
                .collect())
        })
    }

    fn list_projects<'a>(&'a self) -> StoreFuture<'a, Vec<String>> {
        Box::pin(async move {
            let data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            let mut projects = Vec::new();
            for key in data.keys() {
                if key.subpath.is_none()
                    && projects.last().map(String::as_str) != Some(key.project_key.as_str())
                {
                    projects.push(key.project_key.clone());
                }
            }
            Ok(projects)
        })
    }

    fn stat<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<u64>> {
        Box::pin(async move {
            let data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            Ok(data.get(key).map(|transcript| transcript.mtime))
        })
    }

    fn list_subkeys<'a>(&'a self, main: &'a SessionKey) -> StoreFuture<'a, Vec<String>> {
        Box::pin(async move {
            let data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            Ok(data
                .keys()
                .filter(|k| k.project_key == main.project_key && k.session_id == main.session_id)
                .filter_map(|key| key.subpath.clone())
                .collect())
        })
    }

    fn delete<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            data.retain(|k, _| {
                k.project_key != key.project_key
                    || k.session_id != key.session_id
                    || (key.subpath.is_some() && key.subpath != k.subpath)
            });
            Ok(())
        })
    }
}
