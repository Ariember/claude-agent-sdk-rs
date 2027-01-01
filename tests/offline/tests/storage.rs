use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, Error, ExternalSessionManager,
    ExternalSessionStore, ForkSessionOptions, InMemorySessionStore, Message, SessionAppendBatch,
    SessionKey, SessionMessage, SessionMessageKind, SessionMirrorError, SessionMirrorFlushMode,
    SessionMirrorMode, SessionMirrorOptions, SessionQuery, SessionSummaryEntry, StoreFuture,
    StoredSession, fold_session_summary, query,
};
use futures_util::StreamExt;
use serde_json::{Value, json};

const ID: &str = "deddbaa2-8ea5-48e5-8e20-8dea376112d0";
const ID_2: &str = "22222222-2222-4222-8222-222222222222";
const ID_3: &str = "33333333-3333-4333-8333-333333333333";
const MSG_1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const MSG_2: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2";
const MSG_3: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3";
const MSG_4: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4";
const MSG_5: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa5";
const MSG_6: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa6";

fn fixture(
    root: &Path,
    scenario: &str,
    store: Arc<dyn ExternalSessionStore>,
) -> ClaudeOptionsBuilder {
    ClaudeOptions::builder()
        .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
        .cwd(root)
        .env_remove("MOCK_LOCK")
        .env_remove("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING")
        .env("CLAUDE_CONFIG_DIR", root.join("local"))
        .env("MOCK_EDGE", scenario)
        .env("MOCK_PROJECT", SessionKey::project_key(root).unwrap())
        .env("MOCK_SESSION_ID", ID)
        .env("MOCK_MARKER", root.join("marker"))
        .session_store(store)
        .idle_timeout(Duration::from_secs(5))
}

#[tokio::test]
async fn writes_are_ordered_private_and_complete_before_result_then_restored_in_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Arc::new(InMemorySessionStore::default());
    let key = SessionKey::new(root, ID).unwrap();
    let mut stream = query("test", fixture(root, "mirror", store.clone()).build())
        .await
        .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Message::Result(ref m) if m.session_id == ID));
    let rows = store.load(&key).await.unwrap().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["message"]["content"], "private");
    assert_eq!(rows[1]["tag"], "v1");
    assert_eq!(rows[2]["tag"], "v2");
    assert_eq!(
        store.list_subkeys(&key).await.unwrap(),
        ["subagents/agent-demo"]
    );
    assert!(stream.next().await.is_none());

    for options in [
        fixture(root, "restore", store.clone()).resume(ID),
        fixture(root, "restore", store.clone()).continue_conversation(true),
    ] {
        let client = ClaudeClient::connect(options.build()).await.unwrap();
        client.close().await.unwrap();
        let path = PathBuf::from(std::fs::read_to_string(root.join("marker")).unwrap());
        assert_ne!(path, root.join("local"));
        assert!(!path.exists(), "temporary config remained after close");
    }
    assert!(!root.join("local").exists());
    store.delete(&key).await.unwrap();
    assert!(
        store
            .list_sessions(&key.project_key)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.list_subkeys(&key).await.unwrap().is_empty());
    assert!(store.load(&key).await.unwrap().is_none());
}

struct BrokenStore {
    stalled: bool,
}

impl ExternalSessionStore for BrokenStore {
    fn append<'a>(&'a self, _: &'a SessionKey, _: &'a [Value]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            if self.stalled {
                std::future::pending::<()>().await;
            }
            Err(Error::InvalidOption("private diagnostic"))
        })
    }

    fn load<'a>(&'a self, _: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
        Box::pin(async { Err(Error::InvalidOption("private storage credential")) })
    }
}

