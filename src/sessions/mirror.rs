//! Route CLI transcript_mirror frames, restoring only into private temporary files.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::{self, File},
    io::{self, BufWriter, Write},
    panic::AssertUnwindSafe,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    ExternalSessionStore, SessionAppendBatch, SessionKey, external::call_store,
    normalize_directory, parse_strict_uuid, parse_subagent_subpath, paths_match, session_not_found,
    strip_windows_verbatim_prefix, transcript,
};
use crate::{ClaudeOptions, Error, Message, Result, SystemMessage};

const MAX_QUEUED_BATCHES: usize = 64;
pub(super) const DEFAULT_MAX_PENDING_ENTRIES: usize = 500;
pub(super) const DEFAULT_MAX_PENDING_BYTES: usize = 1 << 20;
const DEFAULT_RETRY_MAX_ATTEMPTS: usize = 3;
const DEFAULT_RETRY_BACKOFF: [Duration; 2] =
    [Duration::from_millis(200), Duration::from_millis(800)];

type MirrorErrorCallback = Arc<dyn Fn(SessionMirrorError) + Send + Sync>;

/// Failure policy for live `transcript_mirror` writes to an [`ExternalSessionStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionMirrorMode {
    /// Fail the session on the first mirror write error or timeout.
    Strict,
    /// Retry non-timeout failures per key, including entries without UUIDs.
    /// Report exhausted writes via [`SessionMirrorError`] and continue the session.
    #[default]
    BestEffort,
}

/// Controls when `transcript_mirror` frames are flushed to an [`ExternalSessionStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionMirrorFlushMode {
    /// Start writing as soon as a frame arrives and coalesce frames queued while
    /// a write is in flight.
    Eager,
    /// Buffer frames until a turn result, idle state, EOF, or the pending entry/byte
    /// thresholds are exceeded.
    #[default]
    Batched,
}

/// Redacted diagnostic event emitted when a `transcript_mirror` write fails.
#[derive(Clone, Debug)]
pub struct SessionMirrorError {
    /// Store operation that failed (`"append"` or `"append_batch"`).
    pub operation: &'static str,
    /// Logical transcript keys affected by the failed batch.
    pub keys: Vec<SessionKey>,
    /// Number of transcript entries in the failed batch.
    pub dropped_entries: usize,
    /// Total write attempts performed before giving up.
    pub attempts: usize,
    /// Whether every entry had a non-empty `uuid` for adapter-side deduplication.
    pub idempotent: bool,
    /// Whether the failure was a timeout (timeouts are never retried).
    pub timed_out: bool,
    /// Redacted SDK error describing the failure.
    pub error: Error,
}

impl SessionMirrorError {
    pub(crate) fn into_system_messages(self) -> Vec<Message> {
        let error = self.error.to_string();
        let operation = self.operation;
        let attempts = self.attempts;
        let dropped_entries = self.dropped_entries;
        let idempotent = self.idempotent;
        let timed_out = self.timed_out;
        self.keys
            .into_iter()
            .map(|key| {
                let session_id = Some(key.session_id.clone());
                let mut extra = Map::new();
                extra.insert("uuid".into(), Value::String(Uuid::new_v4().to_string()));
                extra.insert("error".into(), Value::String(error.clone()));
                extra.insert("key".into(), serde_json::json!(key));
                extra.insert("operation".into(), Value::String(operation.to_owned()));
                extra.insert("attempts".into(), Value::from(attempts));
                extra.insert("dropped_entries".into(), Value::from(dropped_entries));
                extra.insert("idempotent".into(), Value::Bool(idempotent));
                extra.insert("timed_out".into(), Value::Bool(timed_out));
                Message::System(SystemMessage {
                    subtype: "mirror_error".into(),
                    session_id,
                    extra,
                })
            })
            .collect()
    }
}

/// Configuration for live transcript mirroring and external resume materialization.
#[derive(Clone)]
pub struct SessionMirrorOptions {
    pub(crate) mode: SessionMirrorMode,
    pub(crate) flush_mode: SessionMirrorFlushMode,
    pub(crate) load_timeout: Option<Duration>,
    pub(crate) write_timeout: Option<Duration>,
    pub(crate) max_pending_entries: usize,
    pub(crate) max_pending_bytes: usize,
    pub(crate) retry_max_attempts: usize,
    pub(crate) retry_backoff: Vec<Duration>,
    pub(crate) on_error: Option<MirrorErrorCallback>,
}

impl Default for SessionMirrorOptions {
    fn default() -> Self {
        Self {
            mode: SessionMirrorMode::default(),
            flush_mode: SessionMirrorFlushMode::default(),
            load_timeout: None,
            write_timeout: None,
            max_pending_entries: DEFAULT_MAX_PENDING_ENTRIES,
            max_pending_bytes: DEFAULT_MAX_PENDING_BYTES,
            retry_max_attempts: DEFAULT_RETRY_MAX_ATTEMPTS,
            retry_backoff: DEFAULT_RETRY_BACKOFF.to_vec(),
            on_error: None,
        }
    }
}

