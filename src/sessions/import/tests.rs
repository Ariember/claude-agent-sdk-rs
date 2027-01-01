use std::{
    fs, io,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::{
    ClaudeOptions, InMemorySessionStore, SessionQuery, StoreFuture,
    sessions::{SessionMirror, normalize_directory},
};

const ID: &str = "550e8400-e29b-41d4-a716-446655440000";

struct Local {
    _tmp: TempDir,
    cwd: PathBuf,
    file: PathBuf,
    source: SessionStore,
    key: SessionKey,
}

impl Local {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("test-repo");
        fs::create_dir(&cwd).unwrap();
        let source = SessionStore::new(tmp.path());
        let key = SessionKey::new(&cwd, ID).unwrap();
        let project = source.projects_dir().join(&key.project_key);
        fs::create_dir_all(&project).unwrap();
        Self {
            _tmp: tmp,
            cwd,
            file: project.join(format!("{ID}.jsonl")),
            source,
            key,
        }
    }
}

#[derive(Default)]
struct RecordingStore {
    inner: InMemorySessionStore,
    counts: Mutex<Vec<usize>>,
    fail_on: Option<usize>,
    stall: bool,
}

impl ExternalSessionStore for RecordingStore {
    fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let number = {
                let mut counts = self.counts.lock().unwrap();
                counts.push(entries.len());
                counts.len()
            };
            if Some(number) == self.fail_on {
                return Err(Error::Protocol("private adapter details"));
            }
            if self.stall {
                std::future::pending::<()>().await;
            }
            self.inner.append(key, entries).await
        })
    }

    fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
        self.inner.load(key)
    }
}

#[tokio::test]
async fn imports_raw_entries_and_restores_nested_sidecar_with_actual_project_key() {
    let local = Local::new();
    let main = [
        json!({"type":"user","uuid":"u","cwd":normalize_directory(&local.cwd).unwrap(),"message":{"role":"user","content":"main"}}),
        json!({"type":"custom-title","customTitle":"Pinned"}),
        json!({"type":"unknown","uuid":"hidden","isMeta":true}),
        json!({"type":"tag","tag":"release"}),
        json!({"type":"tag","tag":"release"}),
    ];
    let raw = main
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\r\n\r\n");
    fs::write(&local.file, format!("\u{feff}{raw}")).unwrap();
    let nested = local
        .file
        .with_extension("")
        .join("subagents/workflows/run-1");
    fs::create_dir_all(&nested).unwrap();
    let child = json!({
        "type":"user","uuid":"12345678-1234-1234-1234-123456789abc","isSidechain":true,
        "message":{"role":"user","content":"start"}
    });
    fs::write(nested.join("agent-worker.jsonl"), child.to_string()).unwrap();
    let mut sidecar = json!({
        "type":"ignore","parentAgentId":"parent","toolUseId":"tool_one","agentType":"Explore"
    });
    fs::write(nested.join("agent-worker.meta.json"), sidecar.to_string()).unwrap();
    let store = RecordingStore::default();
    let result = local
        .source
        .import_session_to_store(ID, &store, ImportSessionOptions::default().batch_size(2))
        .await
        .unwrap();
    assert_eq!(
        result,
        ImportSessionResult {
            entries: 7,
            batches: 5,
            subagents: 1,
            skipped_sidecars: vec![]
        }
    );
    assert_eq!(*store.counts.lock().unwrap(), [2, 2, 1, 1, 1]);
    assert_eq!(store.load(&local.key).await.unwrap().unwrap(), main);
    let subpath = "subagents/workflows/run-1/agent-worker";
    let key = SessionKey {
        subpath: Some(subpath.into()),
        ..local.key.clone()
    };
    sidecar["type"] = "agent_metadata".into();
    assert_eq!(store.load(&key).await.unwrap().unwrap(), [child, sidecar]);

    let mut opts = ClaudeOptions::builder()
        .cwd(&local.cwd)
        .resume(ID)
        .session_store(Arc::new(store.inner))
        .build();
    let _mirror = SessionMirror::prepare(&mut opts).await.unwrap().unwrap();
    let restored = SessionStore::new(opts.restore_dir.as_ref().unwrap().path());
    let msgs = restored
        .get_subagent_messages(ID, "worker", SessionQuery::default())
        .unwrap();
    assert_eq!(msgs[0].text(), Some("start"));
    assert_eq!(msgs[0].parent_agent_id.as_deref(), Some("parent"));
    assert_eq!(msgs[0].parent_tool_use_id.as_deref(), Some("tool_one"));
}