#[tokio::test]
async fn query_delivers_mirror_diagnostics_flushed_at_eof_after_result() {
    let dir = tempfile::tempdir().unwrap();
    let options = fixture(
        dir.path(),
        "mirror-at-exit",
        Arc::new(BrokenStore { stalled: false }),
    )
    .session_mirror_options(SessionMirrorOptions::new().retry_backoff([Duration::ZERO]))
    .build();
    let mut stream = query("test", options).await.unwrap();
    assert!(stream.next().await.unwrap().unwrap().is_result());
    let Message::System(event) = stream.next().await.unwrap().unwrap() else {
        panic!("missing final mirror diagnostic");
    };
    assert_eq!(event.subtype, "mirror_error");
    assert_eq!(event.extra["attempts"], 3);
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn strict_mirror_failure_and_timeout_are_reported_instead_of_a_successful_result() {
    let dir = tempfile::tempdir().unwrap();
    for stalled in [false, true] {
        let options = fixture(dir.path(), "mirror", Arc::new(BrokenStore { stalled }))
            .initialize_timeout(Duration::from_secs(5))
            .request_timeout(Duration::from_millis(400));
        let err = ClaudeClient::connect(options.clone().resume(ID).build())
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::SessionStore { operation: "load" }));
        let mut stream = query(
            "test",
            options
                .session_mirror_mode(SessionMirrorMode::Strict)
                .session_mirror_flush_mode(SessionMirrorFlushMode::Eager)
                .build(),
        )
        .await
        .unwrap();
        let err = stream.next().await.unwrap().unwrap_err();
        assert!(!format!("{err:?} {err}").contains("private"));
        if stalled {
            assert!(matches!(
                err,
                Error::Timeout {
                    operation: "append",
                    ..
                }
            ));
        } else {
            assert!(matches!(
                err,
                Error::SessionStore {
                    operation: "append"
                }
            ));
        }
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn unsafe_keys_missing_sessions_and_conflicting_settings_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Arc::new(InMemorySessionStore::new());
    let key = SessionKey::new(root, ID).unwrap();
    let opts = fixture(root, "restore", store.clone()).cli_path(root.join("missing.exe"));
    for invalid in [
        opts.clone().no_session_persistence(true),
        opts.clone().enable_file_checkpointing(true),
        opts.clone()
            .env("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "true"),
        opts.clone().resume("../unsafe"),
    ] {
        assert!(matches!(
            ClaudeClient::connect(invalid.build()).await,
            Err(Error::InvalidOption(_))
        ));
    }
    assert!(
        matches!(ClaudeClient::connect(opts.clone().resume(ID).build()).await,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound)
    );
    store
        .append(&key, &[json!({"uuid":"original"})])
        .await
        .unwrap();
    let bad = SessionKey {
        subpath: Some("subagents/agent-../../escaped".into()),
        ..key.clone()
    };
    store.append(&bad, &[json!({"uuid":"bad"})]).await.unwrap();
    assert!(matches!(
        ClaudeClient::connect(opts.resume(ID).build()).await,
        Err(Error::Protocol(_))
    ));
    assert!(!root.join("marker").exists());

    let mut stream = query(
        "test",
        fixture(root, "wrong-project", store.clone()).build(),
    )
    .await
    .unwrap();
    assert!(matches!(stream.next().await, Some(Err(Error::Protocol(_)))));
    assert_eq!(store.load(&key).await.unwrap().unwrap().len(), 1);
}

struct BatchTrackingStore {
    inner: InMemorySessionStore,
    append_calls: AtomicUsize,
    batch_calls: AtomicUsize,
    max_batch_len: AtomicUsize,
}

impl BatchTrackingStore {
    fn new() -> Self {
        Self {
            inner: InMemorySessionStore::new(),
            append_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            max_batch_len: AtomicUsize::new(0),
        }
    }
}

impl ExternalSessionStore for BatchTrackingStore {
    fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let n = self.append_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Hold the first write briefly so trailing mirror frames queue up.
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            self.inner.append(key, entries).await
        })
    }

    fn append_batch<'a>(&'a self, batches: &'a [SessionAppendBatch]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            self.max_batch_len
                .fetch_max(batches.len(), Ordering::SeqCst);
            self.inner.append_batch(batches).await
        })
    }

    fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
        self.inner.load(key)
    }

    fn list_sessions<'a>(
        &'a self,
        project: &'a str,
    ) -> StoreFuture<'a, Vec<claude_agent_sdk::StoredSession>> {
        self.inner.list_sessions(project)
    }

    fn list_projects<'a>(&'a self) -> StoreFuture<'a, Vec<String>> {
        self.inner.list_projects()
    }

    fn stat<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<u64>> {
        self.inner.stat(key)
    }

    fn list_subkeys<'a>(&'a self, main: &'a SessionKey) -> StoreFuture<'a, Vec<String>> {
        self.inner.list_subkeys(main)
    }

    fn delete<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, ()> {
        self.inner.delete(key)
    }
}

#[tokio::test]
async fn mirror_coalesces_queued_frames_into_true_append_batch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Arc::new(BatchTrackingStore::new());
    let key = SessionKey::new(root, ID).unwrap();

    let mut stream = query(
        "test",
        fixture(root, "mirror", store.clone())
            .session_mirror_mode(SessionMirrorMode::Strict)
            .session_mirror_flush_mode(SessionMirrorFlushMode::Eager)
            .build(),
    )
    .await
    .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Message::Result(ref m) if m.session_id == ID));
    assert!(stream.next().await.is_none());

    assert_eq!(store.append_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.batch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.max_batch_len.load(Ordering::SeqCst), 2);

    let rows = store.load(&key).await.unwrap().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["message"]["content"], "private");
    assert_eq!(rows[1]["tag"], "v1");
    assert_eq!(rows[2]["tag"], "v2");
    assert_eq!(
        store.list_subkeys(&key).await.unwrap(),
        ["subagents/agent-demo"]
    );
}

