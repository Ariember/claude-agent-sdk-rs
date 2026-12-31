use super::*;
use serde_json::json;
use std::{io::Write, sync::Arc};

const SID: &str = "2c1dec09-83dd-4099-8319-41605d7494f8";

fn append(path: &Path, entry: Value) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{entry}").unwrap();
}

fn transcript_path(store: &SessionStore, workdir: &Path, id: &str) -> PathBuf {
    let project = store
        .projects_dir()
        .join(SessionKey::project_key(workdir).unwrap());
    fs::create_dir_all(&project).unwrap();
    project.join(format!("{id}.jsonl"))
}

fn prompt() -> Value {
    json!({"type":"user", "uuid":"u1", "parentUuid":null, "timestamp":"2021-05-01T00:00:00Z",
           "message":{"role":"user","content":"Please review."}})
}

#[tokio::test]
async fn normalized_project_keys_match_local_and_external_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path());
    let nfd = temp.path().join("Cafe\u{301}");
    let nfc = temp.path().join("Café");
    fs::create_dir_all(&nfd).unwrap();
    let key = SessionKey::new(&nfd, SID).unwrap();
    assert!(key.project_key.ends_with("Caf-"));
    assert_eq!(key, SessionKey::new(&nfc, SID).unwrap());
    let base = "x".repeat(220);
    assert_eq!(
        sanitize_path_str(&format!("{base}Cafe\u{301}")),
        sanitize_path_str(&format!("{base}Café"))
    );
    let mut entry = prompt();
    entry["cwd"] = json!(normalize_directory(&nfc).unwrap());
    let path = transcript_path(&store, &nfc, SID);
    append(&path, entry.clone());
    let options = SessionQuery::default()
        .directory(&nfd)
        .include_worktrees(false);
    assert_eq!(
        store.list_sessions(options.clone()).unwrap()[0].session_id,
        SID
    );
    let external = Arc::new(InMemorySessionStore::new());
    external.append(&key, &[entry]).await.unwrap();
    let manager = ExternalSessionManager::new(external);
    assert_eq!(
        manager.list_sessions(options).await.unwrap()[0].session_id,
        SID
    );
}

#[test]
fn archive_mark_is_local_and_only_new_prompts_clear_it() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path());
    let root = temp.path();
    assert!(
        matches!(store.archive_session(SID, None), Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound)
    );
    let path = transcript_path(&store, root, SID);
    let mut row = prompt();
    row["cwd"] = json!(normalize_directory(root).unwrap());
    append(&path, row);
    let contents = fs::read(&path).unwrap();
    let status = || store.get_session_info(SID, None).unwrap().unwrap().archived;
    assert_eq!(status(), None);
    store.archive_session(SID, Some(root)).unwrap();
    let mark_path = path.with_extension("").join("archived.json");
    let mark: Value = serde_json::from_slice(&fs::read(&mark_path).unwrap()).unwrap();
    assert_eq!(mark["archived"], true);
    assert_eq!(mark["by"], "sdk");
    assert_eq!(status(), Some(true));
    assert_eq!(
        store.list_sessions(SessionQuery::default()).unwrap()[0].archived,
        Some(true)
    );
    store.unarchive_session(SID, None).unwrap();
    assert_eq!(status(), Some(false));
    assert_eq!(fs::read(&path).unwrap(), contents);

    // A mark written by another SDK may include a timezone offset and no by field.
    fs::write(
        &mark_path,
        r#"{"archived":true,"at":"2021-05-01T08:00:00+08:00"}"#,
    )
    .unwrap();
    for mut row in [
        json!({"type":"user","message":{"content":[{"type":"tool_result"}]}}),
        json!({"type":"user","isCompactSummary":true,"message":{"content":"context"}}),
        json!({"type":"user","message":{"content":"<ide_selection>editor</ide_selection>"}}),
        json!({"type":"user","origin":{"kind":"agent"},"message":{"content":"automated"}}),
        json!({"type":"assistant","message":{"content":"finished"}}),
    ] {
        row["timestamp"] = json!("2021-05-02T00:00:00Z");
        append(&path, row);
    }
    assert_eq!(status(), Some(true));
    append(
        &path,
        json!({"type":"attachment","timestamp":"2021-05-03T00:00:00Z",
        "attachment":{"type":"queued_command","prompt":"follow up"}}),
    );
    assert_eq!(status(), Some(false));
    store.archive_session(SID, None).unwrap();
    assert_eq!(status(), Some(true));
    append(
        &path,
        json!({"type":"user","timestamp":"2199-01-01T00:00:00Z",
        "message":{"content":[{"type":"text","text":"continue"}]}}),
    );
    assert_eq!(status(), Some(false));
}