impl fmt::Debug for SessionMirrorOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionMirrorOptions")
            .field("mode", &self.mode)
            .field("flush_mode", &self.flush_mode)
            .field("load_timeout", &self.load_timeout)
            .field("write_timeout", &self.write_timeout)
            .field("max_pending_entries", &self.max_pending_entries)
            .field("max_pending_bytes", &self.max_pending_bytes)
            .field("retry_max_attempts", &self.retry_max_attempts)
            .field("retry_backoff", &self.retry_backoff)
            .field("has_on_error", &self.on_error.is_some())
            .finish()
    }
}

impl SessionMirrorOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Choose best-effort mirroring (default) or strict fail-closed mirroring.
    pub fn mode(mut self, mode: SessionMirrorMode) -> Self {
        self.mode = mode;
        self
    }

    /// Choose batched (default) or eager mirror flushing.
    pub fn flush_mode(mut self, mode: SessionMirrorFlushMode) -> Self {
        self.flush_mode = mode;
        self
    }

    /// Bound each external store call (`list_sessions`, `load`, `list_subkeys`)
    /// during resume materialization independently of `request_timeout`.
    pub fn load_timeout(mut self, timeout: Duration) -> Self {
        self.load_timeout = Some(timeout);
        self
    }

    /// Bound each mirror `append` / `append_batch` attempt independently of
    /// `request_timeout` and `load_timeout`.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    /// Pending entry threshold that triggers an early background flush in
    /// [`SessionMirrorFlushMode::Batched`] mode. Defaults to 500 entries.
    pub fn max_pending_entries(mut self, entries: usize) -> Self {
        self.max_pending_entries = entries;
        self
    }

    /// Pending JSON byte threshold that triggers an early background flush in
    /// [`SessionMirrorFlushMode::Batched`] mode. Defaults to 1 MiB.
    pub fn max_pending_bytes(mut self, bytes: usize) -> Self {
        self.max_pending_bytes = bytes;
        self
    }

    /// Maximum attempts per key for non-timeout failures in
    /// [`SessionMirrorMode::BestEffort`] mode. Defaults to 3.
    pub fn retry_max_attempts(mut self, attempts: usize) -> Self {
        self.retry_max_attempts = attempts;
        self
    }

    /// Delay schedule between retries for non-timeout failures in
    /// [`SessionMirrorMode::BestEffort`] mode. Defaults to 200ms then 800ms.
    pub fn retry_backoff(mut self, backoff: impl IntoIterator<Item = Duration>) -> Self {
        self.retry_backoff = backoff.into_iter().collect();
        self
    }

    /// Register a callback invoked with redacted metadata whenever a mirror
    /// write fails. Panics inside the callback are caught and ignored.
    pub fn on_error(
        mut self,
        callback: impl Fn(SessionMirrorError) + Send + Sync + 'static,
    ) -> Self {
        self.on_error = Some(Arc::new(callback));
        self
    }

    pub(crate) fn validate(&self) -> Result<()> {
        for duration in self.load_timeout.into_iter().chain(self.write_timeout) {
            if duration.is_zero() || Instant::now().checked_add(duration).is_none() {
                return Err(Error::InvalidOption("invalid session store timeout"));
            }
        }
        if self.max_pending_entries == 0 || self.max_pending_bytes == 0 {
            return Err(Error::InvalidOption(
                "session mirror batch thresholds must be positive",
            ));
        }
        if self.retry_max_attempts == 0 {
            return Err(Error::InvalidOption(
                "session mirror retry_max_attempts must be positive",
            ));
        }
        if self
            .retry_backoff
            .iter()
            .any(|duration| Instant::now().checked_add(*duration).is_none())
        {
            return Err(Error::InvalidOption("invalid session mirror retry backoff"));
        }
        Ok(())
    }
}