fn user_entry(uuid: &str, parent: Option<&str>, session_id: &str, cwd: &Path, text: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "parentUuid": parent,
        "sessionId": session_id,
        "timestamp": "2026-03-15T10:00:00.000Z",
        "cwd": cwd.to_string_lossy(),
        "gitBranch": "main",
        "message": { "role": "user", "content": text }
    })
}

fn assistant_entry(
    uuid: &str,
    parent: Option<&str>,
    session_id: &str,
    cwd: &Path,
    text: &str,
) -> Value {
    json!({
        "type": "assistant",
        "uuid": uuid,
        "parentUuid": parent,
        "sessionId": session_id,
        "timestamp": "2026-03-15T10:00:05.000Z",
        "cwd": cwd.to_string_lossy(),
        "gitBranch": "main",
        "message": { "role": "assistant", "content": [{"type": "text", "text": text}] }
    })
}

#[tokio::test]
async fn external_session_manager_supports_full_lifecycle_subagents_and_fork() {
    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("a-b");
    let repo_collision = dir.path().join("a_b");
    let repo_other = dir.path().join("other");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_collision).unwrap();
    std::fs::create_dir_all(&repo_other).unwrap();
    let repo_a = std::fs::canonicalize(&repo_a).unwrap();
    let repo_collision = std::fs::canonicalize(&repo_collision).unwrap();
    let repo_other = std::fs::canonicalize(&repo_other).unwrap();

    let store = Arc::new(InMemorySessionStore::new());
    let manager = ExternalSessionManager::new(store.clone());

    let key_a = SessionKey::new(&repo_a, ID).unwrap();
    let key_b = SessionKey::new(&repo_other, ID_2).unwrap();
    let key_sidechain = SessionKey::new(&repo_a, ID_3).unwrap();
    let sub_alpha = key_a.with_subagent("alpha").unwrap();
    let sub_beta = key_a.with_subagent("beta").unwrap();

    // True multi-key batch write across sessions and subagents.
    manager
        .append_batch(&[
            SessionAppendBatch::new(
                key_a.clone(),
                vec![
                    user_entry(MSG_1, None, ID, &repo_a, "Turn 1"),
                    json!({
                        "type": "progress",
                        "uuid": MSG_2,
                        "parentUuid": MSG_1,
                        "sessionId": ID,
                    }),
                    assistant_entry(MSG_3, Some(MSG_2), ID, &repo_a, "Answer 1"),
                    user_entry(MSG_4, Some(MSG_3), ID, &repo_a, "Turn 2"),
                    assistant_entry(MSG_5, Some(MSG_4), ID, &repo_a, "Answer 2"),
                    json!({
                        "type": "assistant",
                        "uuid": MSG_6,
                        "parentUuid": MSG_5,
                        "sessionId": ID,
                        "isSidechain": true,
                        "message": { "role": "assistant", "content": [{"type": "text", "text": "sidechain hidden"}] }
                    }),
                ],
            ),
            SessionAppendBatch::new(
                key_sidechain.clone(),
                vec![json!({
                    "type": "user",
                    "uuid": MSG_1,
                    "sessionId": ID_3,
                    "cwd": repo_a.to_string_lossy(),
                    "isSidechain": true,
                    "message": { "role": "user", "content": "sidechain only" }
                })],
            ),
            SessionAppendBatch::new(
                sub_beta.clone(),
                vec![
                    json!({
                        "type": "user",
                        "uuid": MSG_1,
                        "parentUuid": null,
                        "sessionId": ID,
                        "isSidechain": true,
                        "message": { "role": "user", "content": "Subagent beta start" }
                    }),
                    json!({
                        "type": "assistant",
                        "uuid": MSG_2,
                        "parentUuid": MSG_1,
                        "sessionId": ID,
                        "isSidechain": true,
                        "message": { "role": "assistant", "content": [{"type": "text", "text": "Subagent beta done"}] }
                    }),
                ],
            ),
            SessionAppendBatch::new(
                sub_alpha.clone(),
                vec![json!({
                    "type": "user",
                    "uuid": MSG_1,
                    "parentUuid": null,
                    "sessionId": ID,
                    "isSidechain": true,
                    "message": { "role": "user", "content": "Subagent alpha task" }
                })],
            ),
        ])
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(25)).await;
    manager
        .append_batch(&[SessionAppendBatch::new(
            key_b.clone(),
            vec![user_entry(MSG_1, None, ID_2, &repo_other, "Other repo")],
        )])
        .await
        .unwrap();

    // Unscoped listing orders newest first, excludes sidechain-only sessions, and paginates.
    let all = manager
        .list_sessions(SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].session_id, ID_2);
    assert_eq!(all[1].session_id, ID);
    assert_eq!(all[1].first_prompt.as_deref(), Some("Turn 1"));
    assert!(all[1].file_size > 0);

    let paged = manager
        .list_sessions(SessionQuery::default().offset(1).limit(1))
        .await
        .unwrap();
    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].session_id, ID);

    // Scoped listing and lookup distinguish sanitized-name collisions (a-b vs a_b) via cwd.
    let scoped = manager
        .list_sessions(SessionQuery::default().directory(&repo_a))
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].session_id, ID);
    assert!(
        manager
            .list_sessions(SessionQuery::default().directory(&repo_collision))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        manager
            .get_session_info(ID, Some(&repo_collision))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        manager
            .get_session_info(ID_3, Some(&repo_a))
            .await
            .unwrap()
            .is_none()
    );

    // Detail matches listing metadata identically.
    let info = manager
        .get_session_info(ID, Some(&repo_a))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info, scoped[0]);

    // Rename & tag append protocol entries without modifying earlier rows; last value wins.
    manager
        .rename_session(ID, "  External Title  ", Some(&repo_a))
        .await
        .unwrap();
    manager
        .tag_session(ID, Some(" \u{200B}prod\u{FEFF} "), Some(&repo_a))
        .await
        .unwrap();
    let updated = manager
        .get_session_info(ID, Some(&repo_a))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.custom_title.as_deref(), Some("External Title"));
    assert_eq!(updated.summary, "External Title");
    assert_eq!(updated.tag.as_deref(), Some("prod"));

    manager.tag_session(ID, None, Some(&repo_a)).await.unwrap();
    let cleared = manager
        .get_session_info(ID, Some(&repo_a))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.tag, None);
    assert_eq!(cleared.custom_title.as_deref(), Some("External Title"));

    // Main history excludes progress and sidechain entries and supports pagination.
    let msgs = manager
        .get_session_messages(ID, SessionQuery::default().directory(&repo_a))
        .await
        .unwrap();
    assert_eq!(
        msgs.iter()
            .filter_map(SessionMessage::text)
            .collect::<Vec<_>>(),
        ["Turn 1", "Answer 1", "Turn 2", "Answer 2"]
    );
    let paged_msgs = manager
        .get_session_messages(
            ID,
            SessionQuery::default()
                .directory(&repo_a)
                .offset(1)
                .limit(2),
        )
        .await
        .unwrap();
    assert_eq!(
        paged_msgs
            .iter()
            .filter_map(SessionMessage::text)
            .collect::<Vec<_>>(),
        ["Answer 1", "Turn 2"]
    );

    // Subagent listing and independent sidechain history query.
    assert_eq!(
        manager.list_subagents(ID, Some(&repo_a)).await.unwrap(),
        vec!["alpha", "beta"]
    );
    let beta_msgs = manager
        .get_subagent_messages(ID, "beta", SessionQuery::default().directory(&repo_a))
        .await
        .unwrap();
    assert_eq!(beta_msgs.len(), 2);
    assert_eq!(beta_msgs[0].kind, SessionMessageKind::User);
    assert_eq!(beta_msgs[0].text(), Some("Subagent beta start"));
    assert_eq!(beta_msgs[1].kind, SessionMessageKind::Assistant);
    assert_eq!(beta_msgs[1].text(), Some("Subagent beta done"));
    let beta_page = manager
        .get_subagent_messages(
            ID,
            "beta",
            SessionQuery::default()
                .directory(&repo_a)
                .offset(1)
                .limit(1),
        )
        .await
        .unwrap();
    assert_eq!(beta_page.len(), 1);
    assert_eq!(beta_page[0].text(), Some("Subagent beta done"));

    // Fork slices up to cutoff, remaps UUIDs, keeps original intact.
    let orig_len = store.load(&key_a).await.unwrap().unwrap().len();
    let fork = manager
        .fork_session(
            ID,
            ForkSessionOptions::default()
                .directory(&repo_a)
                .up_to_message_id(MSG_3)
                .title("Branch A"),
        )
        .await
        .unwrap();
    assert_ne!(fork.session_id, ID);
    assert_eq!(fork.session_id.len(), 36);
    assert_eq!(store.load(&key_a).await.unwrap().unwrap().len(), orig_len);

    let fork_info = manager
        .get_session_info(&fork.session_id, Some(&repo_a))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fork_info.custom_title.as_deref(), Some("Branch A"));
    let fork_msgs = manager
        .get_session_messages(&fork.session_id, SessionQuery::default().directory(&repo_a))
        .await
        .unwrap();
    assert_eq!(
        fork_msgs
            .iter()
            .filter_map(SessionMessage::text)
            .collect::<Vec<_>>(),
        ["Turn 1", "Answer 1"]
    );
    assert_ne!(fork_msgs[0].uuid, MSG_1);
    assert_eq!(
        fork_msgs[1].parent_uuid.as_deref(),
        Some(fork_msgs[0].uuid.as_str())
    );

    // Unsafe stored subkey blocks list_subagents and delete_session_with_subagents (fail closed).
    let bad_sub = SessionKey {
        subpath: Some("subagents/agent-../../escaped".into()),
        ..key_a.clone()
    };
    store
        .append(&bad_sub, &[json!({"uuid": "bad"})])
        .await
        .unwrap();
    assert!(matches!(
        manager.list_subagents(ID, Some(&repo_a)).await,
        Err(Error::Protocol(_))
    ));
    assert!(matches!(
        manager
            .delete_session_with_subagents(ID, Some(&repo_a))
            .await,
        Err(Error::Protocol(_))
    ));
    assert!(store.load(&key_a).await.unwrap().is_some());
    store.delete(&bad_sub).await.unwrap();

    // Valid delete_session_with_subagents removes subagents and main transcript, leaving fork intact.
    manager
        .delete_session_with_subagents(ID, Some(&repo_a))
        .await
        .unwrap();
    assert!(store.load(&key_a).await.unwrap().is_none());
    assert!(store.list_subkeys(&key_a).await.unwrap().is_empty());
    assert!(
        manager
            .get_session_info(&fork.session_id, Some(&repo_a))
            .await
            .unwrap()
            .is_some()
    );

    // Delete remaining session via delete_session; second delete reports NotFound.
    manager
        .delete_session(&fork.session_id, Some(&repo_a))
        .await
        .unwrap();
    assert!(matches!(
        manager.delete_session(&fork.session_id, Some(&repo_a)).await,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound
    ));
}

