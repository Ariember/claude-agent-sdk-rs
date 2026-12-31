//! External append-only session persistence and restoration.

use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{normalize_directory, parse_strict_uuid, sanitize_path_str};
use crate::{Error, Result};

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

    /// Required only for continue_conversation or explicit listings.
    fn list_sessions<'a>(&'a self, _project: &'a str) -> StoreFuture<'a, Vec<StoredSession>> {
        Box::pin(async {
            Err(Error::InvalidOption(
                "external store does not support listing",
            ))
        })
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

#[derive(Default)]
struct Transcript {
    entries: Vec<Value>,
    ids: HashSet<String>,
    mtime: u64,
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
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| Error::Protocol("storage clock predates Unix epoch"))?;
            let mut data = self.data.lock().map_err(|_| Error::TaskFailed)?;
            let transcript = data.entry(key.clone()).or_default();
            for entry in entries {
                if let Some(id) = entry["uuid"].as_str()
                    && !transcript.ids.insert(id.to_owned())
                {
                    continue;
                }
                transcript.entries.push(entry.clone());
            }
            transcript.mtime = now.as_millis() as u64;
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