/// One write in flight at a time, coalescing queued frames into a batch when
/// the backend is busy or buffering in batched mode. Polling the same future
/// after a select! cancellation preserves the write, retry state, and deadline.
/// A result or EOF acts as a barrier, so callers can resume as soon as they see
/// the result.
pub(crate) struct SessionMirror {
    store: Arc<dyn ExternalSessionStore>,
    project_dir: PathBuf,
    project_key: String,
    write_timeout: Duration,
    config: SessionMirrorOptions,
    pending: Option<BoxFuture<'static, Vec<SessionMirrorError>>>,
    queued: Vec<SessionAppendBatch>,
    queued_frames: usize,
    queued_entries: usize,
    queued_bytes: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Batch {
    file_path: PathBuf,
    entries: Vec<Value>,
}

impl SessionMirror {
    pub async fn prepare(options: &mut ClaudeOptions) -> Result<Option<Self>> {
        let Some(store) = options.session_store.clone() else {
            return Ok(None);
        };
        let cwd = options.cwd.as_deref().unwrap_or(Path::new("."));
        let normalized_cwd = normalize_directory(cwd)?;
        let project_key = SessionKey::project_key(cwd)?;
        let config = options.session_mirror.clone();
        let load_timeout = config.load_timeout.unwrap_or(options.request_timeout);
        let write_timeout = config.write_timeout.unwrap_or(options.request_timeout);

        let resolved = if options.continue_conversation {
            options.continue_conversation = false;
            resolve_continue_candidate(store.as_ref(), &project_key, &normalized_cwd, load_timeout)
                .await?
        } else if let Some(id) = &options.resume {
            let key = SessionKey::new(cwd, id)?;
            let main = call_store("load", Some(load_timeout), async { store.load(&key).await })
                .await?
                .filter(|rows| !rows.is_empty())
                .ok_or_else(session_not_found)?;
            Some((key, main))
        } else {
            None
        };

        let config_dir = if let Some((key, main)) = resolved {
            let temp = Arc::new(tempfile::tempdir()?);
            let project = temp.path().join("projects").join(&project_key);
            let root = project.join(&key.session_id);
            let mut restored = vec![(root.with_extension("jsonl"), RestoredContent::Jsonl(main))];
            let subkeys = call_store("list_subkeys", Some(load_timeout), async {
                store.list_subkeys(&key).await
            })
            .await?;
            for subpath in subkeys {
                let parsed = parse_subagent_subpath(&subpath)?;
                let mut dir = root.join("subagents");
                for seg in &parsed.dir_segments {
                    dir.push(seg);
                }
                let stem = format!("agent-{}", parsed.agent_id);
                let subkey = SessionKey {
                    subpath: Some(subpath),
                    ..key.clone()
                };
                let entries = call_store("load", Some(load_timeout), async {
                    store.load(&subkey).await
                })
                .await?
                .ok_or_else(session_not_found)?;
                let (metadata, transcript_rows) = transcript::split_agent_metadata(entries)?;
                if !transcript_rows.is_empty() || metadata.is_none() {
                    restored.push((
                        dir.join(format!("{stem}.jsonl")),
                        RestoredContent::Jsonl(transcript_rows),
                    ));
                }
                if let Some(mut meta) = metadata {
                    transcript::parse_subagent_parent(&meta)?;
                    if let Some(obj) = meta.as_object_mut() {
                        obj.remove("type");
                    }
                    restored.push((
                        dir.join(format!("{stem}.meta.json")),
                        RestoredContent::Sidecar(meta),
                    ));
                }
            }
            let temp = tokio::task::spawn_blocking(move || {
                fs::create_dir_all(&project)?;
                let canonical_project = fs::canonicalize(&project)?;
                for (path, content) in restored {
                    write_restored_file(&canonical_project, &path, content)?;
                }
                Ok::<_, Error>(temp)
            })
            .await
            .map_err(|_| Error::TaskFailed)??;
            let path = temp.path().to_owned();
            options.resume = Some(key.session_id);
            options.restore_dir = Some(temp);
            options.set_env(
                "CLAUDE_CONFIG_DIR".into(),
                Some(path.clone().into_os_string()),
            );
            path
        } else {
            options.resume = None;
            let root = config_directory(options)?;
            std::path::absolute(cwd.join(root))?
        };
        Ok(Some(Self {
            store,
            project_dir: config_dir.join("projects").join(&project_key),
            project_key,
            write_timeout,
            config,
            pending: None,
            queued: Vec::new(),
            queued_frames: 0,
            queued_entries: 0,
            queued_bytes: 0,
        }))
    }

    pub fn has_background_work(&self) -> bool {
        self.pending.is_some() || (!self.queued.is_empty() && self.should_start_background())
    }

    pub async fn drive_background(&mut self) -> Result<Vec<SessionMirrorError>> {
        if self.pending.is_none() && self.should_start_background() {
            self.start_queued();
        }
        let errors = self.await_pending().await?;
        if self.pending.is_none() && self.should_start_background() {
            self.start_queued();
        }
        Ok(errors)
    }

    pub async fn flush(&mut self) -> Result<Vec<SessionMirrorError>> {
        let mut errors = Vec::new();
        loop {
            errors.extend(self.await_pending().await?);
            if !self.start_queued() {
                return Ok(errors);
            }
        }
    }

    pub async fn enqueue(&mut self, frame: Value) -> Result<Vec<SessionMirrorError>> {
        let Batch { file_path, entries } = serde_json::from_value(frame)
            .map_err(|_| Error::Protocol("malformed transcript mirror frame"))?;
        let key = self.parse_key(&file_path)?;
        if !entries.iter().all(Value::is_object) {
            return Err(Error::Protocol("invalid transcript mirror entries"));
        }
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let entry_bytes = json_bytes(&entries)?;
        let mut errors = Vec::new();
        if self.needs_backpressure(entries.len(), entry_bytes) {
            errors.extend(self.flush().await?);
        }
        // Count frames even when a slow backend receives only one key.
        self.queued_frames += 1;
        self.queued_entries += entries.len();
        self.queued_bytes = self.queued_bytes.saturating_add(entry_bytes);
        self.queued.push(SessionAppendBatch { key, entries });
        if self.pending.is_none() && self.should_start_background() {
            self.start_queued();
        }
        Ok(errors)
    }

    fn should_start_background(&self) -> bool {
        match self.config.flush_mode {
            SessionMirrorFlushMode::Eager => true,
            SessionMirrorFlushMode::Batched => self.exceeds_batch_thresholds(),
        }
    }

    fn exceeds_batch_thresholds(&self) -> bool {
        self.queued_entries > self.config.max_pending_entries
            || self.queued_bytes > self.config.max_pending_bytes
    }