#[tokio::test]
async fn external_session_manager_redacts_errors_enforces_timeout_and_rejects_ambiguity() {
    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("alpha");
    let repo_b = dir.path().join("beta");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();
    let repo_a = std::fs::canonicalize(&repo_a).unwrap();
    let repo_b = std::fs::canonicalize(&repo_b).unwrap();

    // Same UUID in two projects is rejected when directory is omitted.
    let store = Arc::new(InMemorySessionStore::new());
    let manager = ExternalSessionManager::new(store.clone());
    manager
        .append_batch(&[
            SessionAppendBatch::new(
                SessionKey::new(&repo_a, ID).unwrap(),
                vec![user_entry(MSG_1, None, ID, &repo_a, "Alpha")],
            ),
            SessionAppendBatch::new(
                SessionKey::new(&repo_b, ID).unwrap(),
                vec![user_entry(MSG_2, None, ID, &repo_b, "Beta")],
            ),
        ])
        .await
        .unwrap();
    assert!(matches!(
        manager.get_session_info(ID, None).await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        manager.rename_session(ID, "Ambiguous", None).await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        manager.delete_session(ID, None).await,
        Err(Error::InvalidOption(_))
    ));

    // Unsafe keys/IDs rejected before touching backend.
    assert!(matches!(
        manager
            .get_subagent_messages(ID, "../escape", SessionQuery::default().directory(&repo_a))
            .await,
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        manager
            .append_batch(&[SessionAppendBatch::new(
                SessionKey {
                    project_key: "../evil".into(),
                    session_id: ID.into(),
                    subpath: None,
                },
                vec![json!({"uuid": MSG_1})],
            )])
            .await,
        Err(Error::InvalidOption(_))
    ));

    // Redaction and timeout on failing/stalling adapters.
    let failing = ExternalSessionManager::new(Arc::new(BrokenStore { stalled: false }));
    let err = failing
        .get_session_info(ID, Some(&repo_a))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SessionStore { operation: "load" }));
    assert!(!format!("{err:?} {err}").contains("private"));

    let stalling = ExternalSessionManager::new(Arc::new(BrokenStore { stalled: true }))
        .with_timeout(Duration::from_millis(50));
    let err = stalling
        .append_batch(&[SessionAppendBatch::new(
            SessionKey::new(&repo_a, ID).unwrap(),
            vec![user_entry(MSG_1, None, ID, &repo_a, "Timeout")],
        )])
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        Error::Timeout {
            operation: "append_batch",
            ..
        }
    ));

    // Panicking adapter is caught and redacted without leaking panic text.
    struct PanickingStore;
    impl ExternalSessionStore for PanickingStore {
        fn append<'a>(&'a self, _: &'a SessionKey, _: &'a [Value]) -> StoreFuture<'a, ()> {
            Box::pin(async { panic!("private database password") })
        }

        fn load<'a>(&'a self, _: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
            Box::pin(async { panic!("private database token") })
        }
    }
    let panicking = ExternalSessionManager::new(Arc::new(PanickingStore));
    let err = panicking
        .get_session_info(ID, Some(&repo_a))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SessionStore { operation: "load" }));
    assert!(!format!("{err:?} {err}").contains("private"));
}