#[tokio::test]
async fn honors_entry_and_utf8_byte_limits_and_explicit_main_only() {
    let local = Local::new();
    let sub = local.file.with_extension("").join("subagents");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("agent-skip.jsonl"), "invalid").unwrap();
    let wide = json!({"text":"汉".repeat(200_000)});
    let huge = json!({"text":"x".repeat(1 << 20)});
    let small = "{}\n".repeat(501);
    fs::write(&local.file, format!("{small}{wide}\n{wide}\n{huge}\n{{}}")).unwrap();
    let store = RecordingStore::default();
    let result = local
        .source
        .import_session_to_store(
            ID,
            &store,
            ImportSessionOptions::default()
                .directory(&local.cwd)
                .include_subagents(false)
                .batch_size(0),
        )
        .await
        .unwrap();
    assert_eq!(*store.counts.lock().unwrap(), [500, 2, 1, 1, 1]);
    assert_eq!(result.entries, 505);
    assert_eq!(result.subagents, 0);
    assert_eq!(store.load(&local.key).await.unwrap().unwrap().len(), 505);
}

#[tokio::test]
async fn reports_unusable_optional_sidecars_without_losing_transcripts() {
    let local = Local::new();
    fs::write(&local.file, "{}").unwrap();
    let sub = local.file.with_extension("").join("subagents");
    fs::create_dir_all(&sub).unwrap();
    for id in ["a", "b", "c"] {
        fs::write(sub.join(format!("agent-{id}.jsonl")), "{}").unwrap();
    }
    fs::write(sub.join("agent-a.meta.json"), "[").unwrap();
    fs::write(sub.join("agent-b.meta.json"), "null").unwrap();
    let store = InMemorySessionStore::new();
    let result = local
        .source
        .import_session_to_store(ID, &store, ImportSessionOptions::default())
        .await
        .unwrap();
    assert_eq!(
        result.skipped_sidecars,
        ["subagents/agent-a", "subagents/agent-b"]
    );
    assert_eq!(store.list_subkeys(&local.key).await.unwrap().len(), 3);
    assert_eq!(result.entries, 4);
}

#[tokio::test]
async fn replay_after_redacted_append_failure_backfills_only_missing_uuids() {
    let local = Local::new();
    let rows = (0..6)
        .map(|n| json!({"type":"user","uuid":format!("m{n}")}))
        .collect::<Vec<_>>();
    fs::write(
        &local.file,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let store = RecordingStore {
        fail_on: Some(2),
        ..Default::default()
    };
    let options = ImportSessionOptions::default()
        .directory(&local.cwd)
        .batch_size(2);
    assert!(matches!(
        local
            .source
            .import_session_to_store(ID, &store, options.clone())
            .await,
        Err(Error::SessionStore {
            operation: "append"
        })
    ));
    assert_eq!(*store.counts.lock().unwrap(), [2, 2]);
    assert_eq!(store.load(&local.key).await.unwrap().unwrap(), rows[..2]);
    let result = local
        .source
        .import_session_to_store(ID, &store, options)
        .await
        .unwrap();
    assert_eq!(result.entries, 6);
    assert_eq!(store.load(&local.key).await.unwrap().unwrap(), rows);
}

#[tokio::test]
async fn rejects_invalid_ids_missing_transcripts_scope_collisions_and_bad_rows() {
    let local = Local::new();
    let store = InMemorySessionStore::new();
    let options = ImportSessionOptions::default().directory(&local.cwd);
    assert!(matches!(
        local
            .source
            .import_session_to_store("../unsafe", &store, options.clone())
            .await,
        Err(Error::InvalidOption(_))
    ));
    assert!(
        matches!(local.source.import_session_to_store(ID, &store, options.clone()).await, Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound)
    );
    let collision = local.cwd.with_file_name("test_repo");
    assert_eq!(
        SessionKey::project_key(&collision).unwrap(),
        local.key.project_key
    );
    fs::write(
        &local.file,
        json!({"cwd": normalize_directory(&collision).unwrap()}).to_string(),
    )
    .unwrap();
    assert!(
        matches!(local.source.import_session_to_store(ID, &store, options.clone()).await, Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound)
    );
    fs::write(&local.file, "{}\n{invalid").unwrap();
    assert!(matches!(
        local
            .source
            .import_session_to_store(ID, &store, options)
            .await,
        Err(Error::Json { line: 2, .. })
    ));
    assert!(store.load(&local.key).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn append_timeout_does_not_retry_an_in_flight_batch() {
    let local = Local::new();
    fs::write(&local.file, "{}\n".repeat(12)).unwrap();
    let store = RecordingStore {
        stall: true,
        ..Default::default()
    };
    let options = ImportSessionOptions::default()
        .batch_size(1)
        .timeout(Duration::from_secs(1));
    assert!(matches!(
        local
            .source
            .import_session_to_store(ID, &store, options)
            .await,
        Err(Error::Timeout {
            operation: "append",
            ..
        })
    ));
    assert_eq!(*store.counts.lock().unwrap(), [1]);
}