    fn needs_backpressure(&self, next_entries: usize, next_bytes: usize) -> bool {
        if self.queued_frames >= MAX_QUEUED_BATCHES {
            return true;
        }
        self.config.flush_mode == SessionMirrorFlushMode::Batched
            && self.pending.is_some()
            && (self.queued_entries.saturating_add(next_entries)
                > self.config.max_pending_entries.saturating_mul(2)
                || self.queued_bytes.saturating_add(next_bytes)
                    > self.config.max_pending_bytes.saturating_mul(2))
    }

    fn clear_queued(&mut self) {
        self.queued.clear();
        self.queued_frames = 0;
        self.queued_entries = 0;
        self.queued_bytes = 0;
    }

    async fn await_pending(&mut self) -> Result<Vec<SessionMirrorError>> {
        let Some(pending) = &mut self.pending else {
            return Ok(Vec::new());
        };
        let errors = pending.await;
        self.pending = None;
        if let Some(callback) = &self.config.on_error {
            for event in &errors {
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| callback(event.clone())));
            }
        }
        if self.config.mode == SessionMirrorMode::Strict
            && let Some(event) = errors.first()
        {
            self.clear_queued();
            return Err(event.error.clone());
        }
        Ok(errors)
    }

    fn start_queued(&mut self) -> bool {
        if self.queued.is_empty() {
            return false;
        }
        let batches = coalesce_batches(std::mem::take(&mut self.queued));
        self.queued_frames = 0;
        self.queued_entries = 0;
        self.queued_bytes = 0;
        if batches.is_empty() {
            return false;
        }

        let store = self.store.clone();
        let timeout = self.write_timeout;
        // A sequential append_batch may already have committed earlier keys.
        // Retry each key independently so those writes are never replayed and
        // one failed key does not prevent another transcript from being saved.
        let (chunk_size, max_attempts) = match self.config.mode {
            SessionMirrorMode::Strict => (batches.len(), 1),
            SessionMirrorMode::BestEffort => (1, self.config.retry_max_attempts),
        };
        let backoff = self.config.retry_backoff.clone();
        self.pending = Some(Box::pin(async move {
            let mut errors = Vec::new();
            for chunk in batches.chunks(chunk_size) {
                if let Err(event) =
                    append_with_retry(store.as_ref(), chunk, timeout, max_attempts, &backoff).await
                {
                    errors.push(event);
                }
            }
            errors
        }));
        true
    }

    fn parse_key(&self, path: &Path) -> Result<SessionKey> {
        let invalid = || Error::Protocol("invalid transcript mirror path");
        if !path.is_absolute()
            || path.extension().is_none_or(|e| e != "jsonl")
            || path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(invalid());
        }
        let rel = strip_project_prefix(path, &self.project_dir)?.ok_or(Error::Protocol(
            "transcript mirror path is outside the selected project",
        ))?;
        let (id, subpath) = match rel.as_slice() {
            [file] => {
                let stem = file.strip_suffix(".jsonl").ok_or_else(invalid)?;
                (stem, None)
            }
            [session_id, second, ..] if rel.len() >= 3 && second == "subagents" => {
                let last = rel.last().ok_or_else(invalid)?;
                let stem = last.strip_suffix(".jsonl").ok_or_else(invalid)?;
                let mut parts = Vec::with_capacity(rel.len() - 1);
                for seg in &rel[1..rel.len() - 1] {
                    parts.push(seg.as_str());
                }
                parts.push(stem);
                let subpath = parts.join("/");
                parse_subagent_subpath(&subpath).map_err(|_| invalid())?;
                (session_id.as_str(), Some(subpath))
            }
            _ => return Err(invalid()),
        };
        Ok(SessionKey {
            project_key: self.project_key.clone(),
            session_id: parse_strict_uuid(id).map_err(|_| invalid())?.to_string(),
            subpath,
        })
    }
}

async fn resolve_continue_candidate(
    store: &dyn ExternalSessionStore,
    project_key: &str,
    normalized_cwd: &str,
    load_timeout: Duration,
) -> Result<Option<(SessionKey, Vec<Value>)>> {
    let mut sessions = call_store("list_sessions", Some(load_timeout), async {
        store.list_sessions(project_key).await
    })
    .await?;
    // Walk newest-first, skipping invalid IDs, missing/empty transcripts,
    // sidechain-only transcripts, and sanitized-project cwd mismatches.
    // Real backend errors and timeouts propagate immediately rather than
    // silently falling back to an older session.
    sessions.sort_by(|a, b| {
        b.mtime
            .cmp(&a.mtime)
            .then_with(|| b.session_id.cmp(&a.session_id))
    });
    let mut seen = HashSet::with_capacity(sessions.len());
    for candidate in sessions {
        let Ok(uuid) = parse_strict_uuid(&candidate.session_id) else {
            continue;
        };
        let canonical = uuid.to_string();
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let key = SessionKey {
            project_key: project_key.to_owned(),
            session_id: canonical,
            subpath: None,
        };
        let Some(rows) = call_store("load", Some(load_timeout), async { store.load(&key).await })
            .await?
            .filter(|rows| !rows.is_empty())
        else {
            continue;
        };
        if !rows.iter().all(Value::is_object) {
            return Err(Error::Protocol("invalid stored transcript entry"));
        }
        if is_sidechain_only(&rows) {
            continue;
        }
        if let Some(entry_cwd) = first_recorded_cwd(&rows)
            && !paths_match(entry_cwd, normalized_cwd)
        {
            continue;
        }
        return Ok(Some((key, rows)));
    }
    Ok(None)
}