#[tokio::test]
async fn shared_python_summaries_use_the_fast_path_and_unknown_titles_load_lazily() {
    struct SharedStore(Vec<SessionSummaryEntry>);

    impl ExternalSessionStore for SharedStore {
        fn append<'a>(&'a self, _: &'a SessionKey, _: &'a [Value]) -> StoreFuture<'a, ()> {
            unreachable!()
        }

        fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
            assert_eq!(key.session_id, MSG_3);
            Box::pin(async {
                Ok(Some(vec![
                    json!({"type":"custom-title","customTitle":"fallback"}),
                ]))
            })
        }

        fn list_sessions<'a>(&'a self, _: &'a str) -> StoreFuture<'a, Vec<StoredSession>> {
            Box::pin(async {
                Ok(self
                    .0
                    .iter()
                    .map(|s| StoredSession {
                        session_id: s.session_id.clone(),
                        mtime: s.mtime,
                    })
                    .collect())
            })
        }

        fn list_session_summaries<'a>(
            &'a self,
            _: &'a str,
        ) -> StoreFuture<'a, Option<Vec<SessionSummaryEntry>>> {
            Box::pin(async { Ok(Some(self.0.clone())) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let summaries = [
        (ID, json!({"ai_title":"generated"})),
        (ID_2, json!({"summary_hint":"summary"})),
        (ID_3, json!({"custom_title":"named"})),
        (MSG_1, json!({"auto_title":"legacy"})),
        (
            MSG_2,
            json!({"custom_title":"","last_prompt":"recent","summary_hint":"older"}),
        ),
        (MSG_3, json!({"other_title":"unrecognized"})),
        (MSG_4, json!({"is_sidechain":true,"ai_title":"hidden"})),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (id, data))| SessionSummaryEntry {
        session_id: id.into(),
        mtime: 100 - i as u64,
        data,
    })
    .collect();
    let manager = ExternalSessionManager::new(Arc::new(SharedStore(summaries)));
    let sessions = manager
        .list_sessions(SessionQuery::default().directory(dir.path()))
        .await
        .unwrap();
    assert_eq!(
        sessions
            .iter()
            .map(|s| s.summary.as_str())
            .collect::<Vec<_>>(),
        [
            "generated",
            "summary",
            "named",
            "legacy",
            "recent",
            "fallback"
        ]
    );
    assert_eq!(sessions[0].custom_title, None);

    let key = SessionKey::new(dir.path(), ID).unwrap();
    let prev = SessionSummaryEntry {
        session_id: ID.into(),
        mtime: 42,
        data: json!({"ai_title":"kept","is_sidechain":false}),
    };
    let folded = fold_session_summary(
        Some(&prev),
        &key,
        &[
            json!({"type":"summary","summary":"hint"}),
            json!({"type":"user","uuid":MSG_1,"message":{"role":"user","content":"first"}}),
        ],
    )
    .unwrap();
    assert_eq!(folded.data["ai_title"], "kept");
    assert_eq!(folded.data["summary_hint"], "hint");
    assert_eq!(folded.data["first_prompt_locked"], true);
}

