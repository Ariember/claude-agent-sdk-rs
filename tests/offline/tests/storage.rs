use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, Error, ExternalSessionStore,
    InMemorySessionStore, Message, SessionKey, StoreFuture, query,
};
use futures_util::StreamExt;
use serde_json::{Value, json};

const ID: &str = "deddbaa2-8ea5-48e5-8e20-8dea376112d0";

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
async fn mirror_failure_and_timeout_are_reported_instead_of_a_successful_result() {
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
        let mut stream = query("test", options.build()).await.unwrap();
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