fn is_sidechain_only(entries: &[Value]) -> bool {
    if entries
        .first()
        .is_some_and(|row| row["isSidechain"] == true)
    {
        return true;
    }
    let mut saw_conversation = false;
    for row in entries {
        if matches!(row["type"].as_str(), Some("user" | "assistant")) {
            saw_conversation = true;
            if row["isSidechain"] != true {
                return false;
            }
        }
    }
    saw_conversation
}

fn first_recorded_cwd(entries: &[Value]) -> Option<&str> {
    entries.iter().find_map(|row| {
        row["cwd"]
            .as_str()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
    })
}

fn coalesce_batches(queued: Vec<SessionAppendBatch>) -> Vec<SessionAppendBatch> {
    let mut coalesced: Vec<SessionAppendBatch> = Vec::with_capacity(queued.len());
    let mut index_by_key: HashMap<SessionKey, usize> = HashMap::with_capacity(queued.len());
    for batch in queued {
        if batch.entries.is_empty() {
            continue;
        }
        if let Some(&idx) = index_by_key.get(&batch.key) {
            coalesced[idx].entries.extend(batch.entries);
        } else {
            let idx = coalesced.len();
            index_by_key.insert(batch.key.clone(), idx);
            coalesced.push(batch);
        }
    }
    coalesced
}

fn is_idempotent_entry(entry: &Value) -> bool {
    entry
        .get("uuid")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty())
}

fn is_idempotent_batches(batches: &[SessionAppendBatch]) -> bool {
    batches
        .iter()
        .all(|batch| batch.entries.iter().all(is_idempotent_entry))
}

async fn append_with_retry(
    store: &dyn ExternalSessionStore,
    batches: &[SessionAppendBatch],
    timeout: Duration,
    max_attempts: usize,
    backoff: &[Duration],
) -> std::result::Result<(), SessionMirrorError> {
    let operation = if batches.len() == 1 {
        "append"
    } else {
        "append_batch"
    };
    for attempt in 1..=max_attempts {
        if attempt > 1
            && let Some(&delay) = backoff.get(attempt - 2).or_else(|| backoff.last())
            && !delay.is_zero()
        {
            tokio::time::sleep(delay).await;
        }
        let mut io_timed_out = false;
        let write = async {
            let result = match batches {
                [batch] => store.append(&batch.key, &batch.entries).await,
                _ => store.append_batch(batches).await,
            };
            // call_store redacts backend I/O errors, including their kind.
            io_timed_out =
                matches!(&result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut);
            result
        };
        match call_store(operation, Some(timeout), write).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                let timed_out = io_timed_out || matches!(error, Error::Timeout { .. });
                // Never retry timeouts: the in-flight call may still commit in the backend.
                if timed_out || attempt == max_attempts {
                    return Err(SessionMirrorError {
                        operation,
                        keys: batches.iter().map(|b| b.key.clone()).collect(),
                        dropped_entries: batches.iter().map(|b| b.entries.len()).sum(),
                        idempotent: is_idempotent_batches(batches),
                        error,
                        attempts: attempt,
                        timed_out,
                    });
                }
            }
        }
    }
    unreachable!("retry loop always returns on the final attempt")
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_bytes(entries: &[Value]) -> Result<usize> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, entries)?;
    Ok(counter.0)
}

fn config_directory(options: &ClaudeOptions) -> Result<PathBuf> {
    if let Some(root) = options
        .child_env("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
    {
        return Ok(PathBuf::from(root));
    }
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = options
        .child_env(home)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            if options.inherit_env {
                std::env::home_dir()
            } else {
                None
            }
        })
        .ok_or(Error::InvalidOption(
            "set CLAUDE_CONFIG_DIR for session mirroring",
        ))?;
    Ok(home.join(".claude"))
}

enum RestoredContent {
    Jsonl(Vec<Value>),
    Sidecar(Value),
}

fn strip_project_prefix(path: &Path, project_dir: &Path) -> Result<Option<Vec<String>>> {
    let invalid = || Error::Protocol("invalid transcript mirror path");
    let raw_path = path.to_str().ok_or_else(invalid)?;
    let raw_project = project_dir.to_str().ok_or_else(invalid)?;
    let norm_path = PathBuf::from(strip_windows_verbatim_prefix(raw_path));
    let norm_project = PathBuf::from(strip_windows_verbatim_prefix(raw_project));

    let path_comps: Vec<Component<'_>> = norm_path.components().collect();
    let proj_comps: Vec<Component<'_>> = norm_project.components().collect();
    if path_comps.len() <= proj_comps.len() {
        return Ok(None);
    }
    let prefix: PathBuf = path_comps[..proj_comps.len()].iter().collect();
    let prefix_str = prefix.to_str().ok_or_else(invalid)?;
    let project_str = norm_project.to_str().ok_or_else(invalid)?;
    if !paths_match(prefix_str, project_str) {
        return Ok(None);
    }
    let mut rel = Vec::with_capacity(path_comps.len() - proj_comps.len());
    for comp in &path_comps[proj_comps.len()..] {
        match comp {
            Component::Normal(seg) => rel.push(seg.to_str().ok_or_else(invalid)?.to_owned()),
            _ => return Err(invalid()),
        }
    }
    Ok(Some(rel))
}