struct ContinueFixtureStore {
    inner: InMemorySessionStore,
    extra_sessions: Vec<StoredSession>,
    overrides: HashMap<String, claude_agent_sdk::Result<Option<Vec<Value>>>>,
    stall_load: bool,
}

impl ExternalSessionStore for ContinueFixtureStore {
    fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
        self.inner.append(key, entries)
    }

    fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
        Box::pin(async move {
            if self.stall_load {
                std::future::pending::<()>().await;
            }
            if key.subpath.is_none()
                && let Some(result) = self.overrides.get(&key.session_id)
            {
                return result.clone();
            }
            self.inner.load(key).await
        })
    }

    fn list_sessions<'a>(&'a self, project: &'a str) -> StoreFuture<'a, Vec<StoredSession>> {
        Box::pin(async move {
            let mut sessions = self.inner.list_sessions(project).await?;
            sessions.extend(self.extra_sessions.clone());
            Ok(sessions)
        })
    }

    fn list_subkeys<'a>(&'a self, main: &'a SessionKey) -> StoreFuture<'a, Vec<String>> {
        self.inner.list_subkeys(main)
    }
}

#[tokio::test]
async fn continue_conversation_skips_unresumable_candidates_and_preserves_backend_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let valid_store = InMemorySessionStore::new();
    let key = SessionKey::new(root, ID).unwrap();
    valid_store
        .append(
            &key,
            &[
                json!({"uuid": "a", "message": {"content": "private"}}),
                json!({"type": "tag", "tag": "v1"}),
                json!({"type": "tag", "tag": "v2"}),
            ],
        )
        .await
        .unwrap();
    valid_store
        .append(
            &key.with_subagent("demo").unwrap(),
            &[json!({"uuid": "nested"})],
        )
        .await
        .unwrap();

    let other_dir = tempfile::tempdir().unwrap();
    let sidechain_id = "44444444-4444-4444-8444-444444444444";
    let wrong_cwd_id = "55555555-5555-4555-8555-555555555555";
    let store = Arc::new(ContinueFixtureStore {
        inner: valid_store,
        extra_sessions: vec![
            StoredSession {
                session_id: "../not-a-uuid".into(),
                mtime: u64::MAX,
            },
            StoredSession {
                session_id: ID_2.into(),
                mtime: u64::MAX - 1,
            },
            StoredSession {
                session_id: ID_3.into(),
                mtime: u64::MAX - 2,
            },
            StoredSession {
                session_id: sidechain_id.into(),
                mtime: u64::MAX - 3,
            },
            StoredSession {
                session_id: wrong_cwd_id.into(),
                mtime: u64::MAX - 4,
            },
        ],
        overrides: HashMap::from([
            (ID_2.into(), Ok(None)),
            (ID_3.into(), Ok(Some(Vec::new()))),
            (
                sidechain_id.into(),
                Ok(Some(vec![json!({
                    "type": "user",
                    "uuid": MSG_1,
                    "isSidechain": true,
                    "message": { "role": "user", "content": "sidechain" }
                })])),
            ),
            (
                wrong_cwd_id.into(),
                Ok(Some(vec![user_entry(
                    MSG_1,
                    None,
                    wrong_cwd_id,
                    other_dir.path(),
                    "other project",
                )])),
            ),
        ]),
        stall_load: false,
    });

    // Must skip invalid ID, missing, empty, sidechain-only, and cwd-mismatched sessions
    // and materialize the valid older session `ID`.
    let client = ClaudeClient::connect(
        fixture(root, "restore", store)
            .continue_conversation(true)
            .build(),
    )
    .await
    .unwrap();
    client.close().await.unwrap();
    assert!(root.join("marker").exists());

    // When all candidates are unresumable, continue_conversation starts fresh.
    let all_unresumable = Arc::new(ContinueFixtureStore {
        inner: InMemorySessionStore::new(),
        extra_sessions: vec![StoredSession {
            session_id: sidechain_id.into(),
            mtime: 999,
        }],
        overrides: HashMap::from([(
            sidechain_id.into(),
            Ok(Some(vec![json!({"type": "user", "isSidechain": true})])),
        )]),
        stall_load: false,
    });
    let mut stream = query(
        "fresh",
        fixture(root, "mirror", all_unresumable.clone())
            .continue_conversation(true)
            .build(),
    )
    .await
    .unwrap();
    let result = stream.next().await.unwrap().unwrap();
    assert!(matches!(result, Message::Result(ref m) if m.session_id == ID));
    assert!(stream.next().await.is_none());

    // A real backend error on the newest candidate must fail instead of falling back.
    let backend_err_store = Arc::new(ContinueFixtureStore {
        inner: InMemorySessionStore::new(),
        extra_sessions: vec![
            StoredSession {
                session_id: ID_2.into(),
                mtime: u64::MAX,
            },
            StoredSession {
                session_id: ID.into(),
                mtime: 1,
            },
        ],
        overrides: HashMap::from([
            (
                ID_2.into(),
                Err(Error::InvalidOption("private backend secret")),
            ),
            (
                ID.into(),
                Ok(Some(vec![
                    json!({"uuid": "a", "message": {"content": "ok"}}),
                ])),
            ),
        ]),
        stall_load: false,
    });
    let err = ClaudeClient::connect(
        fixture(root, "restore", backend_err_store)
            .continue_conversation(true)
            .build(),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, Error::SessionStore { operation: "load" }));
    assert!(!format!("{err:?} {err}").contains("private"));

    // Independent load_timeout bounds resume materialization even with a long request_timeout.
    let stalling_load_store = Arc::new(ContinueFixtureStore {
        inner: InMemorySessionStore::new(),
        extra_sessions: vec![],
        overrides: HashMap::new(),
        stall_load: true,
    });
    let err = ClaudeClient::connect(
        fixture(root, "restore", stalling_load_store)
            .resume(ID)
            .request_timeout(Duration::from_secs(30))
            .session_store_load_timeout(Duration::from_millis(60))
            .build(),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(
        err,
        Error::Timeout {
            operation: "load",
            ..
        }
    ));
}

