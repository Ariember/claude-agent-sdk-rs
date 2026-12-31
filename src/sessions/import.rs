//! Replay raw local transcripts through the same keys as the live mirror.

use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Lines},
    iter::Enumerate,
    path::PathBuf,
    time::Duration,
};

use serde_json::Value;

use super::{
    ExternalSessionStore, Lookup, SessionKey, SessionStore,
    external::{call_store, validate_session_key},
    mirror::{DEFAULT_MAX_PENDING_BYTES, DEFAULT_MAX_PENDING_ENTRIES},
    open_verified_file, read_subagent_sidecar, session_not_found, symlink_or_invalid_error,
    transcript, walk_subagents,
};
use crate::{Error, Result};

/// Options for [importing a local transcript](SessionStore::import_session_to_store).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportSessionOptions {
    /// Search this working directory and its worktrees. By default search all projects.
    pub directory: Option<PathBuf>,
    /// Include nested subagent transcripts and their metadata. Defaults to true.
    pub include_subagents: bool,
    /// Maximum entries per append. Zero selects the default of 500.
    pub batch_size: usize,
    /// Optional deadline for each store append, independent of local file reads.
    pub timeout: Option<Duration>,
}

impl Default for ImportSessionOptions {
    fn default() -> Self {
        Self {
            directory: None,
            include_subagents: true,
            batch_size: DEFAULT_MAX_PENDING_ENTRIES,
            timeout: None,
        }
    }
}

impl ImportSessionOptions {
    pub fn directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    pub fn include_subagents(mut self, include: bool) -> Self {
        self.include_subagents = include;
        self
    }

    pub fn batch_size(mut self, entries: usize) -> Self {
        self.batch_size = entries;
        self
    }

    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = Some(duration);
        self
    }
}

/// Counts of records submitted to the adapter, before any UUID deduplication.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use = "check skipped_sidecars for subagents with missing metadata"]
pub struct ImportSessionResult {
    /// Includes synthetic `agent_metadata` entries from subagent sidecars.
    pub entries: usize,
    pub batches: usize,
    /// Number of subagent transcripts read.
    pub subagents: usize,
    /// Subagent key subpaths whose optional sidecars contained invalid JSON
    /// or a non-object. Missing sidecars are normal and are not listed here.
    pub skipped_sidecars: Vec<String>,
}

/// Import a session from the [default local store](SessionStore::discover).
/// See [`SessionStore::import_session_to_store`] for batching and replay semantics.
pub async fn import_session_to_store(
    session_id: &str,
    store: &dyn ExternalSessionStore,
    options: ImportSessionOptions,
) -> Result<ImportSessionResult> {
    SessionStore::discover()?
        .import_session_to_store(session_id, store, options)
        .await
}

impl SessionStore {
    /// Import an existing local session or backfill a live mirror gap.
    ///
    /// Stop writers first. Replays all raw JSONL objects in file order, including
    /// metadata and inactive branches. Appends at most 1 MiB of UTF-8 line text
    /// per batch except for a single larger entry, which is sent alone.
    ///
    /// The first read or adapter error stops the import. Earlier writes may
    /// already have committed. As for live mirroring, adapters must deduplicate
    /// by UUID. Replays append UUID-less entries such as tags and titles again.
    pub async fn import_session_to_store(
        &self,
        session_id: &str,
        store: &dyn ExternalSessionStore,
        options: ImportSessionOptions,
    ) -> Result<ImportSessionResult> {
        let source = self.clone();
        let session_id = session_id.to_owned();
        let batch_size = match options.batch_size {
            0 => DEFAULT_MAX_PENDING_ENTRIES,
            n => n,
        };
        let timeout = options.timeout;
        let files = blocking(move || source.import_files(&session_id, options)).await?;
        let mut result = ImportSessionResult::default();
        for file in files {
            let (key, mut reader, sidecar) = blocking(move || file.open()).await?;
            // Release the blocking worker between batches. An adapter may
            // itself need that worker for I/O before this import can progress.
            loop {
                let (next, entries) = blocking(move || reader.read_batch(batch_size)).await?;
                reader = next;
                if entries.is_empty() {
                    break;
                }
                result.append(store, timeout, &key, &entries).await?;
            }
            if let Some(subpath) = key.subpath.as_ref() {
                result.subagents += 1;
                match sidecar {
                    Sidecar::Missing => {}
                    Sidecar::Invalid => result.skipped_sidecars.push(subpath.clone()),
                    Sidecar::Metadata(meta) => result.append(store, timeout, &key, &[meta]).await?,
                }
            }
        }
        Ok(result)
    }