fn write_restored_file(
    canonical_project: &Path,
    path: &Path,
    content: RestoredContent,
) -> Result<()> {
    let parent = path
        .parent()
        .ok_or(Error::Protocol("missing transcript directory"))?;
    fs::create_dir_all(parent)?;
    let canonical_parent = fs::canonicalize(parent)?;
    if !canonical_parent.starts_with(canonical_project) {
        return Err(Error::Protocol("invalid stored subagent path"));
    }
    let mut file = BufWriter::new(File::create_new(path)?);
    match content {
        RestoredContent::Jsonl(entries) => {
            for row in entries {
                if !row.is_object() {
                    return Err(Error::Protocol("invalid stored transcript entry"));
                }
                serde_json::to_writer(&mut file, &row)?;
                file.write_all(b"\n")?;
            }
        }
        RestoredContent::Sidecar(meta) => {
            serde_json::to_writer(&mut file, &meta)?;
        }
    }
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use serde_json::json;

    use super::*;
    use crate::{InMemorySessionStore, StoreFuture, StoredSession};

    const ID_1: &str = "11111111-1111-4111-8111-111111111111";
    const ID_2: &str = "22222222-2222-4222-8222-222222222222";
    const ID_3: &str = "33333333-3333-4333-8333-333333333333";

    #[test]
    fn idempotency_check_requires_non_empty_uuid_on_every_entry() {
        let key = SessionKey {
            project_key: "proj".into(),
            session_id: ID_1.into(),
            subpath: None,
        };
        assert!(is_idempotent_batches(&[SessionAppendBatch::new(
            key.clone(),
            vec![json!({"uuid": "u1"}), json!({"uuid": "u2", "type": "user"})],
        )]));
        assert!(!is_idempotent_batches(&[SessionAppendBatch::new(
            key.clone(),
            vec![json!({"uuid": "u1"}), json!({"type": "tag", "tag": "v1"})],
        )]));
        assert!(!is_idempotent_batches(&[SessionAppendBatch::new(
            key,
            vec![json!({"uuid": "   "})],
        )]));
    }

    #[test]
    fn sidechain_detection_skips_sidechain_only_and_keeps_main_sessions() {
        assert!(is_sidechain_only(&[json!({
            "type": "user",
            "isSidechain": true,
            "message": { "role": "user", "content": "sub" }
        })]));
        assert!(is_sidechain_only(&[
            json!({"type": "tag", "tag": "t1"}),
            json!({"type": "user", "isSidechain": true}),
        ]));
        assert!(!is_sidechain_only(&[
            json!({"type": "user", "message": {"role": "user", "content": "main"}}),
            json!({"type": "assistant", "isSidechain": true}),
        ]));
        assert!(!is_sidechain_only(&[
            json!({"uuid": "a", "message": {"content": "private"}}),
            json!({"type": "tag", "tag": "v1"}),
        ]));
    }

    #[test]
    fn coalesce_batches_preserves_first_seen_key_and_entry_order() {
        let main = SessionKey {
            project_key: "proj".into(),
            session_id: ID_1.into(),
            subpath: None,
        };
        let sub = main.with_subagent("alpha").unwrap();
        let coalesced = coalesce_batches(vec![
            SessionAppendBatch::new(main.clone(), vec![json!({"uuid": "1"})]),
            SessionAppendBatch::new(sub.clone(), vec![json!({"uuid": "s1"})]),
            SessionAppendBatch::new(main.clone(), vec![json!({"uuid": "2"})]),
        ]);
        assert_eq!(coalesced.len(), 2);
        assert_eq!(coalesced[0].key, main);
        assert_eq!(coalesced[0].entries.len(), 2);
        assert_eq!(coalesced[0].entries[0]["uuid"], "1");
        assert_eq!(coalesced[0].entries[1]["uuid"], "2");
        assert_eq!(coalesced[1].key, sub);
    }

    #[test]
    fn mirror_options_validate_bounds() {
        assert!(SessionMirrorOptions::default().validate().is_ok());
        assert!(
            SessionMirrorOptions::new()
                .load_timeout(Duration::ZERO)
                .validate()
                .is_err()
        );
        assert!(
            SessionMirrorOptions::new()
                .write_timeout(Duration::ZERO)
                .validate()
                .is_err()
        );
        assert!(
            SessionMirrorOptions::new()
                .max_pending_entries(0)
                .validate()
                .is_err()
        );
        assert!(
            SessionMirrorOptions::new()
                .max_pending_bytes(0)
                .validate()
                .is_err()
        );
        assert!(
            SessionMirrorOptions::new()
                .retry_max_attempts(0)
                .validate()
                .is_err()
        );
    }

    struct FlakyStore {
        inner: InMemorySessionStore,
        fail_first: AtomicUsize,
        attempts: AtomicUsize,
        stall: bool,
    }

    impl ExternalSessionStore for FlakyStore {
        fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
            Box::pin(async move {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                if self.stall {
                    std::future::pending::<()>().await;
                }
                if self
                    .fail_first
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    return Err(Error::InvalidOption("private transient error"));
                }
                self.inner.append(key, entries).await
            })
        }

        fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
            self.inner.load(key)
        }
    }

    fn make_mirror(
        root: &Path,
        store: Arc<dyn ExternalSessionStore>,
        config: SessionMirrorOptions,
    ) -> (SessionMirror, PathBuf) {
        let project_key = SessionKey::project_key(root).unwrap();
        let project_dir = root.join("projects").join(&project_key);
        let file = project_dir.join(format!("{ID_1}.jsonl"));
        let mirror = SessionMirror {
            store,
            project_dir,
            project_key,
            write_timeout: config.write_timeout.unwrap_or(Duration::from_secs(5)),
            config,
            pending: None,
            queued: Vec::new(),
            queued_frames: 0,
            queued_entries: 0,
            queued_bytes: 0,
        };
        (mirror, file)
    }

    #[tokio::test]
    async fn default_mirroring_retries_with_or_without_uuids_but_never_after_timeout() {
        let dir = tempfile::tempdir().unwrap();
        // Idempotent batch succeeds on the 3rd attempt.
        let store = Arc::new(FlakyStore {
            inner: InMemorySessionStore::new(),
            fail_first: AtomicUsize::new(2),
            attempts: AtomicUsize::new(0),
            stall: false,
        });
        let (mut mirror, file) = make_mirror(
            dir.path(),
            store.clone(),
            SessionMirrorOptions::new().retry_backoff([Duration::ZERO, Duration::ZERO]),
        );
        mirror
            .enqueue(json!({"filePath": file, "entries": [{"uuid": "u1"}, {"uuid": "u2"}]}))
            .await
            .unwrap();
        let errors = mirror.flush().await.unwrap();
        assert!(errors.is_empty());
        assert_eq!(store.attempts.load(Ordering::SeqCst), 3);

        // UUID-less entries are retried, with one diagnostic after exhaustion.
        let non_idem_store = Arc::new(FlakyStore {
            inner: InMemorySessionStore::new(),
            fail_first: AtomicUsize::new(5),
            attempts: AtomicUsize::new(0),
            stall: false,
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let (mut mirror, file) = make_mirror(
            dir.path(),
            non_idem_store.clone(),
            SessionMirrorOptions::new()
                .retry_backoff([Duration::ZERO, Duration::ZERO])
                .on_error(move |err| {
                    seen_cb.lock().unwrap().push(err);
                    panic!("callback panic must be contained");
                }),
        );
        mirror
            .enqueue(json!({"filePath": file, "entries": [{"uuid": "u1"}, {"type": "tag", "tag": "v1"}]}))
            .await
            .unwrap();
        let errors = mirror.flush().await.unwrap();
        assert_eq!(non_idem_store.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].attempts, 3);
        assert!(!errors[0].idempotent);
        assert!(!errors[0].timed_out);
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Timeout must NOT retry even for idempotent batches.
        let stalled_store = Arc::new(FlakyStore {
            inner: InMemorySessionStore::new(),
            fail_first: AtomicUsize::new(0),
            attempts: AtomicUsize::new(0),
            stall: true,
        });
        let (mut mirror, file) = make_mirror(
            dir.path(),
            stalled_store.clone(),
            SessionMirrorOptions::new()
                .write_timeout(Duration::from_millis(40))
                .retry_backoff([Duration::ZERO, Duration::ZERO]),
        );
        mirror
            .enqueue(json!({"filePath": file, "entries": [{"uuid": "u1"}]}))
            .await
            .unwrap();
        let errors = mirror.flush().await.unwrap();
        assert_eq!(stalled_store.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].idempotent);
        assert!(errors[0].timed_out);
    }

    #[tokio::test]
    async fn adapter_timeouts_are_redacted_and_do_not_replay_or_block_other_keys() {
        struct TimeoutStore(InMemorySessionStore);
        impl ExternalSessionStore for TimeoutStore {
            fn append<'a>(
                &'a self,
                key: &'a SessionKey,
                entries: &'a [Value],
            ) -> StoreFuture<'a, ()> {
                Box::pin(async move {
                    match key.agent_id()? {
                        Some("io") => {
                            Err(io::Error::new(io::ErrorKind::TimedOut, "private").into())
                        }
                        Some("sdk") => Err(Error::Timeout {
                            operation: "private",
                            duration: Duration::from_secs(2),
                        }),
                        _ => self.0.append(key, entries).await,
                    }
                })
            }

            fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
                self.0.load(key)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(TimeoutStore(InMemorySessionStore::new()));
        let (mut mirror, file) = make_mirror(
            dir.path(),
            store.clone(),
            SessionMirrorOptions::new().retry_backoff([Duration::ZERO]),
        );
        let agents = file.with_extension("").join("subagents");
        let tag = json!({"type":"tag","tag":"version"});
        for path in [
            file,
            agents.join("agent-io.jsonl"),
            agents.join("agent-sdk.jsonl"),
            agents.join("agent-ok.jsonl"),
        ] {
            mirror
                .enqueue(json!({"filePath":path,"entries":[tag]}))
                .await
                .unwrap();
        }
        let errors = mirror.flush().await.unwrap();
        assert_eq!(errors.len(), 2);
        for event in &errors {
            assert!(event.timed_out);
            assert_eq!(event.attempts, 1);
            assert!(!format!("{event:?}").contains("private"));
        }
        let main = SessionKey::new(dir.path(), ID_1).unwrap();
        for key in [&main, &main.with_subagent("ok").unwrap()] {
            assert_eq!(
                store.load(key).await.unwrap().unwrap(),
                std::slice::from_ref(&tag)
            );
        }
    }

    #[tokio::test]
    async fn strict_mirroring_propagates_the_first_failure_without_retry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FlakyStore {
            inner: InMemorySessionStore::new(),
            fail_first: AtomicUsize::new(1),
            attempts: AtomicUsize::new(0),
            stall: false,
        });
        let (mut mirror, file) = make_mirror(
            dir.path(),
            store.clone(),
            SessionMirrorOptions::new().mode(SessionMirrorMode::Strict),
        );
        mirror
            .enqueue(json!({"filePath": file, "entries": [{"uuid":"u1"}]}))
            .await
            .unwrap();
        assert!(matches!(
            mirror.flush().await,
            Err(Error::SessionStore {
                operation: "append"
            })
        ));
        assert_eq!(store.attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn batched_flush_defers_until_threshold_or_explicit_flush() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FlakyStore {
            inner: InMemorySessionStore::new(),
            fail_first: AtomicUsize::new(0),
            attempts: AtomicUsize::new(0),
            stall: false,
        });
        let (mut mirror, file) = make_mirror(
            dir.path(),
            store.clone(),
            SessionMirrorOptions::new().max_pending_entries(2),
        );
        mirror
            .enqueue(json!({"filePath": file, "entries": [{"uuid": "1"}]}))
            .await
            .unwrap();
        mirror
            .enqueue(json!({"filePath": file, "entries": [{"uuid": "2"}]}))
            .await
            .unwrap();
        assert!(!mirror.has_background_work());
        assert_eq!(store.attempts.load(Ordering::SeqCst), 0);

        // Third entry crosses max_pending_entries=2 and starts background flush.
        mirror
            .enqueue(json!({"filePath": file, "entries": [{"uuid": "3"}]}))
            .await
            .unwrap();
        assert!(mirror.has_background_work());
        assert!(mirror.drive_background().await.unwrap().is_empty());
        assert_eq!(store.attempts.load(Ordering::SeqCst), 1);
        assert!(!mirror.has_background_work());
    }

    struct CandidateStore {
        sessions: Vec<StoredSession>,
        data: HashMap<String, Result<Option<Vec<Value>>>>,
    }

    impl ExternalSessionStore for CandidateStore {
        fn append<'a>(&'a self, _: &'a SessionKey, _: &'a [Value]) -> StoreFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
            let result = self.data.get(&key.session_id).cloned().unwrap_or(Ok(None));
            Box::pin(async move { result })
        }

        fn list_sessions<'a>(&'a self, _: &'a str) -> StoreFuture<'a, Vec<StoredSession>> {
            let sessions = self.sessions.clone();
            Box::pin(async move { Ok(sessions) })
        }
    }

    #[tokio::test]
    async fn continue_candidate_resolution_skips_invalid_and_propagates_backend_errors() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = normalize_directory(dir.path()).unwrap();
        let project_key = SessionKey::project_key(dir.path()).unwrap();

        let store = CandidateStore {
            sessions: vec![
                StoredSession {
                    session_id: "../invalid".into(),
                    mtime: 500,
                },
                StoredSession {
                    session_id: ID_1.into(),
                    mtime: 400,
                },
                StoredSession {
                    session_id: ID_2.into(),
                    mtime: 300,
                },
                StoredSession {
                    session_id: ID_3.into(),
                    mtime: 200,
                },
            ],
            data: HashMap::from([
                (ID_1.into(), Ok(Some(Vec::new()))),
                (
                    ID_2.into(),
                    Ok(Some(vec![json!({"type": "user", "isSidechain": true})])),
                ),
                (
                    ID_3.into(),
                    Ok(Some(vec![json!({"type": "user", "cwd": cwd})])),
                ),
            ]),
        };
        let resolved =
            resolve_continue_candidate(&store, &project_key, &cwd, Duration::from_secs(5))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(resolved.0.session_id, ID_3);

        // Backend error on the newest candidate must NOT fall back to older ID_3.
        let failing_store = CandidateStore {
            sessions: vec![
                StoredSession {
                    session_id: ID_1.into(),
                    mtime: 400,
                },
                StoredSession {
                    session_id: ID_3.into(),
                    mtime: 200,
                },
            ],
            data: HashMap::from([
                (ID_1.into(), Err(Error::InvalidOption("private db failure"))),
                (
                    ID_3.into(),
                    Ok(Some(vec![json!({"type": "user", "cwd": cwd})])),
                ),
            ]),
        };
        let err =
            resolve_continue_candidate(&failing_store, &project_key, &cwd, Duration::from_secs(5))
                .await
                .unwrap_err();
        assert!(matches!(err, Error::SessionStore { operation: "load" }));
        assert!(!format!("{err:?} {err}").contains("private"));
    }
}