struct CountingFailingStore {
    stalled: bool,
    attempts: AtomicUsize,
}

impl ExternalSessionStore for CountingFailingStore {
    fn append<'a>(&'a self, _: &'a SessionKey, _: &'a [Value]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.stalled {
                std::future::pending::<()>().await;
            }
            Err(Error::InvalidOption("private mirror secret"))
        })
    }

    fn append_batch<'a>(&'a self, _: &'a [SessionAppendBatch]) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.stalled {
                std::future::pending::<()>().await;
            }
            Err(Error::InvalidOption("private mirror secret"))
        })
    }

    fn load<'a>(&'a self, _: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn default_mirror_retries_per_key_except_on_timeout_and_delivers_result_after_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Non-timeout failure on batched frames containing UUID-less tags:
    // retry each key independently, report the final failures and still yield Result.
    let failing = Arc::new(CountingFailingStore {
        stalled: false,
        attempts: AtomicUsize::new(0),
    });
    let events = Arc::new(Mutex::new(Vec::<SessionMirrorError>::new()));
    let events_cb = events.clone();
    let options = fixture(root, "mirror", failing.clone())
        .message_buffer_capacity(1)
        .session_mirror_options(
            SessionMirrorOptions::new()
                .retry_backoff([Duration::ZERO, Duration::ZERO])
                .on_error(move |event| events_cb.lock().unwrap().push(event)),
        )
        .build();
    let mut stream = query("test", options).await.unwrap();
    let mut mirror_errors = Vec::new();
    let mut saw_result = false;
    while let Some(item) = stream.next().await {
        match item.unwrap() {
            Message::System(sys) if sys.subtype == "mirror_error" => {
                assert!(!format!("{sys:?}").contains("mirror secret"));
                assert_eq!(sys.session_id.as_deref(), Some(ID));
                assert!(sys.uuid().is_some());
                assert!(sys.typed().is_ok());
                assert_eq!(sys.extra["attempts"], 3);
                assert_eq!(sys.extra["operation"], "append");
                assert!(!saw_result);
                mirror_errors.push(sys);
            }
            Message::Result(res) => {
                assert_eq!(res.session_id, ID);
                saw_result = true;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(saw_result, "best-effort mode must still deliver result");
    assert_eq!(failing.attempts.load(Ordering::SeqCst), 6);
    assert_eq!(mirror_errors.len(), 2, "main and subagent keys reported");
    {
        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].attempts, 3);
        assert_eq!(recorded[0].keys, [SessionKey::new(root, ID).unwrap()]);
        assert_eq!(recorded[0].dropped_entries, 4);
        assert!(!recorded[0].idempotent);
        assert!(!recorded[0].timed_out);
        assert!(!format!("{:?}", recorded[0]).contains("mirror secret"));
        assert_eq!(recorded[1].attempts, 3);
        assert_eq!(
            recorded[1].keys,
            [SessionKey::subagent(root, ID, "demo").unwrap()]
        );
        assert_eq!(recorded[1].dropped_entries, 1);
        assert!(recorded[1].idempotent);
    }

    // Timeout with independent write_timeout (much shorter than request_timeout):
    // must not retry, must report timed_out, and must still yield Result.
    let stalled = Arc::new(CountingFailingStore {
        stalled: true,
        attempts: AtomicUsize::new(0),
    });
    let timeout_events = Arc::new(Mutex::new(Vec::<SessionMirrorError>::new()));
    let timeout_cb = timeout_events.clone();
    let options = fixture(root, "mirror", stalled.clone())
        .request_timeout(Duration::from_secs(30))
        .session_store_write_timeout(Duration::from_millis(60))
        .on_session_mirror_error(move |event| timeout_cb.lock().unwrap().push(event))
        .build();
    let mut stream = query("test", options).await.unwrap();
    let mut saw_result = false;
    let mut saw_mirror_error = false;
    while let Some(item) = stream.next().await {
        match item.unwrap() {
            Message::System(sys) if sys.subtype == "mirror_error" => {
                assert_eq!(sys.extra.get("timed_out"), Some(&json!(true)));
                saw_mirror_error = true;
            }
            Message::Result(res) => {
                assert_eq!(res.session_id, ID);
                saw_result = true;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(saw_result);
    assert!(saw_mirror_error);
    assert_eq!(stalled.attempts.load(Ordering::SeqCst), 2);
    let recorded = timeout_events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    for event in recorded.iter() {
        assert!(event.timed_out);
        assert_eq!(event.attempts, 1);
    }
}

#[tokio::test]
async fn batched_flush_mode_defers_and_coalesces_until_result_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Arc::new(BatchTrackingStore::new());
    let key = SessionKey::new(root, ID).unwrap();

    let mut stream = query(
        "test",
        fixture(root, "mirror", store.clone())
            .session_mirror_mode(SessionMirrorMode::Strict)
            .session_mirror_flush_mode(SessionMirrorFlushMode::Batched)
            .build(),
    )
    .await
    .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Message::Result(ref m) if m.session_id == ID));
    assert!(stream.next().await.is_none());

    // All 3 frames (2 for main + 1 for agent-demo) coalesce into one append_batch of 2 keys.
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.batch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.max_batch_len.load(Ordering::SeqCst), 2);

    let rows = store.load(&key).await.unwrap().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["message"]["content"], "private");
    assert_eq!(rows[1]["tag"], "v1");
    assert_eq!(rows[2]["tag"], "v2");
    assert_eq!(
        store.list_subkeys(&key).await.unwrap(),
        ["subagents/agent-demo"]
    );
}
