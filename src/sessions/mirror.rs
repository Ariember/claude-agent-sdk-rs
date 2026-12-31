//! Route CLI transcript_mirror frames, restoring only into private temporary files.

use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;

use super::{
    ExternalSessionStore, SessionAppendBatch, SessionKey, agent_filename, external::call_store,
    parse_strict_uuid, paths_match, session_not_found,
};
use crate::{ClaudeOptions, Error, Result};

const MAX_QUEUED_BATCHES: usize = 64;

/// One write in flight at a time, coalescing queued frames into a batch when
/// the backend is busy. Polling the same future after a select! cancellation
/// preserves both the write and its deadline. A result or EOF acts as a
/// barrier, so callers can resume as soon as they see the result.
pub(crate) struct SessionMirror {
    store: Arc<dyn ExternalSessionStore>,
    project_dir: PathBuf,
    project_key: String,
    timeout: Duration,
    pending: Option<BoxFuture<'static, Result<()>>>,
    queued: Vec<SessionAppendBatch>,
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
        let project_key = SessionKey::project_key(cwd)?;
        let timeout = options.request_timeout;
        if options.continue_conversation {
            let sessions = call_store("list_sessions", Some(timeout), async {
                store.list_sessions(&project_key).await
            })
            .await?;
            // An empty external project starts fresh, never a local session.
            options.resume = sessions
                .into_iter()
                .max_by(|a, b| (a.mtime, &a.session_id).cmp(&(b.mtime, &b.session_id)))
                .map(|session| session.session_id);
            options.continue_conversation = false;
        }
        let config_dir = if let Some(id) = &options.resume {
            let key = SessionKey::new(cwd, id)?;
            let temp = Arc::new(tempfile::tempdir()?);
            let project = temp.path().join("projects").join(&project_key);
            let root = project.join(&key.session_id);
            let mut transcripts = Vec::new();
            let main = call_store("load", Some(timeout), async { store.load(&key).await })
                .await?
                .filter(|rows| !rows.is_empty())
                .ok_or_else(session_not_found)?;
            transcripts.push((root.with_extension("jsonl"), main));
            let subkeys = call_store("list_subkeys", Some(timeout), async {
                store.list_subkeys(&key).await
            })
            .await?;
            for subpath in subkeys {
                let agent = agent_filename(&subpath)?;
                let file = root.join("subagents").join(format!("{agent}.jsonl"));
                let subkey = SessionKey {
                    subpath: Some(subpath),
                    ..key.clone()
                };
                let entries =
                    call_store("load", Some(timeout), async { store.load(&subkey).await })
                        .await?
                        .ok_or_else(session_not_found)?;
                transcripts.push((file, entries));
            }
            let temp = tokio::task::spawn_blocking(move || {
                for (path, entries) in transcripts {
                    write_transcript(&path, entries)?;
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
            let root = config_directory(options)?;
            std::path::absolute(cwd.join(root))?
        };
        Ok(Some(Self {
            store,
            project_dir: config_dir.join("projects").join(&project_key),
            project_key,
            timeout,
            pending: None,
            queued: Vec::new(),
        }))
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some() || !self.queued.is_empty()
    }

    pub async fn flush(&mut self) -> Result<()> {
        loop {
            if let Some(pending) = &mut self.pending {
                let result = pending.await;
                self.pending = None;
                if let Err(err) = result {
                    self.queued.clear();
                    return Err(err);
                }
            }
            if !self.start_queued() {
                return Ok(());
            }
        }
    }

    pub async fn enqueue(&mut self, frame: Value) -> Result<()> {
        let Batch { file_path, entries } = serde_json::from_value(frame)
            .map_err(|_| Error::Protocol("malformed transcript mirror frame"))?;
        let key = self.parse_key(&file_path)?;
        if !entries.iter().all(Value::is_object) {
            return Err(Error::Protocol("invalid transcript mirror entries"));
        }
        if self.queued.len() >= MAX_QUEUED_BATCHES {
            self.flush().await?;
        }
        // Count frames even when a slow backend receives only one key.
        self.queued.push(SessionAppendBatch { key, entries });
        if self.pending.is_none() {
            self.start_queued();
        }
        Ok(())
    }

    fn start_queued(&mut self) -> bool {
        if self.queued.is_empty() {
            return false;
        }
        let store = self.store.clone();
        let timeout = self.timeout;
        if self.queued.len() == 1 {
            let batch = self.queued.pop().expect("single queued batch");
            self.pending = Some(Box::pin(async move {
                call_store("append", Some(timeout), async {
                    store.append(&batch.key, &batch.entries).await
                })
                .await
            }));
        } else {
            let batches = std::mem::take(&mut self.queued);
            self.pending = Some(Box::pin(async move {
                call_store("append_batch", Some(timeout), async {
                    store.append_batch(&batches).await
                })
                .await
            }));
        }
        true
    }

    fn parse_key(&self, path: &Path) -> Result<SessionKey> {
        let invalid = || Error::Protocol("invalid transcript mirror path");
        let parent = path.parent().ok_or_else(invalid)?;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?;
        if !path.is_absolute() || path.extension().is_none_or(|e| e != "jsonl") {
            return Err(invalid());
        }
        let (project, id, subpath) = if parent.ends_with("subagents") {
            let session_dir = parent.parent().ok_or_else(invalid)?;
            let id = session_dir
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(invalid)?;
            let subpath = format!("subagents/{stem}");
            agent_filename(&subpath)?;
            (session_dir.parent().ok_or_else(invalid)?, id, Some(subpath))
        } else {
            (parent, stem, None)
        };
        let project = project.to_str().ok_or_else(invalid)?;
        let expected = self.project_dir.to_str().ok_or_else(invalid)?;
        if !paths_match(project, expected) {
            return Err(Error::Protocol(
                "transcript mirror path is outside the selected project",
            ));
        }
        Ok(SessionKey {
            project_key: self.project_key.clone(),
            session_id: parse_strict_uuid(id).map_err(|_| invalid())?.to_string(),
            subpath,
        })
    }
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

fn write_transcript(path: &Path, entries: Vec<Value>) -> Result<()> {
    fs::create_dir_all(
        path.parent()
            .ok_or(Error::Protocol("missing transcript directory"))?,
    )?;
    let mut file = BufWriter::new(File::create_new(path)?);
    for row in entries {
        if !row.is_object() {
            return Err(Error::Protocol("invalid stored transcript entry"));
        }
        serde_json::to_writer(&mut file, &row)?;
        file.write_all(b"\n")?;
    }
    file.flush()?;
    Ok(())
}