    fn import_files(
        &self,
        session_id: &str,
        options: ImportSessionOptions,
    ) -> Result<Vec<ImportFile>> {
        let file = self
            .resolve_session(
                session_id,
                options.directory.as_deref(),
                true,
                Lookup::Import,
            )?
            .ok_or_else(session_not_found)?;
        let project = file.verify(self)?;
        let main = SessionKey {
            project_key: project
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or(Error::InvalidOption("invalid project key"))?
                .to_owned(),
            session_id: file.id.clone(),
            subpath: None,
        };
        validate_session_key(&main)?;
        let mut files = vec![ImportFile {
            key: main.clone(),
            path: file.path.clone(),
            parent: fs::canonicalize(project)?,
        }];
        if options.include_subagents
            && let Some(dir) = self.subagents_dir(&file)?
        {
            let (agents, linked_dir) = walk_subagents(&dir, None)?;
            if linked_dir {
                return Err(symlink_or_invalid_error());
            }
            for agent in agents {
                let relative = agent
                    .path
                    .strip_prefix(&dir)
                    .map_err(|_| symlink_or_invalid_error())?;
                let mut parts = vec!["subagents"];
                let stem = relative.with_extension("");
                for part in &stem {
                    parts.push(
                        part.to_str()
                            .ok_or(Error::Protocol("invalid subagent path"))?,
                    );
                }
                let key = SessionKey {
                    subpath: Some(parts.join("/")),
                    ..main.clone()
                };
                validate_session_key(&key)?;
                files.push(ImportFile {
                    key,
                    path: agent.path,
                    parent: agent.canonical_parent,
                });
            }
        }
        Ok(files)
    }
}

struct ImportFile {
    key: SessionKey,
    path: PathBuf,
    parent: PathBuf,
}

enum Sidecar {
    Missing,
    Invalid,
    Metadata(Value),
}

impl ImportFile {
    fn open(self) -> Result<(SessionKey, BatchReader, Sidecar)> {
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(symlink_or_invalid_error)?;
        let file = open_verified_file(&self.path, &self.parent, name)?;
        let sidecar = match self.key.agent_id()? {
            None => Sidecar::Missing,
            Some(id) => match read_subagent_sidecar(&self.path, &self.parent, id) {
                Ok(None) => Sidecar::Missing,
                Ok(Some(mut meta)) if meta.is_object() => {
                    transcript::parse_subagent_parent(&meta)?;
                    meta["type"] = "agent_metadata".into();
                    Sidecar::Metadata(meta)
                }
                Ok(Some(_)) | Err(Error::Json { .. }) => Sidecar::Invalid,
                Err(error) => return Err(error),
            },
        };
        let reader = BatchReader {
            lines: BufReader::new(file).lines().enumerate(),
            pending: None,
        };
        Ok((self.key, reader, sidecar))
    }
}

impl ImportSessionResult {
    async fn append(
        &mut self,
        store: &dyn ExternalSessionStore,
        timeout: Option<Duration>,
        key: &SessionKey,
        entries: &[Value],
    ) -> Result<()> {
        call_store("append", timeout, async {
            store.append(key, entries).await
        })
        .await?;
        self.entries += entries.len();
        self.batches += 1;
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::TaskFailed)?
}

struct BatchReader {
    lines: Enumerate<Lines<BufReader<File>>>,
    pending: Option<(Value, usize)>,
}

impl BatchReader {
    fn read_batch(mut self, limit: usize) -> Result<(Self, Vec<Value>)> {
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        if let Some((entry, size)) = self.pending.take() {
            entries.push(entry);
            bytes = size;
        }
        while entries.len() < limit && bytes < DEFAULT_MAX_PENDING_BYTES {
            let Some((index, line)) = self.lines.next() else {
                break;
            };
            let Some((entry, size)) = transcript::parse_entry(&line?, index + 1, false)? else {
                continue;
            };
            if !entry.is_object() {
                return Err(Error::Protocol("invalid session store entry"));
            }
            if !entries.is_empty() && bytes.saturating_add(size) > DEFAULT_MAX_PENDING_BYTES {
                self.pending = Some((entry, size));
                break;
            }
            entries.push(entry);
            bytes += size;
        }
        Ok((self, entries))
    }
}

#[cfg(test)]
mod tests;