#[test]
fn archive_detects_queued_prompt_between_large_tool_results() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path());
    let path = transcript_path(&store, temp.path(), SID);
    append(&path, prompt());
    let tool = json!({"type":"user","timestamp":"2021-06-01T00:00:00Z",
        "message":{"content":[{"type":"tool_result","content":"x".repeat(transcript::METADATA_WINDOW)}]}});
    append(&path, tool.clone());
    store.archive_session(SID, None).unwrap();
    let mark = path.with_extension("").join("archived.json");
    fs::write(mark, r#"{"archived":true,"at":"2021-07-01T00:00:00Z"}"#).unwrap();
    assert_eq!(
        store.get_session_info(SID, None).unwrap().unwrap().archived,
        Some(true)
    );
    append(
        &path,
        json!({"type":"attachment","timestamp":"2021-08-01T00:00:00Z",
        "attachment":{"type":"queued_command","prompt":[{"type":"text","text":"queued"}]}}),
    );
    append(&path, tool);
    assert_eq!(
        store.get_session_info(SID, None).unwrap().unwrap().archived,
        Some(false)
    );
}

#[test]
fn archive_rejects_unsafe_or_invalid_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path());
    let path = transcript_path(&store, temp.path(), SID);
    append(&path, prompt());
    let sibling = path.with_extension("");
    fs::create_dir(&sibling).unwrap();
    let mark = sibling.join("archived.json");
    fs::write(&mark, r#"{"archived":true,"at":"bad"}"#).unwrap();
    assert!(matches!(
        store.get_session_info(SID, None),
        Err(Error::Protocol(_))
    ));
    fs::remove_file(&mark).unwrap();
    let outside = temp.path().join("outside");
    fs::write(&outside, "untouched").unwrap();
    #[cfg(unix)]
    let link = std::os::unix::fs::symlink(&outside, &mark);
    #[cfg(windows)]
    let link = std::os::windows::fs::symlink_file(&outside, &mark);
    if let Err(err) = link {
        if err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("unexpected symlink error: {err}");
    }
    assert!(
        matches!(store.archive_session(SID, None), Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput)
    );
    assert!(
        matches!(store.get_session_info(SID, None), Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput)
    );
    assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
}

#[test]
fn programmatic_filter_is_local_and_precedes_pagination() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path());
    let path = transcript_path(&store, temp.path(), SID);
    append(&path, prompt());
    for flags in [
        json!({"entrypoint":"sdk-cli"}),
        json!({"entrypoint":"sdk-ts"}),
        json!({"entrypoint":"sdk-py"}),
        json!({"sessionKind":"daemon"}),
        json!({"sessionKind":"daemon-worker"}),
        json!({"nestedSession":true}),
    ] {
        let path = transcript_path(&store, temp.path(), &Uuid::new_v4().to_string());
        let mut entry = prompt();
        entry
            .as_object_mut()
            .unwrap()
            .extend(flags.as_object().unwrap().clone());
        append(&path, entry);
    }
    assert_eq!(
        store.list_sessions(SessionQuery::default()).unwrap().len(),
        7
    );
    let query = SessionQuery::default().include_programmatic(false);
    let visible = store.list_sessions(query.clone().limit(1)).unwrap();
    assert_eq!(visible[0].session_id, SID);
    assert!(store.list_sessions(query.offset(1)).unwrap().is_empty());
}

#[tokio::test]
async fn system_history_is_opt_in_and_paginated_locally_and_in_stores() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path());
    let path = transcript_path(&store, temp.path(), SID);
    let mut start = prompt();
    start["entrypoint"] = json!("sdk-cli");
    let entries = [
        start,
        json!({"type":"system","uuid":"s1","parentUuid":"u1","isMeta":true}),
        json!({"type":"system","uuid":"s2","parentUuid":"s1","subtype":"notice","content":"status"}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"s2","message":{"content":"answer"}}),
    ];
    for entry in &entries {
        append(&path, entry.clone());
    }
    let query = SessionQuery::default();
    assert_eq!(
        store
            .get_session_messages(SID, query.clone())
            .unwrap()
            .len(),
        2
    );
    let page = query.include_system_messages(true).offset(1).limit(1);
    let system = store.get_session_messages(SID, page.clone()).unwrap();
    assert_eq!(system[0].kind, SessionMessageKind::System);
    assert_eq!(system[0].uuid, "s2");
    assert_eq!(system[0].text(), Some("status"));
    assert_eq!(system[0].message["subtype"], "notice");
    let external = Arc::new(InMemorySessionStore::new());
    external
        .append(&SessionKey::new(temp.path(), SID).unwrap(), &entries)
        .await
        .unwrap();
    let manager = ExternalSessionManager::new(external);
    let query = SessionQuery::default().include_programmatic(false);
    assert_eq!(
        manager.list_sessions(query).await.unwrap()[0].archived,
        None
    );
    assert_eq!(
        manager.get_session_messages(SID, page).await.unwrap(),
        system
    );
}
