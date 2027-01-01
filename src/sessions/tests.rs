use super::*;
use serde_json::json;
use std::fs::File;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

const SID_A: &str = "11111111-1111-4111-8111-111111111111";
const SID_B: &str = "22222222-2222-4222-8222-222222222222";
const SID_C: &str = "33333333-3333-4333-8333-333333333333";

const MSG_1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const MSG_2: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2";
const MSG_3: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3";
const MSG_4: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4";
const MSG_5: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa5";
const MSG_6: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa6";

fn write_jsonl(dir: &Path, session_id: &str, lines: &[Value]) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{session_id}.jsonl"));
    let mut content = String::new();
    for line in lines {
        content.push_str(&serde_json::to_string(line).unwrap());
        content.push('\n');
    }
    fs::write(&path, content).unwrap();
    path
}

fn user_entry(uuid: &str, parent: Option<&str>, session_id: &str, text: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "parentUuid": parent,
        "sessionId": session_id,
        "timestamp": "2026-03-15T10:00:00.000Z",
        "cwd": "/tmp/demo",
        "gitBranch": "main",
        "message": {
            "role": "user",
            "content": text,
        }
    })
}

fn assistant_entry(uuid: &str, parent: Option<&str>, session_id: &str, text: &str) -> Value {
    json!({
        "type": "assistant",
        "uuid": uuid,
        "parentUuid": parent,
        "sessionId": session_id,
        "timestamp": "2026-03-15T10:00:05.000Z",
        "cwd": "/tmp/demo",
        "gitBranch": "main",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": text}],
        }
    })
}

#[test]
fn discover_prefers_env_then_home_and_rejects_missing() {
    let store = SessionStore::discover_from(
        Some(OsString::from("/custom/claude")),
        Some(PathBuf::from("/home/alice")),
    )
    .unwrap();
    assert_eq!(store.config_dir(), Path::new("/custom/claude"));

    let fallback =
        SessionStore::discover_from(Some(OsString::from("")), Some(PathBuf::from("/home/alice")))
            .unwrap();
    assert_eq!(fallback.config_dir(), Path::new("/home/alice/.claude"));

    let err = SessionStore::discover_from(None, None).unwrap_err();
    assert!(matches!(err, Error::Io(e) if e.kind() == io::ErrorKind::NotFound));
}

#[test]
fn sanitize_and_windows_path_normalization() {
    assert_eq!(
        strip_windows_verbatim_prefix(r"\\?\C:\Users\alice\repo"),
        r"C:\Users\alice\repo"
    );
    assert_eq!(
        strip_windows_verbatim_prefix(r"\\?\UNC\server\share\repo"),
        r"\\server\share\repo"
    );
    assert_eq!(
        trim_trailing_separators(r"C:\Users\alice\"),
        r"C:\Users\alice"
    );
    assert_eq!(trim_trailing_separators(r"C:\"), r"C:\");
    assert_eq!(trim_trailing_separators("/"), "/");

    assert_eq!(
        sanitize_path_str(r"D:\src\agent demo\示例🦀"),
        "D--src-agent-demo-----"
    );
    assert_eq!(
        sanitize_path_str("/Users/alice/my_project.v1"),
        "-Users-alice-my-project-v1"
    );

    let long_a = format!(r"C:\workspace\{}\alpha", "a".repeat(210));
    let long_b = format!(r"C:\workspace\{}\beta", "a".repeat(210));
    let sa = sanitize_path_str(&long_a);
    let sb = sanitize_path_str(&long_b);
    assert!(sa.len() > MAX_SANITIZED_LENGTH);
    assert_ne!(sa, sb);
    assert_eq!(&sa[..MAX_SANITIZED_LENGTH], &sb[..MAX_SANITIZED_LENGTH]);
}

#[test]
fn iso8601_timestamp_parsing() {
    assert_eq!(
        transcript::parse_iso8601_millis("1970-01-01T00:00:00Z"),
        Some(0)
    );
    assert_eq!(
        transcript::parse_iso8601_millis("1970-01-01T00:00:01.250Z"),
        Some(1_250)
    );
    assert_eq!(
        transcript::parse_iso8601_millis("1970-01-01T08:00:00+08:00"),
        Some(0)
    );
    assert_eq!(
        transcript::parse_iso8601_millis("2026-03-15T10:20:30.5Z"),
        Some(1_773_570_030_500)
    );
    assert_eq!(transcript::parse_iso8601_millis("not-a-timestamp"), None);
    assert_eq!(
        transcript::parse_iso8601_millis("2026-02-30T00:00:00Z"),
        None
    );
}

#[test]
fn list_sessions_metadata_filtering_and_pagination() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let workdir_a = tmp.path().join("repo-a");
    let workdir_b = tmp.path().join("repo-b");
    fs::create_dir_all(&workdir_a).unwrap();
    fs::create_dir_all(&workdir_b).unwrap();

    let norm_a = normalize_directory(&workdir_a).unwrap();
    let norm_b = normalize_directory(&workdir_b).unwrap();
    let proj_a = store.projects_dir().join(sanitize_path_str(&norm_a));
    let proj_b = store.projects_dir().join(sanitize_path_str(&norm_b));

    // Session A: skipped boilerplate first prompt, real prompt, branch switch, custom title, tag.
    write_jsonl(
        &proj_a,
        SID_A,
        &[
            json!({
                "type": "user",
                "uuid": MSG_1,
                "parentUuid": null,
                "sessionId": SID_A,
                "timestamp": "2026-03-15T10:00:00.000Z",
                "cwd": norm_a,
                "gitBranch": "main",
                "message": { "role": "user", "content": "<local-command-caveat>ignore</local-command-caveat>" }
            }),
            json!({
                "type": "user",
                "uuid": MSG_2,
                "parentUuid": MSG_1,
                "sessionId": SID_A,
                "timestamp": "2026-03-15T10:01:00.000Z",
                "cwd": norm_a,
                "gitBranch": "feat/sessions",
                "message": { "role": "user", "content": "  Build   session   manager  " }
            }),
            json!({ "type": "summary", "summary": "Auto summary" }),
            json!({ "type": "custom-title", "customTitle": "Pinned Title", "sessionId": SID_A }),
            json!({ "type": "tag", "tag": "backend", "sessionId": SID_A }),
        ],
    );

    // Sidechain-only and stub files must be excluded from listing.
    write_jsonl(
        &proj_a,
        SID_C,
        &[json!({
            "type": "user",
            "uuid": MSG_3,
            "isSidechain": true,
            "message": { "role": "user", "content": "subagent work" }
        })],
    );
    fs::write(proj_a.join("not-a-uuid.jsonl"), "{}\n").unwrap();

    File::options()
        .write(true)
        .open(proj_a.join(format!("{SID_A}.jsonl")))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();

    // Session B in a second project (newer mtime) with tag cleared to empty string.
    write_jsonl(
        &proj_b,
        SID_B,
        &[
            json!({
                "type": "user",
                "uuid": MSG_4,
                "parentUuid": null,
                "sessionId": SID_B,
                "timestamp": "2026-03-15T11:00:00.000Z",
                "cwd": norm_b,
                "gitBranch": "dev",
                "message": { "role": "user", "content": "Second repo prompt" }
            }),
            json!({ "type": "tag", "tag": "temp", "sessionId": SID_B }),
            json!({ "type": "tag", "tag": "", "sessionId": SID_B }),
        ],
    );

    let all = store.list_sessions(SessionQuery::default()).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].session_id, SID_B);
    assert_eq!(all[0].summary, "Second repo prompt");
    assert_eq!(all[0].tag, None);
    assert_eq!(all[1].session_id, SID_A);
    assert_eq!(all[1].summary, "Pinned Title");
    assert_eq!(all[1].custom_title.as_deref(), Some("Pinned Title"));
    assert_eq!(
        all[1].first_prompt.as_deref(),
        Some("Build session manager")
    );
    assert_eq!(all[1].git_branch.as_deref(), Some("feat/sessions"));
    assert_eq!(all[1].tag.as_deref(), Some("backend"));
    assert!(all[1].created_at.is_some());

    let page = store
        .list_sessions(SessionQuery::default().offset(1).limit(1))
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].session_id, SID_A);

    let scoped = store
        .list_sessions(SessionQuery::default().directory(&workdir_a))
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].session_id, SID_A);

    assert!(
        store
            .get_session_info(SID_C, Some(&workdir_a))
            .unwrap()
            .is_none()
    );
}

#[test]
fn large_transcript_reads_head_and_tail_metadata() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    let mut lines = vec![user_entry(MSG_1, None, SID_A, "First real prompt")];
    let padding = "x".repeat(4_096);
    for i in 0..45 {
        lines.push(json!({
            "type": "progress",
            "uuid": format!("bbbbbbbb-bbbb-4bbb-8bbb-{i:012}"),
            "parentUuid": MSG_1,
            "data": padding,
        }));
    }
    lines.push(json!({
        "type": "assistant",
        "uuid": MSG_2,
        "parentUuid": MSG_1,
        "sessionId": SID_A,
        "gitBranch": "release/v2",
        "message": { "role": "assistant", "content": [{"type": "text", "text": "Done"}] }
    }));
    lines.push(json!({
        "type": "custom-title",
        "customTitle": "Large Session Title",
        "sessionId": SID_A,
    }));
    let path = write_jsonl(&proj, SID_A, &lines);
    assert!(fs::metadata(&path).unwrap().len() > (2 * transcript::METADATA_WINDOW) as u64);

    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info.first_prompt.as_deref(), Some("First real prompt"));
    assert_eq!(info.custom_title.as_deref(), Some("Large Session Title"));
    assert_eq!(info.summary, "Large Session Title");
    assert_eq!(info.git_branch.as_deref(), Some("release/v2"));
}

#[tokio::test]
async fn first_real_text_block_titles_local_and_external_sessions() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let local = SessionStore::new(tmp.path());
    let key = SessionKey::new(tmp.path(), SID_A).unwrap();
    let mut row = user_entry(MSG_1, None, SID_A, "");
    row["message"]["content"] = json!([
        {"type":"text","text":"<ide_selection>context</ide_selection>"},
        {"type":"text","text":"review my patch"},
        {"type":"text","text":"more details"}
    ]);
    let rows = [row];
    write_jsonl(&local.projects_dir().join(&key.project_key), SID_A, &rows);
    let backend = Arc::new(InMemorySessionStore::new());
    backend.append(&key, &rows).await.unwrap();
    let remote = ExternalSessionManager::new(backend);
    let summaries = remote.list_sessions(SessionQuery::default()).await.unwrap();
    assert_eq!(summaries.len(), 1);
    for info in [
        local.get_session_info(SID_A, None).unwrap().unwrap(),
        summaries.into_iter().next().unwrap(),
        remote.get_session_info(SID_A, None).await.unwrap().unwrap(),
    ] {
        assert_eq!(info.first_prompt.as_deref(), Some("review my patch"));
        assert_eq!(info.summary, "review my patch");
    }
}

#[tokio::test]
async fn importing_a_missing_parent_keeps_later_descendants_in_history_and_forks() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let local = SessionStore::new(tmp.path());
    let key = SessionKey::new(tmp.path(), SID_A).unwrap();
    let rows = [
        user_entry(MSG_1, None, SID_A, "first"),
        assistant_entry(MSG_2, Some(MSG_1), SID_A, "missing"),
        user_entry(MSG_3, Some(MSG_2), SID_A, "next"),
        assistant_entry(MSG_4, Some(MSG_3), SID_A, "last"),
    ];
    write_jsonl(&local.projects_dir().join(&key.project_key), SID_A, &rows);
    let backend = Arc::new(InMemorySessionStore::new());
    backend.append(&key, &rows[..1]).await.unwrap();
    backend.append(&key, &rows[2..]).await.unwrap();
    let imported = local
        .import_session_to_store(SID_A, backend.as_ref(), ImportSessionOptions::default())
        .await
        .unwrap();
    assert_eq!(imported.entries, rows.len());
    assert!(imported.skipped_sidecars.is_empty());
    let stored = backend.load(&key).await.unwrap().unwrap();
    assert_eq!(stored.len(), 4);
    assert_eq!(stored[3]["uuid"], MSG_2);
    let remote = ExternalSessionManager::new(backend);
    let fork = remote
        .fork_session(SID_A, ForkSessionOptions::default())
        .await
        .unwrap();
    let cut = remote
        .fork_session(SID_A, ForkSessionOptions::default().up_to_message_id(MSG_3))
        .await
        .unwrap();
    for (id, count) in [(SID_A, 4), (&fork.session_id, 4), (&cut.session_id, 3)] {
        let messages = remote
            .get_session_messages(id, SessionQuery::default())
            .await
            .unwrap();
        let texts = messages
            .iter()
            .filter_map(SessionMessage::text)
            .collect::<Vec<_>>();
        assert_eq!(texts, ["first", "missing", "next", "last"][..count]);
        assert!(
            messages
                .windows(2)
                .all(|pair| pair[1].parent_uuid.as_ref() == Some(&pair[0].uuid))
        );
    }
}

#[test]
fn get_session_messages_reconstructs_active_branch_and_filters_noise() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    write_jsonl(
        &proj,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "Start"),
            // Progress node in the middle of the parentUuid chain must not break linkage.
            json!({
                "type": "progress",
                "uuid": MSG_2,
                "parentUuid": MSG_1,
                "sessionId": SID_A,
            }),
            assistant_entry(MSG_3, Some(MSG_2), SID_A, "Reply 1"),
            // Abandoned branch from MSG_3.
            user_entry(MSG_4, Some(MSG_3), SID_A, "Abandoned follow-up"),
            // Meta entry in active branch (filtered out, parent chain preserved).
            json!({
                "type": "user",
                "uuid": MSG_5,
                "parentUuid": MSG_3,
                "sessionId": SID_A,
                "isMeta": true,
                "message": { "role": "user", "content": "injected meta" }
            }),
            // Active follow-up written later than abandoned branch.
            user_entry(MSG_6, Some(MSG_5), SID_A, "Active follow-up"),
            // Sidechain entry written last must not hijack active leaf.
            json!({
                "type": "assistant",
                "uuid": "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                "parentUuid": MSG_6,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": { "role": "assistant", "content": [{"type": "text", "text": "sidechain"}] }
            }),
        ],
    );

    let msgs = store
        .get_session_messages(SID_A, SessionQuery::default())
        .unwrap();
    let ids: Vec<&str> = msgs.iter().map(|m| m.uuid.as_str()).collect();
    assert_eq!(ids, vec![MSG_1, MSG_3, MSG_6]);
    assert_eq!(msgs[0].kind, SessionMessageKind::User);
    assert_eq!(msgs[0].text(), Some("Start"));
    assert_eq!(msgs[1].kind, SessionMessageKind::Assistant);
    assert_eq!(msgs[1].text(), Some("Reply 1"));
    assert_eq!(msgs[2].text(), Some("Active follow-up"));

    let paged = store
        .get_session_messages(SID_A, SessionQuery::default().offset(1).limit(1))
        .unwrap();
    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].uuid, MSG_3);
}

#[test]
fn fork_does_not_turn_a_team_message_into_a_main_conversation_entry() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("demo");
    let mut team = assistant_entry(MSG_2, Some(MSG_1), SID_A, "team-only");
    team["teamName"] = json!("review");
    write_jsonl(
        &project,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "hello"),
            team,
            assistant_entry(MSG_3, Some(MSG_2), SID_A, "answer"),
        ],
    );
    let fork = store
        .fork_session(SID_A, ForkSessionOptions::default())
        .unwrap();
    for id in [SID_A, &fork.session_id] {
        let history = store
            .get_session_messages(id, SessionQuery::default())
            .unwrap();
        let texts: Vec<_> = history.iter().filter_map(SessionMessage::text).collect();
        assert_eq!(texts, ["hello", "answer"]);
    }
}

#[test]
fn get_session_messages_respects_compact_boundary_and_reports_corrupt_json() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    write_jsonl(
        &proj,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "Before compact"),
            json!({
                "type": "system",
                "subtype": "compact_boundary",
                "uuid": MSG_2,
                "parentUuid": null,
                "logicalParentUuid": MSG_1,
                "sessionId": SID_A,
            }),
            json!({
                "type": "user",
                "uuid": MSG_3,
                "parentUuid": MSG_2,
                "sessionId": SID_A,
                "isCompactSummary": true,
                "message": { "role": "user", "content": "Summary of earlier turns" }
            }),
            user_entry(MSG_4, Some(MSG_3), SID_A, "After compact"),
        ],
    );

    let msgs = store
        .get_session_messages(SID_A, SessionQuery::default())
        .unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].uuid, MSG_3);
    assert_eq!(msgs[0].text(), Some("Summary of earlier turns"));
    assert_eq!(msgs[1].uuid, MSG_4);
    assert_eq!(msgs[1].text(), Some("After compact"));

    // First prompt extraction still skips compact summary entries.
    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info.first_prompt.as_deref(), Some("Before compact"));

    // Corrupt JSON must report a redacted Error::Json rather than being swallowed.
    fs::write(
        proj.join(format!("{SID_B}.jsonl")),
        "{\"type\":\"user\"}\n{bad json\n",
    )
    .unwrap();
    let err = store
        .get_session_messages(SID_B, SessionQuery::default())
        .unwrap_err();
    assert!(matches!(err, Error::Json { line: 2, .. }));
    assert!(!err.to_string().contains("bad json"));
}

#[test]
fn delete_session_removes_only_target_transcript_and_rejects_invalid_or_ambiguous() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let workdir_a = tmp.path().join("alpha");
    let workdir_b = tmp.path().join("beta");
    fs::create_dir_all(&workdir_a).unwrap();
    fs::create_dir_all(&workdir_b).unwrap();

    let norm_a = normalize_directory(&workdir_a).unwrap();
    let norm_b = normalize_directory(&workdir_b).unwrap();
    let proj_a = store.projects_dir().join(sanitize_path_str(&norm_a));
    let proj_b = store.projects_dir().join(sanitize_path_str(&norm_b));

    let mut a = user_entry(MSG_1, None, SID_A, "Hi A");
    let mut b = user_entry(MSG_2, None, SID_A, "Hi B");
    a["cwd"] = json!(norm_a);
    b["cwd"] = json!(norm_b);
    let transcript_a = write_jsonl(&proj_a, SID_A, &[a]);
    let transcript_b = write_jsonl(&proj_b, SID_A, &[b]);
    let sibling_dir = proj_a.join(SID_A);
    fs::create_dir_all(&sibling_dir).unwrap();
    let sibling_file = sibling_dir.join("subagent.jsonl");
    fs::write(&sibling_file, "{}\n").unwrap();

    // Path traversal and non-UUID IDs must be rejected.
    for bad in [
        "../escape",
        r"..\escape",
        "not-a-uuid",
        &format!("{SID_A}.jsonl"),
    ] {
        let err = store.delete_session(bad, None).unwrap_err();
        assert!(matches!(err, Error::InvalidOption(_)));
    }

    // Ambiguous across two project directories without specifying directory.
    let err = store.delete_session(SID_A, None).unwrap_err();
    assert!(matches!(err, Error::InvalidOption(_)));
    assert!(transcript_a.exists());
    assert!(transcript_b.exists());

    // Scoped delete removes ONLY transcript_a; sibling directory and transcript_b stay intact.
    store.delete_session(SID_A, Some(&workdir_a)).unwrap();
    assert!(!transcript_a.exists());
    assert!(sibling_file.exists());
    assert!(transcript_b.exists());

    // Deleting again returns NotFound.
    let err = store.delete_session(SID_A, Some(&workdir_a)).unwrap_err();
    assert!(matches!(err, Error::Io(e) if e.kind() == io::ErrorKind::NotFound));
}

#[test]
fn delete_with_subagents_is_confined_to_one_verified_uuid() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("demo");
    let main = write_jsonl(&project, SID_A, &[user_entry(MSG_1, None, SID_A, "A")]);
    let other = write_jsonl(&project, SID_B, &[user_entry(MSG_2, None, SID_B, "B")]);
    let sibling = project.join(SID_A);
    let subagents = sibling.join("subagents");
    let backup = tmp.path().join("file-history").join(SID_A);
    fs::create_dir_all(&backup).unwrap();
    fs::create_dir_all(project.join(SID_B)).unwrap();
    fs::create_dir_all(&subagents).unwrap();
    fs::write(subagents.join("agent-1.jsonl"), "{}\n").unwrap();
    assert!(matches!(
        store.delete_session_with_subagents("../demo", None),
        Err(Error::InvalidOption(_))
    ));
    store.delete_session_with_subagents(SID_A, None).unwrap();
    assert!(!main.exists());
    assert!(!sibling.exists());
    assert!(other.is_file());
    assert!(project.join(SID_B).is_dir());
    assert!(backup.is_dir());

    // An unexpected file in the sibling position blocks deletion of both.
    let third = write_jsonl(&project, SID_C, &[user_entry(MSG_3, None, SID_C, "C")]);
    let path = project.join(SID_C);
    fs::write(&path, "keep").unwrap();
    assert!(matches!(store.delete_session_with_subagents(SID_C, None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput));
    assert!(third.is_file());
    assert_eq!(fs::read_to_string(path).unwrap(), "keep");
}

#[test]
fn delete_session_refuses_symlinks() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");
    fs::create_dir_all(&proj).unwrap();

    let outside = tmp.path().join("outside-secret.jsonl");
    fs::write(
        &outside,
        format!("{}\n", user_entry(MSG_1, None, SID_A, "secret")),
    )
    .unwrap();
    let link = proj.join(format!("{SID_A}.jsonl"));

    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&outside, &link);
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_file(&outside, &link);

    if let Err(err) = link_res {
        // Unprivileged Windows environments without Developer Mode cannot create symlinks
        // (ERROR_PRIVILEGE_NOT_HELD = 1314).
        if err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("unexpected symlink error: {err}");
    }

    let err = store.delete_session(SID_A, None).unwrap_err();
    assert!(matches!(err, Error::Io(e) if e.kind() == io::ErrorKind::InvalidInput));
    assert!(outside.exists());
    assert!(fs::symlink_metadata(&link).is_ok());

    let transcript = write_jsonl(&proj, SID_B, &[user_entry(MSG_2, None, SID_B, "B")]);
    let outside_dir = tmp.path().join("outside");
    fs::create_dir(&outside_dir).unwrap();
    fs::write(outside_dir.join("data"), "keep").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_dir, proj.join(SID_B)).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&outside_dir, proj.join(SID_B)).unwrap();
    let err = store
        .delete_session_with_subagents(SID_B, None)
        .unwrap_err();
    assert!(matches!(err, Error::Io(e) if e.kind() == io::ErrorKind::InvalidInput));
    assert!(transcript.is_file());
    assert_eq!(
        fs::read_to_string(outside_dir.join("data")).unwrap(),
        "keep"
    );
}

#[test]
fn fork_session_slices_chain_remaps_uuids_and_preserves_original() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    let source_path = write_jsonl(
        &proj,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "Turn 1"),
            json!({
                "type": "progress",
                "uuid": MSG_2,
                "parentUuid": MSG_1,
                "sessionId": SID_A,
            }),
            assistant_entry(MSG_3, Some(MSG_2), SID_A, "Answer 1"),
            user_entry(MSG_4, Some(MSG_3), SID_A, "Turn 2"),
            assistant_entry(MSG_5, Some(MSG_4), SID_A, "Answer 2"),
            json!({ "type": "custom-title", "customTitle": "Original Session", "sessionId": SID_A }),
        ],
    );
    let original_bytes = fs::read(&source_path).unwrap();

    let fork = store
        .fork_session(
            SID_A,
            ForkSessionOptions::default()
                .up_to_message_id(MSG_3)
                .title("Branch from Answer 1"),
        )
        .unwrap();
    assert_ne!(fork.session_id, SID_A);
    assert!(parse_strict_uuid(&fork.session_id).is_ok());

    // Original transcript must remain untouched.
    assert_eq!(fs::read(&source_path).unwrap(), original_bytes);

    let info = store
        .get_session_info(&fork.session_id, None)
        .unwrap()
        .unwrap();
    assert_eq!(info.custom_title.as_deref(), Some("Branch from Answer 1"));
    assert_eq!(info.first_prompt.as_deref(), Some("Turn 1"));

    let msgs = store
        .get_session_messages(&fork.session_id, SessionQuery::default())
        .unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].text(), Some("Turn 1"));
    assert_eq!(msgs[1].text(), Some("Answer 1"));
    assert_eq!(msgs[0].session_id, fork.session_id);
    assert_eq!(msgs[1].session_id, fork.session_id);
    assert_ne!(msgs[0].uuid, MSG_1);
    assert_ne!(msgs[1].uuid, MSG_3);
    // Progress entry MSG_2 was skipped and parentUuid was relinked directly to remapped MSG_1.
    assert_eq!(msgs[0].parent_uuid, None);
    assert_eq!(msgs[1].parent_uuid.as_deref(), Some(msgs[0].uuid.as_str()));

    // Missing target message returns NotFound.
    let err = store
        .fork_session(SID_A, ForkSessionOptions::default().up_to_message_id(MSG_6))
        .unwrap_err();
    assert!(matches!(err, Error::Io(e) if e.kind() == io::ErrorKind::NotFound));
}

#[test]
fn fork_session_handles_compact_boundary_and_default_title() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    write_jsonl(
        &proj,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "Before compact"),
            json!({
                "type": "system",
                "subtype": "compact_boundary",
                "uuid": MSG_2,
                "parentUuid": null,
                "logicalParentUuid": MSG_1,
                "sessionId": SID_A,
            }),
            json!({
                "type": "user",
                "uuid": MSG_3,
                "parentUuid": MSG_2,
                "sessionId": SID_A,
                "isCompactSummary": true,
                "message": { "role": "user", "content": "Compacted context" }
            }),
            user_entry(MSG_4, Some(MSG_3), SID_A, "Post compact question"),
            assistant_entry(MSG_5, Some(MSG_4), SID_A, "Post compact answer"),
            json!({ "type": "custom-title", "customTitle": "Main Thread", "sessionId": SID_A }),
        ],
    );

    let fork = store
        .fork_session(SID_A, ForkSessionOptions::default())
        .unwrap();
    let info = store
        .get_session_info(&fork.session_id, None)
        .unwrap()
        .unwrap();
    assert_eq!(info.custom_title.as_deref(), Some("Main Thread (fork)"));

    // Verify dangling logicalParentUuid was stripped on the forked compact_boundary.
    let forked_lines = fs::read_to_string(proj.join(format!("{}.jsonl", fork.session_id)))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let boundary = forked_lines
        .iter()
        .find(|v| v.get("subtype").and_then(Value::as_str) == Some("compact_boundary"))
        .unwrap();
    assert!(boundary.get("logicalParentUuid").is_none());

    let msgs = store
        .get_session_messages(&fork.session_id, SessionQuery::default())
        .unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0].text(), Some("Compacted context"));
    assert_eq!(msgs[1].text(), Some("Post compact question"));
    assert_eq!(msgs[2].text(), Some("Post compact answer"));
    assert_eq!(info.first_prompt.as_deref(), Some("Post compact question"));
}

#[tokio::test]
async fn compact_fork_remaps_kept_rows_and_replacements_on_disk_and_in_store() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let local = SessionStore::new(tmp.path());
    let project = local.projects_dir().join("compact");
    let backend = Arc::new(InMemorySessionStore::new());
    let remote = ExternalSessionManager::new(backend.clone());
    let key = SessionKey::new(tmp.path(), SID_A).unwrap();
    let rows = [
        user_entry(MSG_1, None, SID_A, "old prompt"),
        assistant_entry(MSG_2, Some(MSG_1), SID_A, "kept"),
        json!({
            "type":"system","subtype":"compact_boundary","uuid":MSG_3,"parentUuid":null,
            "logicalParentUuid":MSG_2,"sessionId":SID_A,
            "compactMetadata":{
                "trigger":"manual",
                "preservedMessages":{"anchorUuid":MSG_4,"uuids":[MSG_2],"allUuids":[MSG_2]},
                "preservedSegment":{"anchorUuid":MSG_4,"headUuid":MSG_2,"tailUuid":MSG_2}
            }
        }),
        json!({
            "type":"user","uuid":MSG_4,"parentUuid":MSG_3,"sessionId":SID_A,
            "isCompactSummary":true,"message":{"role":"user","content":"summary"}
        }),
        user_entry(MSG_5, Some(MSG_4), SID_A, "after"),
        json!({"type":"content-replacement","sessionId":SID_A,"replacements":[{"toolUseId":"t","value":"short"}]}),
        json!({"type":"content-replacement","sessionId":SID_B,"replacements":[{"toolUseId":"wrong"}]}),
    ];
    let path = write_jsonl(&project, SID_A, &rows);
    let original = fs::read(&path).unwrap();
    backend.append(&key, &rows).await.unwrap();
    let disk_id = local
        .fork_session(SID_A, ForkSessionOptions::default())
        .unwrap()
        .session_id;
    let store_id = remote
        .fork_session(SID_A, ForkSessionOptions::default())
        .await
        .unwrap()
        .session_id;
    assert_eq!(fs::read(path).unwrap(), original);
    let disk = fs::read_to_string(project.join(format!("{disk_id}.jsonl")))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let stored = backend
        .load(&SessionKey::new(tmp.path(), &store_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    for (id, fork) in [(&disk_id, disk), (&store_id, stored)] {
        assert_eq!(fork.len(), 7);
        assert!(fork.iter().all(|row| row["sessionId"] == *id));
        for (row, original) in fork[..5].iter().zip(&rows) {
            assert_ne!(row["uuid"], original["uuid"]);
            assert_eq!(row["forkedFrom"]["messageUuid"], original["uuid"]);
        }
        let kept = &fork[1]["uuid"];
        let summary = &fork[3]["uuid"];
        assert_eq!(fork[1]["parentUuid"], fork[0]["uuid"]);
        assert!(fork[2]["parentUuid"].is_null());
        assert_eq!(fork[2]["logicalParentUuid"], *kept);
        assert_eq!(fork[3]["parentUuid"], fork[2]["uuid"]);
        assert_eq!(fork[4]["parentUuid"], *summary);
        assert_eq!(
            fork[2]["compactMetadata"],
            json!({
                "trigger":"manual",
                "preservedMessages":{"anchorUuid":summary,"uuids":[kept],"allUuids":[kept]},
                "preservedSegment":{"anchorUuid":summary,"headUuid":kept,"tailUuid":kept}
            })
        );
        assert_eq!(fork[5]["type"], "content-replacement");
        assert_eq!(fork[5]["replacements"], rows[5]["replacements"]);
        for synthetic in &fork[5..] {
            assert!(parse_strict_uuid(synthetic["uuid"].as_str().unwrap()).is_ok());
            assert!(
                transcript::parse_iso8601_millis(synthetic["timestamp"].as_str().unwrap())
                    .is_some()
            );
        }
    }
    for history in [
        local
            .get_session_messages(&disk_id, SessionQuery::default())
            .unwrap(),
        remote
            .get_session_messages(&store_id, SessionQuery::default())
            .await
            .unwrap(),
    ] {
        assert_eq!(
            history
                .iter()
                .filter_map(SessionMessage::text)
                .collect::<Vec<_>>(),
            ["summary", "kept", "after"]
        );
    }
}

#[test]
fn queued_prompts_are_visible_and_cut_by_original_or_attachment_uuid() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("queued");
    for prompt in [json!("queued"), json!([{"type":"text","text":"queued"}])] {
        write_jsonl(
            &project,
            SID_A,
            &[
                user_entry(MSG_1, None, SID_A, "first"),
                json!({"type":"attachment","uuid":MSG_2,"parentUuid":MSG_1,
                    "attachment":{"type":"queued_command","source_uuid":MSG_3,"prompt":prompt}}),
                assistant_entry(MSG_4, Some(MSG_2), SID_A, "last"),
            ],
        );
        let history = store
            .get_session_messages(SID_A, SessionQuery::default())
            .unwrap();
        assert_eq!(
            history.iter().map(|m| m.uuid.as_str()).collect::<Vec<_>>(),
            [MSG_1, MSG_3, MSG_4]
        );
        assert_eq!(history[1].kind, SessionMessageKind::User);
        assert_eq!(history[1].message, json!({"role":"user","content":prompt}));
        assert_eq!(history[2].parent_uuid.as_deref(), Some(MSG_3));
        for cutoff in [MSG_2, MSG_3] {
            let fork = store
                .fork_session(
                    SID_A,
                    ForkSessionOptions::default().up_to_message_id(cutoff),
                )
                .unwrap();
            let messages = store
                .get_session_messages(&fork.session_id, SessionQuery::default())
                .unwrap();
            assert_eq!(
                messages
                    .iter()
                    .filter_map(SessionMessage::text)
                    .collect::<Vec<_>>(),
                ["first", "queued"]
            );
            assert_eq!(messages[1].parent_uuid.as_ref(), Some(&messages[0].uuid));
        }
    }
}

#[test]
fn compact_cutoffs_before_at_and_after_summary_respect_replay_order() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("compact");
    let queued_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1";
    let rows = [
        user_entry(MSG_1, None, SID_A, "one"),
        assistant_entry(MSG_2, Some(MSG_1), SID_A, "two"),
        json!({
            "type":"system","subtype":"compact_boundary","uuid":MSG_3,"parentUuid":null,
            "logicalParentUuid":MSG_2,"sessionId":SID_A,
            "compactMetadata":{"preservedSegment":{"anchorUuid":MSG_5,"headUuid":MSG_1,"tailUuid":MSG_2}}
        }),
        json!({"type":"attachment","uuid":MSG_4,"parentUuid":MSG_3,
            "attachment":{"type":"queued_command","source_uuid":queued_id}}),
        json!({"type":"user","uuid":MSG_5,"parentUuid":MSG_3,"sessionId":SID_A,
            "isCompactSummary":true,"message":{"role":"user","content":"summary"}}),
        user_entry(MSG_6, Some(MSG_5), SID_A, "after"),
    ];
    write_jsonl(&project, SID_A, &rows);
    for (cutoff, expected) in [
        (MSG_3, vec!["one", "two"]),
        (MSG_4, vec!["one", "two"]),
        (queued_id, vec!["one", "two"]),
        (MSG_5, vec!["summary"]),
        (MSG_6, vec!["summary", "one", "two", "after"]),
    ] {
        let fork = store
            .fork_session(
                SID_A,
                ForkSessionOptions::default().up_to_message_id(cutoff),
            )
            .unwrap();
        let messages = store
            .get_session_messages(&fork.session_id, SessionQuery::default())
            .unwrap();
        assert_eq!(
            messages
                .iter()
                .filter_map(SessionMessage::text)
                .collect::<Vec<_>>(),
            expected
        );
        let jsonl = fs::read_to_string(project.join(format!("{}.jsonl", fork.session_id))).unwrap();
        if cutoff == MSG_5 {
            assert!(jsonl.contains("compact_boundary"));
            assert!(!jsonl.contains("preservedSegment"));
        } else if cutoff != MSG_6 {
            assert!(!jsonl.contains("compact_boundary"));
        }
    }
}

#[test]
fn compact_replay_after_another_compaction_or_rewind_keeps_each_row_once() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("compact");
    let boundary = |uuid, anchor, kept, elapsed| {
        json!({
            "type":"system","subtype":"compact_boundary","uuid":uuid,"parentUuid":null,
            "compactMetadata":{"durationMs":elapsed,
                "preservedMessages":{"anchorUuid":anchor,"uuids":[kept,kept]}}
        })
    };
    let rows = [
        user_entry(MSG_1, None, SID_A, "one"),
        boundary(MSG_2, MSG_3, MSG_1, 1),
        user_entry(MSG_3, Some(MSG_2), SID_A, "first summary"),
        user_entry(MSG_4, Some(MSG_3), SID_A, "two"),
        boundary(MSG_5, MSG_6, MSG_4, 2),
        user_entry(MSG_6, Some(MSG_5), SID_A, "second summary"),
        user_entry("direct", Some(MSG_4), SID_A, "follows kept tail"),
        boundary(SID_B, SID_B, MSG_1, 0),
    ];
    for (size, cutoff, expected) in [
        (7, None, vec!["second summary", "two", "follows kept tail"]),
        (8, Some(SID_B), vec!["one"]),
    ] {
        write_jsonl(&project, SID_A, &rows[..size]);
        let mut options = ForkSessionOptions::default();
        if let Some(id) = cutoff {
            options = options.up_to_message_id(id);
        }
        let fork = store.fork_session(SID_A, options).unwrap();
        for id in [SID_A, &fork.session_id] {
            let messages = store
                .get_session_messages(id, SessionQuery::default())
                .unwrap();
            assert_eq!(
                messages
                    .iter()
                    .filter_map(SessionMessage::text)
                    .collect::<Vec<_>>(),
                expected
            );
        }
        let jsonl = fs::read_to_string(project.join(format!("{}.jsonl", fork.session_id))).unwrap();
        let boundaries = jsonl
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["subtype"] == "compact_boundary")
            .collect::<Vec<_>>();
        assert_eq!(boundaries.len(), if size == 7 { 2 } else { 1 });
        for boundary in boundaries {
            assert_eq!(
                boundary["compactMetadata"]["preservedMessages"]["uuids"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
    }
}

#[test]
fn compact_command_cutoff_keeps_restored_state_without_the_next_turn() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("compact");
    write_jsonl(
        &project,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "<command-name>/compact</command-name>"),
            user_entry(
                MSG_2,
                Some(MSG_1),
                SID_A,
                "<local-command-stdout>Compacted</local-command-stdout>",
            ),
            json!({"type":"attachment","uuid":MSG_3,"parentUuid":MSG_2,
            "attachment":{"type":"invoked_skills"}}),
            json!({"type":"attachment","uuid":MSG_4,"parentUuid":MSG_3,
            "attachment":{"type":"goal_status"}}),
            user_entry(MSG_5, Some(MSG_4), SID_A, "next turn"),
        ],
    );
    let fork = store
        .fork_session(SID_A, ForkSessionOptions::default().up_to_message_id(MSG_2))
        .unwrap();
    let jsonl = fs::read_to_string(project.join(format!("{}.jsonl", fork.session_id))).unwrap();
    let rows = jsonl
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    // The source title may derive from a later prompt. Check the copied
    // transcript independently of that title.
    assert_eq!(
        rows.iter()
            .filter_map(|row| row["forkedFrom"]["messageUuid"].as_str())
            .collect::<Vec<_>>(),
        [MSG_1, MSG_2, MSG_3, MSG_4]
    );
    assert_eq!(rows[2]["attachment"]["type"], "invoked_skills");
    assert_eq!(rows[3]["attachment"]["type"], "goal_status");
    assert_eq!(rows[3]["parentUuid"], rows[2]["uuid"]);
    assert_eq!(rows[4]["customTitle"], "next turn (fork)");
}

#[test]
fn compact_cutoff_leaves_a_new_goal_in_its_own_turn() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("compact");
    for (args, expect_goal) in [("new goal", false), ("", true)] {
        write_jsonl(
            &project,
            SID_A,
            &[
                user_entry(MSG_1, None, SID_A, "<command-name>/compact</command-name>"),
                user_entry(
                    MSG_2,
                    Some(MSG_1),
                    SID_A,
                    "<local-command-stdout>Compacted</local-command-stdout>",
                ),
                json!({"type":"attachment","uuid":MSG_3,"parentUuid":MSG_2,
                "attachment":{"type":"invoked_skills"}}),
                json!({"type":"attachment","uuid":MSG_4,"parentUuid":MSG_3,
                "attachment":{"type":"goal_status"}}),
                user_entry(
                    MSG_5,
                    Some(MSG_4),
                    SID_A,
                    &format!(
                        "<command-name>/goal</command-name>\n<command-args>{args}</command-args>"
                    ),
                ),
            ],
        );
        let fork = store
            .fork_session(SID_A, ForkSessionOptions::default().up_to_message_id(MSG_2))
            .unwrap();
        let jsonl = fs::read_to_string(project.join(format!("{}.jsonl", fork.session_id))).unwrap();
        assert!(jsonl.contains("invoked_skills"));
        assert_eq!(jsonl.contains("goal_status"), expect_goal);
    }
}

#[test]
fn long_path_prefix_fallback_disambiguates_by_cwd() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());

    let shared_segment = "segment-".repeat(28);
    let dir_a = tmp.path().join(&shared_segment).join("alpha");
    let dir_b = tmp.path().join(&shared_segment).join("beta");
    let norm_a = normalize_directory(&dir_a).unwrap();
    let norm_b = normalize_directory(&dir_b).unwrap();
    let raw_a = sanitize_raw(&norm_a);
    assert!(raw_a.len() > MAX_SANITIZED_LENGTH);

    // Simulate CLI-created directories whose hash suffix differs from simple_hash.
    let prefix = &raw_a[..MAX_SANITIZED_LENGTH];
    let proj_a = store.projects_dir().join(format!("{prefix}-clihash1"));
    let proj_b = store.projects_dir().join(format!("{prefix}-clihash2"));

    write_jsonl(
        &proj_a,
        SID_A,
        &[json!({
            "type": "user",
            "uuid": MSG_1,
            "parentUuid": null,
            "sessionId": SID_A,
            "cwd": norm_a,
            "message": { "role": "user", "content": "Alpha prompt" }
        })],
    );
    write_jsonl(
        &proj_b,
        SID_B,
        &[json!({
            "type": "user",
            "uuid": MSG_2,
            "parentUuid": null,
            "sessionId": SID_B,
            "cwd": norm_b,
            "message": { "role": "user", "content": "Beta prompt" }
        })],
    );

    let only_a = store
        .list_sessions(SessionQuery::default().directory(&dir_a))
        .unwrap();
    assert_eq!(only_a.len(), 1);
    assert_eq!(only_a[0].session_id, SID_A);

    // Attempting to delete SID_A while scoped to dir_b must fail with NotFound.
    let err = store.delete_session(SID_A, Some(&dir_b)).unwrap_err();
    assert!(matches!(err, Error::Io(e) if e.kind() == io::ErrorKind::NotFound));
    assert!(proj_a.join(format!("{SID_A}.jsonl")).exists());
}

#[test]
fn cyclic_parent_uuid_rejects_a_corrupt_chain() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    write_jsonl(
        &proj,
        SID_A,
        &[
            user_entry(MSG_1, Some(MSG_2), SID_A, "Cycle A"),
            assistant_entry(MSG_2, Some(MSG_1), SID_A, "Cycle B"),
            user_entry(MSG_3, Some(MSG_2), SID_A, "Leaf"),
        ],
    );

    let error = store
        .get_session_messages(SID_A, SessionQuery::default())
        .unwrap_err();
    assert!(matches!(error, Error::Protocol(_)));
    assert!(matches!(
        store.fork_session(SID_A, ForkSessionOptions::default()),
        Err(Error::Protocol(_))
    ));
    assert_eq!(fs::read_dir(proj).unwrap().count(), 1);
}

#[test]
fn directory_filter_checks_transcript_cwd_even_on_exact_name_collisions() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let repo = tmp.path().join("a-b");
    let other = tmp.path().join("a_b");
    let norm_repo = normalize_directory(&repo).unwrap();
    let name = sanitize_path_str(&norm_repo);
    assert_eq!(
        name,
        sanitize_path_str(&normalize_directory(&other).unwrap())
    );
    let mut user = user_entry(MSG_1, None, SID_A, "private");
    user["cwd"] = json!(norm_repo);
    let original = write_jsonl(&store.projects_dir().join(name), SID_A, &[user]);
    assert!(
        store
            .list_sessions(SessionQuery::default().directory(&other))
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .get_session_info(SID_A, Some(&other))
            .unwrap()
            .is_none()
    );
    assert!(store.delete_session(SID_A, Some(&other)).is_err());
    assert!(original.is_file());
    assert_eq!(
        store
            .list_sessions(SessionQuery::default().directory(repo))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn parallel_tool_messages_survive_history_and_fork() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("parallel");
    let call = |id, tool| {
        json!({
            "type":"assistant","uuid":id,"parentUuid":MSG_1,"sessionId":SID_A,
            "message":{"role":"assistant","id":"shared","content":[
                {"type":"tool_use","id":tool,"name":"demo","input":{}}]}
        })
    };
    let result = |id, parent, tool| {
        json!({
            "type":"user","uuid":id,"parentUuid":parent,"sessionId":SID_A,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":tool,"content":"ok"}]}
        })
    };
    write_jsonl(
        &project,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "run two tools"),
            call(MSG_2, "tool1"),
            call(MSG_3, "tool2"),
            result(MSG_4, MSG_2, "tool1"),
            result(MSG_5, MSG_3, "tool2"),
            assistant_entry(MSG_6, Some(MSG_5), SID_A, "complete"),
        ],
    );
    let messages = store
        .get_session_messages(SID_A, SessionQuery::default())
        .unwrap();
    assert_eq!(
        messages.iter().map(|m| m.uuid.as_str()).collect::<Vec<_>>(),
        [MSG_1, MSG_2, MSG_3, MSG_4, MSG_5, MSG_6]
    );
    let fork = store
        .fork_session(SID_A, ForkSessionOptions::default())
        .unwrap();
    let copied = store
        .get_session_messages(&fork.session_id, SessionQuery::default())
        .unwrap();
    assert_eq!(copied.len(), messages.len());
    assert_eq!(copied[2].parent_uuid, Some(copied[0].uuid.clone()));
    assert_eq!(copied[3].parent_uuid, Some(copied[1].uuid.clone()));
    assert_eq!(copied[4].parent_uuid, Some(copied[2].uuid.clone()));
    for (msg, original) in copied.iter().zip(messages) {
        assert_eq!(msg.message, original.message);
    }
}

#[test]
fn history_and_fork_prefer_direct_parallel_results_and_order_calls_by_time() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("parallel");
    let call = |id, tool, second| {
        json!({"type":"assistant","uuid":id,"parentUuid":MSG_1,
            "timestamp":format!("2026-03-15T10:00:0{second}.000Z"),
            "message":{"role":"assistant","id":"shared","content":[{"type":"tool_use","id":tool}]}})
    };
    let result = |id, parent, tool, content| {
        json!({"type":"user","uuid":id,"parentUuid":parent,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":tool,"content":content}]}})
    };
    let mut rows = [
        user_entry(MSG_1, None, SID_A, "run"),
        call(MSG_2, "a0", 1),
        call(MSG_3, "a2", 3),
        call(MSG_4, "a1", 2),
        result(MSG_5, MSG_1, "a1", "stale"),
        result(MSG_6, MSG_4, "a1", "direct"),
        result("b", MSG_3, "a2", "other"),
        result("c", MSG_2, "a0", "main"),
        assistant_entry("d", Some("c"), SID_A, "done"),
    ];
    for chained in [false, true] {
        // Some CLI versions chain the blocks of one response even when the
        // file records a later block before its parent.
        if chained {
            rows[2]["parentUuid"] = json!(MSG_4);
            rows[3]["parentUuid"] = json!(MSG_2);
        }
        write_jsonl(&project, SID_A, &rows);
        let fork = store
            .fork_session(SID_A, ForkSessionOptions::default())
            .unwrap();
        for id in [SID_A, &fork.session_id] {
            let messages = store
                .get_session_messages(id, SessionQuery::default())
                .unwrap();
            assert_eq!(messages.len(), 8);
            let blocks = messages
                .iter()
                .map(|m| &m.message["content"][0])
                .collect::<Vec<_>>();
            assert_eq!(
                blocks
                    .iter()
                    .filter_map(|b| b["id"].as_str())
                    .collect::<Vec<_>>(),
                ["a0", "a1", "a2"]
            );
            assert_eq!(
                blocks
                    .iter()
                    .filter_map(|b| b["content"].as_str())
                    .collect::<Vec<_>>(),
                ["direct", "other", "main"]
            );
        }
        let jsonl = fs::read_to_string(project.join(format!("{}.jsonl", fork.session_id))).unwrap();
        assert!(!jsonl.contains("stale"));
        assert!(jsonl.find(r#""id":"a2""#).unwrap() < jsonl.find(r#""id":"a1""#).unwrap());
        rows.swap(4, 5);
    }
}

#[test]
fn history_and_fork_prefer_the_result_on_the_active_branch() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("parallel");
    let result = |uuid, parent, content| {
        json!({
            "type":"user","uuid":uuid,"parentUuid":parent,"sessionId":SID_A,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":content}]}
        })
    };
    write_jsonl(
        &project,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "run"),
            json!({"type":"assistant","uuid":MSG_2,"parentUuid":MSG_1,
            "message":{"role":"assistant","id":"call","content":[
                {"type":"tool_use","id":"t"},{"type":"tool_use","id":"second"}
            ]}}),
            result(MSG_3, MSG_1, "abandoned"),
            result(MSG_4, MSG_2, "active"),
            json!({"type":"user","uuid":MSG_5,"parentUuid":MSG_1,"sessionId":SID_A,
            "message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"t","content":"another duplicate"},
                {"type":"tool_result","tool_use_id":"second","content":"missing"}
            ]}}),
            assistant_entry(MSG_6, Some(MSG_4), SID_A, "done"),
        ],
    );
    let fork = store
        .fork_session(SID_A, ForkSessionOptions::default())
        .unwrap();
    for id in [SID_A, &fork.session_id] {
        let messages = store
            .get_session_messages(id, SessionQuery::default())
            .unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[2].message["content"][0]["content"], "active");
        assert_eq!(
            messages[3].message["content"],
            json!([
                {"type":"tool_result","tool_use_id":"second","content":"missing"}
            ])
        );
    }
    let jsonl = fs::read_to_string(project.join(format!("{}.jsonl", fork.session_id))).unwrap();
    assert_eq!(jsonl.matches("tool_result").count(), 2);
}

#[test]
fn rename_session_appends_protocol_entry_last_value_wins_and_preserves_original() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    let path = write_jsonl(
        &proj,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "Initial prompt"),
            assistant_entry(MSG_2, Some(MSG_1), SID_A, "Initial reply"),
            json!({ "type": "tag", "tag": "existing", "sessionId": SID_A }),
        ],
    );
    let original_bytes = fs::read(&path).unwrap();

    // Accepts uppercase canonical UUID and trims whitespace around title.
    store
        .rename_session(&SID_A.to_ascii_uppercase(), "  First Title  ", None)
        .unwrap();
    let after_first = fs::read(&path).unwrap();
    assert!(after_first.starts_with(&original_bytes));
    let appended = std::str::from_utf8(&after_first[original_bytes.len()..]).unwrap();
    assert!(appended.ends_with('\n'));
    assert_eq!(appended.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(appended.trim_end()).unwrap(),
        json!({
            "type": "custom-title",
            "customTitle": "First Title",
            "sessionId": SID_A,
        })
    );

    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info.custom_title.as_deref(), Some("First Title"));
    assert_eq!(info.summary, "First Title");
    assert_eq!(info.tag.as_deref(), Some("existing"));

    // Conversation messages remain intact.
    let msgs = store
        .get_session_messages(SID_A, SessionQuery::default())
        .unwrap();
    assert_eq!(
        msgs.iter()
            .filter_map(SessionMessage::text)
            .collect::<Vec<_>>(),
        ["Initial prompt", "Initial reply"]
    );

    // Subsequent rename appends again and last value wins; JSON-special chars stay on one line.
    store
        .rename_session(SID_A, "Second \"Quoted\" \\ 标题\nLine 2", None)
        .unwrap();
    let after_second = fs::read(&path).unwrap();
    assert!(after_second.starts_with(&after_first));
    let second_appended = std::str::from_utf8(&after_second[after_first.len()..]).unwrap();
    assert_eq!(second_appended.lines().count(), 1);
    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(
        info.custom_title.as_deref(),
        Some("Second \"Quoted\" \\ 标题\nLine 2")
    );
    assert_eq!(info.summary, "Second \"Quoted\" \\ 标题\nLine 2");

    let listed = store.list_sessions(SessionQuery::default()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].custom_title.as_deref(),
        Some("Second \"Quoted\" \\ 标题\nLine 2")
    );
}

#[test]
fn tag_session_sets_updates_clears_sanitizes_and_preserves_original() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    let path = write_jsonl(
        &proj,
        SID_A,
        &[
            user_entry(MSG_1, None, SID_A, "Tag test prompt"),
            json!({ "type": "custom-title", "customTitle": "Pinned", "sessionId": SID_A }),
        ],
    );
    let original_bytes = fs::read(&path).unwrap();

    // Sanitizes invisible Unicode format/bidi characters and trims whitespace.
    store
        .tag_session(SID_A, Some("  \u{200B}backend\u{FEFF}\u{202E}  "), None)
        .unwrap();
    let after_set = fs::read(&path).unwrap();
    assert!(after_set.starts_with(&original_bytes));
    let appended = std::str::from_utf8(&after_set[original_bytes.len()..]).unwrap();
    assert!(appended.ends_with('\n'));
    assert_eq!(
        serde_json::from_str::<Value>(appended.trim_end()).unwrap(),
        json!({
            "type": "tag",
            "tag": "backend",
            "sessionId": SID_A,
        })
    );
    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info.tag.as_deref(), Some("backend"));
    assert_eq!(info.custom_title.as_deref(), Some("Pinned"));

    // Last tag wins.
    store
        .tag_session(SID_A, Some("release/v2 🚀"), None)
        .unwrap();
    let after_update = fs::read(&path).unwrap();
    assert!(after_update.starts_with(&after_set));
    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info.tag.as_deref(), Some("release/v2 🚀"));

    // Passing None clears the tag by appending {"type":"tag","tag":"","sessionId":...}.
    store.tag_session(SID_A, None, None).unwrap();
    let after_clear = fs::read(&path).unwrap();
    assert!(after_clear.starts_with(&after_update));
    let cleared_line = std::str::from_utf8(&after_clear[after_update.len()..]).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(cleared_line.trim_end()).unwrap(),
        json!({
            "type": "tag",
            "tag": "",
            "sessionId": SID_A,
        })
    );
    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info.tag, None);
    assert_eq!(info.custom_title.as_deref(), Some("Pinned"));

    // Re-tagging after clear works and preserves all earlier bytes.
    store.tag_session(SID_A, Some("re-tagged"), None).unwrap();
    let after_retag = fs::read(&path).unwrap();
    assert!(after_retag.starts_with(&after_clear));
    let info = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info.tag.as_deref(), Some("re-tagged"));
}

#[test]
fn rename_and_tag_handle_missing_trailing_newline_and_large_transcript() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");
    fs::create_dir_all(&proj).unwrap();

    // Small transcript without trailing newline.
    let path_a = proj.join(format!("{SID_A}.jsonl"));
    let raw_a = serde_json::to_string(&user_entry(MSG_1, None, SID_A, "No newline")).unwrap();
    assert!(!raw_a.ends_with('\n'));
    fs::write(&path_a, &raw_a).unwrap();

    store
        .rename_session(SID_A, "After No Newline", None)
        .unwrap();
    let bytes_a = fs::read(&path_a).unwrap();
    assert!(bytes_a.starts_with(raw_a.as_bytes()));
    assert_eq!(bytes_a[raw_a.len()], b'\n');

    // Follow-up tag appends cleanly without inserting an extra blank line.
    store.tag_session(SID_A, Some("clean"), None).unwrap();
    let content_a = fs::read_to_string(&path_a).unwrap();
    assert!(content_a.ends_with('\n'));
    let parsed_lines: Vec<Value> = content_a
        .lines()
        .map(|line| {
            assert!(!line.is_empty(), "unexpected blank line in JSONL");
            serde_json::from_str(line).unwrap()
        })
        .collect();
    assert_eq!(parsed_lines.len(), 3);

    let info_a = store.get_session_info(SID_A, None).unwrap().unwrap();
    assert_eq!(info_a.custom_title.as_deref(), Some("After No Newline"));
    assert_eq!(info_a.tag.as_deref(), Some("clean"));
    let msgs_a = store
        .get_session_messages(SID_A, SessionQuery::default())
        .unwrap();
    assert_eq!(msgs_a.len(), 1);
    assert_eq!(msgs_a[0].text(), Some("No newline"));

    // Large transcript (> 2 * METADATA_WINDOW) without trailing newline.
    let mut large_lines = vec![user_entry(MSG_1, None, SID_B, "Large start")];
    let padding = "x".repeat(4_096);
    for i in 0..45 {
        large_lines.push(json!({
            "type": "progress",
            "uuid": format!("bbbbbbbb-bbbb-4bbb-8bbb-{i:012}"),
            "parentUuid": MSG_1,
            "data": padding,
        }));
    }
    let path_b = write_jsonl(&proj, SID_B, &large_lines);
    let mut raw_b = fs::read(&path_b).unwrap();
    assert_eq!(raw_b.pop(), Some(b'\n'));
    fs::write(&path_b, &raw_b).unwrap();
    assert!(raw_b.len() > 2 * transcript::METADATA_WINDOW);

    store.rename_session(SID_B, "Large Renamed", None).unwrap();
    store.tag_session(SID_B, Some("large-tag"), None).unwrap();
    let info_b = store.get_session_info(SID_B, None).unwrap().unwrap();
    assert_eq!(info_b.first_prompt.as_deref(), Some("Large start"));
    assert_eq!(info_b.custom_title.as_deref(), Some("Large Renamed"));
    assert_eq!(info_b.tag.as_deref(), Some("large-tag"));

    store.tag_session(SID_B, None, None).unwrap();
    let info_b = store.get_session_info(SID_B, None).unwrap().unwrap();
    assert_eq!(info_b.custom_title.as_deref(), Some("Large Renamed"));
    assert_eq!(info_b.tag, None);
    assert!(fs::read(&path_b).unwrap().starts_with(&raw_b));
}

#[test]
fn rename_and_tag_validate_inputs_missing_ambiguous_empty_corrupt_and_directory_scope() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let workdir_a = tmp.path().join("alpha");
    let workdir_b = tmp.path().join("beta");
    fs::create_dir_all(&workdir_a).unwrap();
    fs::create_dir_all(&workdir_b).unwrap();

    let norm_a = normalize_directory(&workdir_a).unwrap();
    let norm_b = normalize_directory(&workdir_b).unwrap();
    let proj_a = store.projects_dir().join(sanitize_path_str(&norm_a));
    let proj_b = store.projects_dir().join(sanitize_path_str(&norm_b));

    let mut a = user_entry(MSG_1, None, SID_A, "Hi A");
    let mut b = user_entry(MSG_2, None, SID_A, "Hi B");
    a["cwd"] = json!(norm_a);
    b["cwd"] = json!(norm_b);
    let transcript_a = write_jsonl(&proj_a, SID_A, &[a]);
    let transcript_b = write_jsonl(&proj_b, SID_A, &[b]);
    let orig_a = fs::read(&transcript_a).unwrap();
    let orig_b = fs::read(&transcript_b).unwrap();

    // Validation: empty/whitespace titles and tags (including invisible-only Unicode).
    for bad_title in ["", "   ", "\t\r\n"] {
        assert!(matches!(
            store.rename_session(SID_A, bad_title, Some(&workdir_a)),
            Err(Error::InvalidOption(_))
        ));
    }
    for bad_tag in ["", "   ", "\t\n", "\u{200B}\u{FEFF}\u{202E}\u{E000}"] {
        assert!(matches!(
            store.tag_session(SID_A, Some(bad_tag), Some(&workdir_a)),
            Err(Error::InvalidOption(_))
        ));
    }

    // Validation: invalid/traversal session IDs and empty directory.
    for bad_id in [
        "../escape",
        r"..\escape",
        "not-a-uuid",
        &format!("{SID_A}.jsonl"),
    ] {
        assert!(matches!(
            store.rename_session(bad_id, "Valid", None),
            Err(Error::InvalidOption(_))
        ));
        assert!(matches!(
            store.tag_session(bad_id, Some("valid"), None),
            Err(Error::InvalidOption(_))
        ));
        assert!(matches!(
            store.tag_session(bad_id, None, None),
            Err(Error::InvalidOption(_))
        ));
    }
    assert!(matches!(
        store.rename_session(SID_A, "Valid", Some(Path::new(""))),
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        store.tag_session(SID_A, Some("valid"), Some(Path::new(""))),
        Err(Error::InvalidOption(_))
    ));

    // Missing session returns NotFound.
    assert!(matches!(
        store.rename_session(SID_C, "Missing", None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert!(matches!(
        store.tag_session(SID_C, Some("missing"), None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));

    // Empty 0-byte stub transcript returns NotFound and remains empty.
    let empty_stub = proj_a.join(format!("{SID_C}.jsonl"));
    fs::write(&empty_stub, "").unwrap();
    assert!(matches!(
        store.rename_session(SID_C, "Title", None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert!(matches!(
        store.tag_session(SID_C, Some("tag"), None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert_eq!(fs::read(&empty_stub).unwrap(), b"");

    // Corrupt JSONL transcript fails visibly and is not mutated.
    let corrupt_path = proj_a.join(format!("{SID_B}.jsonl"));
    let corrupt_bytes = b"{\"type\":\"user\"}\n{corrupt\n";
    fs::write(&corrupt_path, corrupt_bytes).unwrap();
    assert!(matches!(
        store.rename_session(SID_B, "Title", None),
        Err(Error::Json { line: 2, .. })
    ));
    assert!(matches!(
        store.tag_session(SID_B, Some("tag"), None),
        Err(Error::Json { line: 2, .. })
    ));
    assert_eq!(fs::read(&corrupt_path).unwrap(), corrupt_bytes);
    fs::remove_file(&corrupt_path).unwrap();

    // Ambiguous session ID across two projects fails without modifying either file.
    assert!(matches!(
        store.rename_session(SID_A, "Ambiguous", None),
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        store.tag_session(SID_A, Some("ambiguous"), None),
        Err(Error::InvalidOption(_))
    ));
    assert_eq!(fs::read(&transcript_a).unwrap(), orig_a);
    assert_eq!(fs::read(&transcript_b).unwrap(), orig_b);

    // Directory-scoped mutation updates only the matching project's transcript.
    store
        .rename_session(SID_A, "Alpha Only", Some(&workdir_a))
        .unwrap();
    store
        .tag_session(SID_A, Some("alpha-tag"), Some(&workdir_a))
        .unwrap();
    let info_a = store
        .get_session_info(SID_A, Some(&workdir_a))
        .unwrap()
        .unwrap();
    assert_eq!(info_a.custom_title.as_deref(), Some("Alpha Only"));
    assert_eq!(info_a.tag.as_deref(), Some("alpha-tag"));
    assert_eq!(fs::read(&transcript_b).unwrap(), orig_b);

    // Exact sanitized-name collision (a-b vs a_b) refuses mutation for the wrong directory.
    let repo = tmp.path().join("a-b");
    let other = tmp.path().join("a_b");
    let norm_repo = normalize_directory(&repo).unwrap();
    let shared_name = sanitize_path_str(&norm_repo);
    assert_eq!(
        shared_name,
        sanitize_path_str(&normalize_directory(&other).unwrap())
    );
    let mut entry = user_entry(MSG_3, None, SID_B, "private");
    entry["cwd"] = json!(norm_repo);
    let collision_path = write_jsonl(&store.projects_dir().join(shared_name), SID_B, &[entry]);
    let collision_orig = fs::read(&collision_path).unwrap();
    assert!(matches!(
        store.rename_session(SID_B, "Wrong", Some(&other)),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert!(matches!(
        store.tag_session(SID_B, Some("wrong"), Some(&other)),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert_eq!(fs::read(&collision_path).unwrap(), collision_orig);
}

#[test]
fn rename_and_tag_refuse_symlinks_and_report_io_failures() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo-proj");

    // Read-only transcript produces a visible I/O error without mutating contents.
    let ro_path = write_jsonl(&proj, SID_C, &[user_entry(MSG_3, None, SID_C, "Read only")]);
    let ro_bytes = fs::read(&ro_path).unwrap();
    let orig_perms = fs::metadata(&ro_path).unwrap().permissions();
    let mut ro_perms = orig_perms.clone();
    ro_perms.set_readonly(true);
    fs::set_permissions(&ro_path, ro_perms).unwrap();

    let rename_ro = store.rename_session(SID_C, "Should Fail", None);
    let tag_ro = store.tag_session(SID_C, Some("should-fail"), None);

    fs::set_permissions(&ro_path, orig_perms).unwrap();

    #[cfg(windows)]
    {
        assert!(matches!(rename_ro, Err(Error::Io(_))));
        assert!(matches!(tag_ro, Err(Error::Io(_))));
        assert_eq!(fs::read(&ro_path).unwrap(), ro_bytes);
    }
    #[cfg(not(windows))]
    {
        if rename_ro.is_err() || tag_ro.is_err() {
            assert!(matches!(rename_ro, Err(Error::Io(_))));
            assert!(matches!(tag_ro, Err(Error::Io(_))));
            assert_eq!(fs::read(&ro_path).unwrap(), ro_bytes);
        }
    }

    // Symlink transcript file must be rejected and target left untouched.
    let outside = tmp.path().join("outside-target.jsonl");
    let outside_content = format!("{}\n", user_entry(MSG_1, None, SID_A, "secret"));
    fs::write(&outside, &outside_content).unwrap();
    let link = proj.join(format!("{SID_A}.jsonl"));

    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&outside, &link);
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_file(&outside, &link);

    if let Err(err) = link_res {
        if err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("unexpected symlink error: {err}");
    }

    assert!(matches!(
        store.rename_session(SID_A, "Escaped", None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert!(matches!(
        store.tag_session(SID_A, Some("escaped"), None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert_eq!(fs::read_to_string(&outside).unwrap(), outside_content);

    // Symlink project directory must not be traversed or mutated.
    let workdir = tmp.path().join("linked-repo");
    fs::create_dir_all(&workdir).unwrap();
    let norm = normalize_directory(&workdir).unwrap();
    let outside_proj = tmp.path().join("outside-proj");
    let mut entry = user_entry(MSG_2, None, SID_B, "outside proj");
    entry["cwd"] = json!(norm);
    let outside_transcript = write_jsonl(&outside_proj, SID_B, &[entry]);
    let outside_proj_bytes = fs::read(&outside_transcript).unwrap();
    let linked_proj = store.projects_dir().join(sanitize_path_str(&norm));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_proj, &linked_proj).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&outside_proj, &linked_proj).unwrap();

    assert!(matches!(
        store.rename_session(SID_B, "Escaped Dir", Some(&workdir)),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert!(matches!(
        store.tag_session(SID_B, Some("escaped-dir"), Some(&workdir)),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert!(matches!(
        store.rename_session(SID_B, "Unscoped Escaped", None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert!(matches!(
        store.tag_session(SID_B, Some("unscoped-escaped"), None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert_eq!(fs::read(&outside_transcript).unwrap(), outside_proj_bytes);

    // Symlink projects root must be rejected.
    let root_tmp = TempDir::new().unwrap();
    let root_store = SessionStore::new(root_tmp.path());
    let real_projects = root_tmp.path().join("real-projects");
    let real_transcript = write_jsonl(
        &real_projects.join("demo"),
        SID_B,
        &[user_entry(MSG_2, None, SID_B, "root link")],
    );
    let real_bytes = fs::read(&real_transcript).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_projects, root_store.projects_dir()).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&real_projects, root_store.projects_dir()).unwrap();

    assert!(matches!(
        root_store.rename_session(SID_B, "Root Link", None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert!(matches!(
        root_store.tag_session(SID_B, Some("root-link"), None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert_eq!(fs::read(&real_transcript).unwrap(), real_bytes);
}

#[test]
fn local_subagents_list_and_reconstruct_sidechain_history_with_pagination() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let workdir = tmp.path().join("repo");
    fs::create_dir_all(&workdir).unwrap();
    let norm = normalize_directory(&workdir).unwrap();
    let proj = store.projects_dir().join(sanitize_path_str(&norm));

    let mut main_user = user_entry(MSG_1, None, SID_A, "Main prompt");
    main_user["cwd"] = json!(norm);
    let mut main_sidechain = assistant_entry(MSG_2, Some(MSG_1), SID_A, "Leaked sidechain");
    main_sidechain["isSidechain"] = json!(true);
    write_jsonl(&proj, SID_A, &[main_user, main_sidechain]);

    // No sibling directory yet -> empty subagent list and NotFound for specific agent.
    assert!(
        store
            .list_subagents(SID_A, Some(&workdir))
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        store.get_subagent_messages(SID_A, "alpha", SessionQuery::default().directory(&workdir)),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));

    let subagents = proj.join(SID_A).join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    // Ignored files must not show up in list_subagents.
    fs::write(subagents.join("notes.txt"), "ignore\n").unwrap();
    fs::write(subagents.join("agent-.jsonl"), "{}\n").unwrap();
    fs::write(subagents.join("other.jsonl"), "{}\n").unwrap();
    fs::create_dir_all(subagents.join("agent-dir.jsonl")).unwrap();

    let sub_user = |uuid: &str, parent: Option<&str>, text: &str| {
        json!({
            "type": "user",
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": SID_A,
            "isSidechain": true,
            "teamName": "review",
            "timestamp": "2026-03-15T10:05:00.000Z",
            "message": { "role": "user", "content": text }
        })
    };
    let sub_assistant = |uuid: &str, parent: Option<&str>, text: &str| {
        json!({
            "type": "assistant",
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": SID_A,
            "isSidechain": true,
            "teamName": "review",
            "timestamp": "2026-03-15T10:05:05.000Z",
            "message": { "role": "assistant", "content": [{"type": "text", "text": text}] }
        })
    };

    // Subagent beta: sidechain messages with progress, meta, abandoned branch, and parallel tools.
    let tool_1 = "dddddddd-dddd-4ddd-8ddd-ddddddddddd1";
    let tool_2 = "dddddddd-dddd-4ddd-8ddd-ddddddddddd2";
    let res_1 = "dddddddd-dddd-4ddd-8ddd-ddddddddddd3";
    let res_2 = "dddddddd-dddd-4ddd-8ddd-ddddddddddd4";
    write_jsonl(
        &subagents,
        "agent-beta_1",
        &[
            sub_user(
                MSG_1,
                Some("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee"),
                "Subagent task",
            ),
            json!({
                "type": "progress",
                "uuid": MSG_2,
                "parentUuid": MSG_1,
                "sessionId": SID_A,
                "isSidechain": true,
            }),
            sub_assistant(MSG_3, Some(MSG_2), "Abandoned branch"),
            json!({
                "type": "user",
                "uuid": MSG_4,
                "parentUuid": MSG_2,
                "sessionId": SID_A,
                "isSidechain": true,
                "isMeta": true,
                "message": { "role": "user", "content": "hidden meta" }
            }),
            json!({
                "type": "assistant",
                "uuid": tool_1,
                "parentUuid": MSG_4,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": {
                    "role": "assistant",
                    "id": "sub-shared",
                    "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]
                }
            }),
            json!({
                "type": "assistant",
                "uuid": tool_2,
                "parentUuid": MSG_4,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": {
                    "role": "assistant",
                    "id": "sub-shared",
                    "content": [{"type": "tool_use", "id": "t2", "name": "Grep", "input": {}}]
                }
            }),
            json!({
                "type": "user",
                "uuid": res_1,
                "parentUuid": tool_1,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": {
                    "role": "user",
                    "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "r1"}]
                }
            }),
            json!({
                "type": "user",
                "uuid": res_2,
                "parentUuid": tool_2,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": {
                    "role": "user",
                    "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "r2"}]
                }
            }),
            sub_assistant(MSG_6, Some(res_2), "Subagent done"),
        ],
    );
    write_jsonl(
        &subagents,
        "agent-alpha",
        &[
            sub_user(MSG_1, None, "Before compact"),
            json!({
                "type": "system",
                "subtype": "compact_boundary",
                "uuid": MSG_2,
                "parentUuid": null,
                "logicalParentUuid": MSG_1,
                "sessionId": SID_A,
                "isSidechain": true,
            }),
            json!({
                "type": "user",
                "uuid": MSG_3,
                "parentUuid": MSG_2,
                "sessionId": SID_A,
                "isSidechain": true,
                "isCompactSummary": true,
                "message": { "role": "user", "content": "Compact summary" }
            }),
            sub_assistant(MSG_4, Some(MSG_3), "After compact"),
        ],
    );

    assert_eq!(
        store.list_subagents(SID_A, Some(&workdir)).unwrap(),
        vec!["alpha", "beta_1"]
    );

    // Main conversation must still exclude sidechain entries.
    let main_msgs = store
        .get_session_messages(SID_A, SessionQuery::default().directory(&workdir))
        .unwrap();
    assert_eq!(main_msgs.len(), 1);
    assert_eq!(main_msgs[0].text(), Some("Main prompt"));

    // Subagent beta recovers full chain including parallel tool calls and results.
    let beta_msgs = store
        .get_subagent_messages(SID_A, "beta_1", SessionQuery::default().directory(&workdir))
        .unwrap();
    let beta_ids: Vec<&str> = beta_msgs.iter().map(|m| m.uuid.as_str()).collect();
    assert_eq!(beta_ids, vec![MSG_1, tool_1, tool_2, res_1, res_2, MSG_6]);
    assert_eq!(beta_msgs[0].session_id, SID_A);
    assert_eq!(beta_msgs[0].text(), Some("Subagent task"));
    assert_eq!(beta_msgs.last().unwrap().text(), Some("Subagent done"));

    // Pagination applies to visible subagent messages.
    let paged = store
        .get_subagent_messages(
            SID_A,
            "beta_1",
            SessionQuery::default()
                .directory(&workdir)
                .offset(1)
                .limit(2),
        )
        .unwrap();
    assert_eq!(
        paged.iter().map(|m| m.uuid.as_str()).collect::<Vec<_>>(),
        vec![tool_1, tool_2]
    );

    // Subagent alpha respects compact_boundary while keeping isCompactSummary visible.
    let alpha_msgs = store
        .get_subagent_messages(SID_A, "alpha", SessionQuery::default().directory(&workdir))
        .unwrap();
    assert_eq!(alpha_msgs.len(), 2);
    assert_eq!(alpha_msgs[0].uuid, MSG_3);
    assert_eq!(alpha_msgs[0].text(), Some("Compact summary"));
    assert_eq!(alpha_msgs[1].uuid, MSG_4);
    assert_eq!(alpha_msgs[1].text(), Some("After compact"));
}

#[test]
fn local_subagents_reject_unsafe_ids_corrupt_files_and_symlinks() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo");
    write_jsonl(&proj, SID_A, &[user_entry(MSG_1, None, SID_A, "Main")]);

    let subagents = proj.join(SID_A).join("subagents");
    fs::create_dir_all(&subagents).unwrap();

    for bad_id in [
        "",
        "../escape",
        r"..\escape",
        "a/b",
        r"a\b",
        "demo.jsonl",
        ".hidden",
        "with space",
    ] {
        assert!(matches!(
            store.get_subagent_messages(SID_A, bad_id, SessionQuery::default()),
            Err(Error::InvalidOption(_))
        ));
    }

    // Corrupt JSONL and cyclic parentUuid fail visibly.
    fs::write(subagents.join("agent-corrupt.jsonl"), "{bad json\n").unwrap();
    assert!(matches!(
        store.get_subagent_messages(SID_A, "corrupt", SessionQuery::default()),
        Err(Error::Json { line: 1, .. })
    ));
    write_jsonl(
        &subagents,
        "agent-cycle",
        &[
            json!({
                "type": "user",
                "uuid": MSG_1,
                "parentUuid": MSG_2,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": { "role": "user", "content": "a" }
            }),
            json!({
                "type": "assistant",
                "uuid": MSG_2,
                "parentUuid": MSG_1,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": { "role": "assistant", "content": "b" }
            }),
        ],
    );
    assert!(matches!(
        store.get_subagent_messages(SID_A, "cycle", SessionQuery::default()),
        Err(Error::Protocol(_))
    ));

    // Symlinked subagent transcript is skipped on list and rejected on direct read.
    let outside_file = tmp.path().join("outside-subagent.jsonl");
    fs::write(
        &outside_file,
        format!("{}\n", user_entry(MSG_1, None, SID_A, "secret")),
    )
    .unwrap();
    let link_file = subagents.join("agent-linked.jsonl");
    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&outside_file, &link_file);
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_file(&outside_file, &link_file);
    if let Err(err) = link_res {
        if err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("unexpected symlink error: {err}");
    }
    let listed = store.list_subagents(SID_A, None).unwrap();
    assert!(!listed.iter().any(|id| id == "linked"));
    assert!(matches!(
        store.get_subagent_messages(SID_A, "linked", SessionQuery::default()),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));

    // Symlinked subagents directory blocks both listing and reading.
    write_jsonl(&proj, SID_B, &[user_entry(MSG_1, None, SID_B, "B")]);
    let outside_dir = tmp.path().join("outside-subagents");
    write_jsonl(
        &outside_dir,
        "agent-secret",
        &[user_entry(MSG_2, None, SID_B, "secret")],
    );
    fs::create_dir_all(proj.join(SID_B)).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_dir, proj.join(SID_B).join("subagents")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&outside_dir, proj.join(SID_B).join("subagents")).unwrap();
    assert!(matches!(
        store.list_subagents(SID_B, None),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    assert!(matches!(
        store.get_subagent_messages(SID_B, "secret", SessionQuery::default()),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
}

#[tokio::test]
async fn external_store_batch_keys_and_minimal_adapter_support() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("workspace");
    fs::create_dir_all(&repo).unwrap();

    // SessionKey subagent helpers validate IDs and subpaths strictly.
    let main_key = SessionKey::new(&repo, SID_A).unwrap();
    assert_eq!(main_key.agent_id().unwrap(), None);
    let sub_key = SessionKey::subagent(&repo, SID_A, "worker-1").unwrap();
    assert_eq!(sub_key.subpath.as_deref(), Some("subagents/agent-worker-1"));
    assert_eq!(sub_key.agent_id().unwrap(), Some("worker-1"));
    assert!(SessionKey::subagent(&repo, SID_A, "../escape").is_err());
    let tampered = SessionKey {
        subpath: Some("subagents/agent-../../escape".into()),
        ..main_key.clone()
    };
    assert!(matches!(tampered.agent_id(), Err(Error::Protocol(_))));

    // InMemorySessionStore::append_batch is atomic across batches and deduplicates UUIDs.
    let store = Arc::new(InMemorySessionStore::new());
    let bad_batches = vec![
        SessionAppendBatch::new(main_key.clone(), vec![user_entry(MSG_1, None, SID_A, "ok")]),
        SessionAppendBatch::new(sub_key.clone(), vec![json!("not-an-object")]),
    ];
    assert!(matches!(
        store.append_batch(&bad_batches).await,
        Err(Error::Protocol(_))
    ));
    assert!(store.load(&main_key).await.unwrap().is_none());

    let manager = ExternalSessionManager::new(store.clone());
    manager
        .append_batch(&[
            SessionAppendBatch::new(
                main_key.clone(),
                vec![
                    user_entry(MSG_1, None, SID_A, "First"),
                    json!({"type": "tag", "tag": "t1", "sessionId": SID_A}),
                ],
            ),
            SessionAppendBatch::new(
                main_key.clone(),
                vec![
                    user_entry(MSG_1, None, SID_A, "Duplicate ignored"),
                    json!({"type": "tag", "tag": "t2", "sessionId": SID_A}),
                ],
            ),
            SessionAppendBatch::new(
                sub_key.clone(),
                vec![json!({
                    "type": "user",
                    "uuid": MSG_2,
                    "parentUuid": null,
                    "sessionId": SID_A,
                    "isSidechain": true,
                    "message": { "role": "user", "content": "Subagent prompt" }
                })],
            ),
        ])
        .await
        .unwrap();
    assert_eq!(
        store.list_projects().await.unwrap(),
        vec![main_key.project_key.clone()]
    );
    assert!(store.stat(&main_key).await.unwrap().is_some());
    let rows = store.load(&main_key).await.unwrap().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["message"]["content"], "First");
    assert_eq!(rows[2]["tag"], "t2");

    // Minimal store implementing only append + load still supports scoped management.
    struct MinimalStore {
        inner: InMemorySessionStore,
    }
    impl ExternalSessionStore for MinimalStore {
        fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
            self.inner.append(key, entries)
        }
        fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
            self.inner.load(key)
        }
    }
    let minimal = Arc::new(MinimalStore {
        inner: InMemorySessionStore::new(),
    });
    let minimal_mgr = ExternalSessionManager::new(minimal.clone());
    let mut entry = user_entry(MSG_1, None, SID_A, "Minimal prompt");
    entry["cwd"] = json!(normalize_directory(&repo).unwrap());
    minimal_mgr
        .append_batch(&[SessionAppendBatch::new(main_key.clone(), vec![entry])])
        .await
        .unwrap();
    let info = minimal_mgr
        .get_session_info(SID_A, Some(&repo))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.first_prompt.as_deref(), Some("Minimal prompt"));
    assert_eq!(info.last_modified, info.created_at.unwrap());
    minimal_mgr
        .rename_session(SID_A, "Minimal Renamed", Some(&repo))
        .await
        .unwrap();
    let renamed = minimal_mgr
        .get_session_info(SID_A, Some(&repo))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.custom_title.as_deref(), Some("Minimal Renamed"));
    // Unscoped list requires list_projects and fails with redacted SessionStore error.
    assert!(matches!(
        minimal_mgr.list_sessions(SessionQuery::default()).await,
        Err(Error::SessionStore {
            operation: "list_projects"
        })
    ));
}

#[tokio::test]
async fn compact_summary_visible_while_internal_flags_remain_filtered() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("compact-repo");
    fs::create_dir_all(&repo).unwrap();
    let norm = normalize_directory(&repo).unwrap();

    let rows = vec![
        json!({
            "type": "system",
            "subtype": "compact_boundary",
            "uuid": MSG_1,
            "parentUuid": null,
            "sessionId": SID_A,
            "cwd": norm,
            "timestamp": "2026-03-15T10:00:00.000Z"
        }),
        json!({
            "type": "user",
            "uuid": MSG_2,
            "parentUuid": MSG_1,
            "sessionId": SID_A,
            "cwd": norm,
            "timestamp": "2026-03-15T10:00:01.000Z",
            "isCompactSummary": true,
            "message": { "role": "user", "content": "Visible compact summary" }
        }),
        json!({
            "type": "user",
            "uuid": MSG_3,
            "parentUuid": MSG_2,
            "sessionId": SID_A,
            "isMeta": true,
            "isCompactSummary": true,
            "message": { "role": "user", "content": "Hidden meta summary" }
        }),
        json!({
            "type": "user",
            "uuid": MSG_4,
            "parentUuid": MSG_3,
            "sessionId": SID_A,
            "isVisibleInTranscriptOnly": true,
            "message": { "role": "user", "content": "Transcript only hidden" }
        }),
        json!({
            "type": "user",
            "uuid": MSG_5,
            "parentUuid": MSG_4,
            "sessionId": SID_A,
            "cwd": norm,
            "timestamp": "2026-03-15T10:00:02.000Z",
            "message": { "role": "user", "content": "Follow-up prompt" }
        }),
    ];

    // Local store
    let local = SessionStore::new(tmp.path());
    let proj = local.projects_dir().join(sanitize_path_str(&norm));
    write_jsonl(&proj, SID_A, &rows);
    let local_msgs = local
        .get_session_messages(SID_A, SessionQuery::default().directory(&repo))
        .unwrap();
    assert_eq!(
        local_msgs
            .iter()
            .filter_map(SessionMessage::text)
            .collect::<Vec<_>>(),
        ["Visible compact summary", "Follow-up prompt"]
    );
    let local_info = local.get_session_info(SID_A, Some(&repo)).unwrap().unwrap();
    assert_eq!(local_info.first_prompt.as_deref(), Some("Follow-up prompt"));

    // External store
    let ext_store = Arc::new(InMemorySessionStore::new());
    let key = SessionKey::new(&repo, SID_A).unwrap();
    ext_store.append(&key, &rows).await.unwrap();
    let mgr = ExternalSessionManager::new(ext_store);
    let ext_msgs = mgr
        .get_session_messages(SID_A, SessionQuery::default().directory(&repo))
        .await
        .unwrap();
    assert_eq!(
        ext_msgs
            .iter()
            .filter_map(SessionMessage::text)
            .collect::<Vec<_>>(),
        ["Visible compact summary", "Follow-up prompt"]
    );
    let ext_info = mgr
        .get_session_info(SID_A, Some(&repo))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ext_info.first_prompt.as_deref(), Some("Follow-up prompt"));
    let listed = mgr
        .list_sessions(SessionQuery::default().directory(&repo))
        .await
        .unwrap();
    assert_eq!(listed, vec![ext_info]);
}

#[test]
fn local_sessions_support_include_worktrees_toggle_and_isolation() {
    let tmp = TempDir::new().unwrap();
    let main_wt = tmp.path().join("repo-main");
    let feat_wt = tmp.path().join("repo-feat");
    let unrelated = tmp.path().join("unrelated");
    fs::create_dir_all(&main_wt).unwrap();
    fs::create_dir_all(&unrelated).unwrap();

    let run_git = |cwd: &Path, args: &[&str]| -> bool {
        Command::new("git")
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .is_ok_and(|out| out.status.success())
    };
    assert!(run_git(&main_wt, &["init"]));
    assert!(run_git(
        &main_wt,
        &["config", "user.email", "test@example.invalid"]
    ));
    assert!(run_git(&main_wt, &["config", "user.name", "Test"]));
    assert!(run_git(
        &main_wt,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "init"
        ]
    ));
    assert!(run_git(
        &main_wt,
        &["worktree", "add", "-b", "feat", feat_wt.to_str().unwrap(),],
    ));

    let store = SessionStore::new(tmp.path().join("claude-config"));
    let norm_main = normalize_directory(&main_wt).unwrap();
    let norm_feat = normalize_directory(&feat_wt).unwrap();
    let norm_other = normalize_directory(&unrelated).unwrap();

    let proj_main = store.projects_dir().join(sanitize_path_str(&norm_main));
    let proj_feat = store.projects_dir().join(sanitize_path_str(&norm_feat));
    let proj_other = store.projects_dir().join(sanitize_path_str(&norm_other));

    let mut e_main = user_entry(MSG_1, None, SID_A, "Main worktree prompt");
    e_main["cwd"] = json!(norm_main);
    let path_main = write_jsonl(&proj_main, SID_A, &[e_main]);
    File::options()
        .write(true)
        .open(&path_main)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();

    let mut e_feat = user_entry(MSG_2, None, SID_B, "Feature worktree prompt");
    e_feat["cwd"] = json!(norm_feat);
    write_jsonl(&proj_feat, SID_B, &[e_feat]);

    let mut e_other = user_entry(MSG_3, None, SID_C, "Unrelated repo prompt");
    e_other["cwd"] = json!(norm_other);
    write_jsonl(&proj_other, SID_C, &[e_other]);

    // Default include_worktrees = true finds both worktree sessions, excludes unrelated repo.
    assert!(SessionQuery::default().include_worktrees);
    let combined = store
        .list_sessions(SessionQuery::default().directory(&feat_wt))
        .unwrap();
    assert_eq!(
        combined
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec![SID_B, SID_A]
    );

    // include_worktrees(false) scopes strictly to feat_wt.
    let feat_only = store
        .list_sessions(
            SessionQuery::default()
                .directory(&feat_wt)
                .include_worktrees(false),
        )
        .unwrap();
    assert_eq!(
        feat_only
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec![SID_B]
    );

    // Single-session lookups follow include_worktrees and prefer primary directory.
    assert_eq!(
        store
            .get_session_messages(SID_A, SessionQuery::default().directory(&feat_wt))
            .unwrap()[0]
            .text(),
        Some("Main worktree prompt")
    );
    assert!(matches!(
        store.get_session_messages(
            SID_A,
            SessionQuery::default()
                .directory(&feat_wt)
                .include_worktrees(false)
        ),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound
    ));
    assert!(
        store
            .get_session_info(SID_A, Some(&feat_wt))
            .unwrap()
            .is_some()
    );

    // Read expansion never authorizes mutation in another worktree.
    assert!(
        matches!(store.delete_session(SID_A, Some(&feat_wt)),Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound)
    );
    assert!(
        store
            .get_session_info(SID_A, Some(&feat_wt))
            .unwrap()
            .is_some()
    );

    // Same UUID in primary worktree takes precedence over sibling worktree copy.
    let mut e_dup = user_entry(MSG_4, None, SID_A, "Primary worktree override");
    e_dup["cwd"] = json!(norm_feat);
    write_jsonl(&proj_feat, SID_A, &[e_dup]);
    assert_eq!(
        store
            .get_session_messages(SID_A, SessionQuery::default().directory(&feat_wt))
            .unwrap()[0]
            .text(),
        Some("Primary worktree override")
    );

    // Bare worktree stanzas are ignored by the porcelain parser.
    let parsed = parse_worktree_porcelain(
        "worktree /repo.git\nbare\n\nworktree /repo/wt1\nHEAD abc\r\n\r\nworktree /repo/wt2\n",
    );
    assert_eq!(parsed, vec!["/repo/wt1", "/repo/wt2"]);
}

#[test]
fn local_nested_subagents_sidecar_metadata_and_security() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let proj = store.projects_dir().join("demo");
    write_jsonl(&proj, SID_A, &[user_entry(MSG_1, None, SID_A, "Main")]);

    let subagents = proj.join(SID_A).join("subagents");
    let nested = subagents.join("workflows").join("run-1");
    fs::create_dir_all(&nested).unwrap();

    write_jsonl(
        &subagents,
        "agent-parent_1",
        &[json!({
            "type": "user",
            "uuid": MSG_1,
            "parentUuid": null,
            "sessionId": SID_A,
            "isSidechain": true,
            "message": { "role": "user", "content": "Parent agent task" }
        })],
    );
    fs::write(
        subagents.join("agent-parent_1.meta.json"),
        serde_json::to_string(&json!({
            "toolUseId": "toolu_root",
            "agentType": "Explore"
        }))
        .unwrap(),
    )
    .unwrap();

    write_jsonl(
        &nested,
        "agent-child_2",
        &[
            json!({
                "type": "user",
                "uuid": MSG_1,
                "parentUuid": null,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": { "role": "user", "content": "Nested child task" }
            }),
            json!({
                "type": "assistant",
                "uuid": MSG_2,
                "parentUuid": MSG_1,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": { "role": "assistant", "content": [{"type": "text", "text": "Nested done"}] }
            }),
        ],
    );
    fs::write(
        nested.join("agent-child_2.meta.json"),
        serde_json::to_string(&json!({
            "toolUseId": "toolu_nested",
            "parentAgentId": "parent_1"
        }))
        .unwrap(),
    )
    .unwrap();

    assert_eq!(
        store.list_subagents(SID_A, None).unwrap(),
        vec!["child_2", "parent_1"]
    );

    let parent_msgs = store
        .get_subagent_messages(SID_A, "parent_1", SessionQuery::default())
        .unwrap();
    assert_eq!(parent_msgs.len(), 1);
    assert_eq!(
        parent_msgs[0].parent_tool_use_id.as_deref(),
        Some("toolu_root")
    );
    assert_eq!(parent_msgs[0].parent_agent_id, None);

    let child_msgs = store
        .get_subagent_messages(SID_A, "child_2", SessionQuery::default())
        .unwrap();
    assert_eq!(child_msgs.len(), 2);
    for msg in &child_msgs {
        assert_eq!(msg.parent_tool_use_id.as_deref(), Some("toolu_nested"));
        assert_eq!(msg.parent_agent_id.as_deref(), Some("parent_1"));
    }

    // Invalid parentAgentId in .meta.json fails closed.
    fs::write(
        nested.join("agent-child_2.meta.json"),
        r#"{"toolUseId":"toolu_nested","parentAgentId":"../escape"}"#,
    )
    .unwrap();
    assert!(matches!(
        store.get_subagent_messages(SID_A, "child_2", SessionQuery::default()),
        Err(Error::Protocol(_))
    ));

    // Corrupt JSON in .meta.json surfaces redacted Error::Json.
    fs::write(nested.join("agent-child_2.meta.json"), "{bad json").unwrap();
    assert!(matches!(
        store.get_subagent_messages(SID_A, "child_2", SessionQuery::default()),
        Err(Error::Json { .. })
    ));
    fs::remove_file(nested.join("agent-child_2.meta.json")).unwrap();

    // Ambiguous duplicate agent ID across nested directories fails explicitly.
    let nested_b = subagents.join("workflows").join("run-2");
    fs::create_dir_all(&nested_b).unwrap();
    write_jsonl(
        &nested_b,
        "agent-child_2",
        &[json!({
            "type": "user",
            "uuid": MSG_3,
            "parentUuid": null,
            "sessionId": SID_A,
            "isSidechain": true,
            "message": { "role": "user", "content": "Duplicate child" }
        })],
    );
    assert!(matches!(
        store.get_subagent_messages(SID_A, "child_2", SessionQuery::default()),
        Err(Error::InvalidOption(_))
    ));
    fs::remove_dir_all(&nested_b).unwrap();

    // Symlinked .meta.json sidecar and symlinked nested subdir are rejected.
    let outside_meta = tmp.path().join("outside.meta.json");
    fs::write(&outside_meta, r#"{"toolUseId":"secret"}"#).unwrap();
    let link_meta = nested.join("agent-child_2.meta.json");
    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&outside_meta, &link_meta);
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_file(&outside_meta, &link_meta);
    if let Err(err) = link_res {
        if err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("unexpected symlink error: {err}");
    }
    assert!(matches!(
        store.get_subagent_messages(SID_A, "child_2", SessionQuery::default()),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
    fs::remove_file(&link_meta).unwrap();

    let outside_dir = tmp.path().join("outside-nested");
    write_jsonl(
        &outside_dir,
        "agent-escaped",
        &[user_entry(MSG_1, None, SID_A, "escaped")],
    );
    let link_dir = subagents.join("linked-dir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_dir, &link_dir).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&outside_dir, &link_dir).unwrap();
    assert!(
        !store
            .list_subagents(SID_A, None)
            .unwrap()
            .iter()
            .any(|id| id == "escaped")
    );
    assert!(matches!(
        store.get_subagent_messages(SID_A, "escaped", SessionQuery::default()),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput
    ));
}

#[tokio::test]
async fn external_nested_subagents_metadata_and_mirror_round_trip() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("nested-ext-repo");
    fs::create_dir_all(&repo).unwrap();
    let norm = normalize_directory(&repo).unwrap();

    // Subpath parser validates nested paths and rejects traversal/reserved/deep paths.
    let nested_sub = "subagents/workflows/run-1/agent-child_1";
    assert_eq!(subpath_to_agent_id(nested_sub).unwrap(), "child_1");
    for bad in [
        "",
        "agent-a",
        "other/agent-a",
        "subagents//agent-a",
        "subagents/../agent-a",
        "subagents/workflows/../agent-a",
        "subagents/.hidden/agent-a",
        "subagents/CON/agent-a",
        "subagents/C:/agent-a",
        r"subagents\workflows\agent-a",
        "subagents/workflows/agent-../escape",
        &format!("subagents/{}agent-a", "d/".repeat(MAX_SUBAGENT_DEPTH + 1)),
    ] {
        assert!(
            parse_subagent_subpath(bad).is_err(),
            "expected err for {bad:?}"
        );
    }

    let store = Arc::new(InMemorySessionStore::new());
    let mgr = ExternalSessionManager::new(store.clone());
    let main_key = SessionKey::new(&repo, SID_A).unwrap();
    let child_key = SessionKey {
        subpath: Some(nested_sub.into()),
        ..main_key.clone()
    };
    assert_eq!(child_key.agent_id().unwrap(), Some("child_1"));

    let mut main_entry = user_entry(MSG_1, None, SID_A, "Main prompt");
    main_entry["cwd"] = json!(norm);
    mgr.append_batch(&[
        SessionAppendBatch::new(main_key.clone(), vec![main_entry]),
        SessionAppendBatch::new(
            child_key.clone(),
            vec![
                json!({
                    "type": "agent_metadata",
                    "toolUseId": "toolu_old",
                    "parentAgentId": "old_parent"
                }),
                json!({
                    "type": "user",
                    "uuid": MSG_1,
                    "parentUuid": null,
                    "sessionId": SID_A,
                    "isSidechain": true,
                    "message": { "role": "user", "content": "Child prompt" }
                }),
                json!({
                    "type": "agent_metadata",
                    "toolUseId": "toolu_latest",
                    "parentAgentId": "parent_1",
                    "agentType": "Explore"
                }),
            ],
        ),
    ])
    .await
    .unwrap();

    assert_eq!(
        mgr.list_subagents(SID_A, Some(&repo)).await.unwrap(),
        vec!["child_1"]
    );
    let msgs = mgr
        .get_subagent_messages(SID_A, "child_1", SessionQuery::default().directory(&repo))
        .await
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].text(), Some("Child prompt"));
    assert_eq!(msgs[0].parent_tool_use_id.as_deref(), Some("toolu_latest"));
    assert_eq!(msgs[0].parent_agent_id.as_deref(), Some("parent_1"));

    // Mirror prepare restores nested subagent JSONL + .meta.json sidecar cleanly.
    let mut opts = crate::ClaudeOptions::builder()
        .cwd(&repo)
        .resume(SID_A)
        .session_store(store.clone())
        .build();
    let mirror = SessionMirror::prepare(&mut opts).await.unwrap().unwrap();
    let restore_root = opts.restore_dir.as_ref().unwrap().path().to_path_buf();
    let restored_store = SessionStore::new(&restore_root);
    assert_eq!(
        restored_store.list_subagents(SID_A, Some(&repo)).unwrap(),
        vec!["child_1"]
    );
    let restored_msgs = restored_store
        .get_subagent_messages(SID_A, "child_1", SessionQuery::default().directory(&repo))
        .unwrap();
    assert_eq!(restored_msgs.len(), 1);
    assert_eq!(
        restored_msgs[0].parent_tool_use_id.as_deref(),
        Some("toolu_latest")
    );
    assert_eq!(
        restored_msgs[0].parent_agent_id.as_deref(),
        Some("parent_1")
    );

    // Mirror parse_key accepts nested subagent paths and rejects traversal / outside paths.
    let restored_nested = restore_root
        .join("projects")
        .join(&main_key.project_key)
        .join(SID_A)
        .join("subagents")
        .join("workflows")
        .join("run-2")
        .join("agent-child_2.jsonl");
    let mut mirror = mirror;
    mirror
        .enqueue(json!({
            "filePath": restored_nested,
            "entries": [{
                "type": "user",
                "uuid": MSG_2,
                "parentUuid": null,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": { "role": "user", "content": "Mirrored nested" }
            }]
        }))
        .await
        .unwrap();
    mirror.flush().await.unwrap();
    assert_eq!(
        mgr.list_subagents(SID_A, Some(&repo)).await.unwrap(),
        vec!["child_1", "child_2"]
    );

    let traversal_path = restore_root
        .join("projects")
        .join(&main_key.project_key)
        .join(SID_A)
        .join("subagents")
        .join("..")
        .join("agent-evil.jsonl");
    assert!(matches!(
        mirror
            .enqueue(json!({
                "filePath": traversal_path,
                "entries": [{"uuid": MSG_3}]
            }))
            .await,
        Err(Error::Protocol(_))
    ));

    // Unsafe parentAgentId in external agent_metadata fails closed.
    let bad_meta_key = SessionKey {
        subpath: Some("subagents/workflows/run-3/agent-badmeta".into()),
        ..main_key.clone()
    };
    store
        .append(
            &bad_meta_key,
            &[json!({
                "type": "agent_metadata",
                "parentAgentId": "../evil"
            })],
        )
        .await
        .unwrap();
    assert!(matches!(
        mgr.get_subagent_messages(SID_A, "badmeta", SessionQuery::default().directory(&repo))
            .await,
        Err(Error::Protocol(_))
    ));
    store.delete(&bad_meta_key).await.unwrap();

    // Ambiguous duplicate agent ID across nested subkeys fails explicitly.
    let dup_key = SessionKey {
        subpath: Some("subagents/workflows/run-9/agent-child_1".into()),
        ..main_key.clone()
    };
    store
        .append(
            &dup_key,
            &[json!({
                "type": "user",
                "uuid": MSG_4,
                "sessionId": SID_A,
                "isSidechain": true,
                "message": { "role": "user", "content": "Dup" }
            })],
        )
        .await
        .unwrap();
    assert!(matches!(
        mgr.get_subagent_messages(SID_A, "child_1", SessionQuery::default().directory(&repo))
            .await,
        Err(Error::InvalidOption(_))
    ));

    // delete_session_with_subagents cleans up nested subkeys before main session.
    mgr.delete_session_with_subagents(SID_A, Some(&repo))
        .await
        .unwrap();
    assert!(store.load(&main_key).await.unwrap().is_none());
    assert!(store.list_subkeys(&main_key).await.unwrap().is_empty());
}

#[tokio::test]
async fn external_list_sessions_uses_summaries_gap_fill_and_lazy_fallback() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("summary-repo");
    fs::create_dir_all(&repo).unwrap();
    let norm = normalize_directory(&repo).unwrap();

    let sids = [
        "11111111-1111-4111-8111-111111111101",
        "11111111-1111-4111-8111-111111111102",
        "11111111-1111-4111-8111-111111111103",
        "11111111-1111-4111-8111-111111111104",
        "11111111-1111-4111-8111-111111111105",
    ];

    // fold_session_summary validates keys, latches first_prompt, updates last-wins fields.
    let k0 = SessionKey::new(&repo, sids[0]).unwrap();
    let sub_k = k0.with_subagent("worker").unwrap();
    assert!(matches!(
        fold_session_summary(None, &sub_k, &[]),
        Err(Error::InvalidOption(_))
    ));
    let mut folded = fold_session_summary(
        None,
        &k0,
        &[
            json!({
                "type": "user",
                "uuid": MSG_1,
                "sessionId": sids[0],
                "cwd": norm,
                "timestamp": "2026-03-15T10:00:00.000Z",
                "isCompactSummary": true,
                "message": { "role": "user", "content": "Compact summary skipped" }
            }),
            json!({
                "type": "user",
                "uuid": MSG_2,
                "sessionId": sids[0],
                "cwd": norm,
                "timestamp": "2026-03-15T10:00:01.000Z",
                "gitBranch": "main",
                "message": { "role": "user", "content": "Real prompt" }
            }),
            json!({ "type": "tag", "tag": "v1", "sessionId": sids[0] }),
        ],
    )
    .unwrap();
    assert_eq!(folded.mtime, 0);
    folded.mtime = 1_700_000_000_000;
    let folded2 = fold_session_summary(
        Some(&folded),
        &k0,
        &[
            json!({ "type": "custom-title", "customTitle": "Renamed", "sessionId": sids[0] }),
            json!({ "type": "tag", "tag": "", "sessionId": sids[0] }),
        ],
    )
    .unwrap();
    assert_eq!(folded2.mtime, 1_700_000_000_000);
    let meta = transcript::metadata_from_summary_data(&folded2.data, sids[0], folded2.mtime)
        .unwrap()
        .info
        .unwrap();
    assert_eq!(meta.first_prompt.as_deref(), Some("Real prompt"));
    assert_eq!(meta.custom_title.as_deref(), Some("Renamed"));
    assert_eq!(meta.tag, None);
    assert!(meta.file_size > 0);

    // Load-counting wrapper to verify summary fast-path, stale gap-fill, and fallback laziness.
    struct CountingStore {
        inner: InMemorySessionStore,
        loads: AtomicUsize,
        expose_summaries: bool,
        stale_id: Option<String>,
        drop_summary_id: Option<String>,
    }
    impl ExternalSessionStore for CountingStore {
        fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
            self.inner.append(key, entries)
        }
        fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            self.inner.load(key)
        }
        fn list_sessions<'a>(&'a self, project: &'a str) -> StoreFuture<'a, Vec<StoredSession>> {
            self.inner.list_sessions(project)
        }
        fn list_session_summaries<'a>(
            &'a self,
            project: &'a str,
        ) -> StoreFuture<'a, Option<Vec<SessionSummaryEntry>>> {
            if !self.expose_summaries {
                return Box::pin(async { Ok(None) });
            }
            let stale_id = self.stale_id.clone();
            let drop_id = self.drop_summary_id.clone();
            Box::pin(async move {
                let Some(mut summaries) = self.inner.list_session_summaries(project).await? else {
                    return Ok(None);
                };
                if let Some(drop_id) = drop_id {
                    summaries.retain(|s| s.session_id != drop_id);
                }
                if let Some(stale_id) = stale_id {
                    for s in &mut summaries {
                        if s.session_id == stale_id {
                            s.mtime = s.mtime.saturating_sub(1);
                        }
                    }
                }
                Ok(Some(summaries))
            })
        }
        fn list_projects<'a>(&'a self) -> StoreFuture<'a, Vec<String>> {
            self.inner.list_projects()
        }
        fn stat<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<u64>> {
            self.inner.stat(key)
        }
    }

    async fn populate(store: &dyn ExternalSessionStore, repo: &Path, norm: &str, sids: &[&str]) {
        for (idx, sid) in sids.iter().enumerate() {
            let key = SessionKey::new(repo, sid).unwrap();
            let mut row = user_entry(MSG_1, None, sid, &format!("Prompt {idx}"));
            row["cwd"] = json!(norm);
            store.append(&key, &[row]).await.unwrap();
        }
    }

    // 1. Fresh summaries: 0 load() calls even with pagination.
    let fast_store = Arc::new(CountingStore {
        inner: InMemorySessionStore::new(),
        loads: AtomicUsize::new(0),
        expose_summaries: true,
        stale_id: None,
        drop_summary_id: None,
    });
    populate(fast_store.as_ref(), &repo, &norm, &sids).await;
    let fast_mgr = ExternalSessionManager::new(fast_store.clone());
    let page = fast_mgr
        .list_sessions(SessionQuery::default().directory(&repo).offset(1).limit(2))
        .await
        .unwrap();
    assert_eq!(
        page.iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec![sids[3], sids[2]]
    );
    assert_eq!(fast_store.loads.load(Ordering::SeqCst), 0);

    // 2. Stale/missing sidecars: only loads entries needed for the requested page.
    let gap_store = Arc::new(CountingStore {
        inner: InMemorySessionStore::new(),
        loads: AtomicUsize::new(0),
        expose_summaries: true,
        stale_id: Some(sids[4].to_owned()),
        drop_summary_id: Some(sids[0].to_owned()),
    });
    populate(gap_store.as_ref(), &repo, &norm, &sids).await;
    let gap_mgr = ExternalSessionManager::new(gap_store.clone());
    let top_two = gap_mgr
        .list_sessions(SessionQuery::default().directory(&repo).limit(2))
        .await
        .unwrap();
    assert_eq!(
        top_two
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec![sids[4], sids[3]]
    );
    // Only sids[4] (stale, in page) was loaded; sids[0] (missing, outside page) was NOT loaded.
    assert_eq!(gap_store.loads.load(Ordering::SeqCst), 1);

    // 3. Summary-only store (inherits default list_sessions): works with 0 load() calls.
    struct SummaryOnlyStore {
        inner: InMemorySessionStore,
        loads: AtomicUsize,
    }
    impl ExternalSessionStore for SummaryOnlyStore {
        fn append<'a>(&'a self, key: &'a SessionKey, entries: &'a [Value]) -> StoreFuture<'a, ()> {
            self.inner.append(key, entries)
        }
        fn load<'a>(&'a self, key: &'a SessionKey) -> StoreFuture<'a, Option<Vec<Value>>> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            self.inner.load(key)
        }
        fn list_session_summaries<'a>(
            &'a self,
            project: &'a str,
        ) -> StoreFuture<'a, Option<Vec<SessionSummaryEntry>>> {
            self.inner.list_session_summaries(project)
        }
    }
    let summary_only = Arc::new(SummaryOnlyStore {
        inner: InMemorySessionStore::new(),
        loads: AtomicUsize::new(0),
    });
    populate(summary_only.as_ref(), &repo, &norm, &sids).await;
    let summary_only_mgr = ExternalSessionManager::new(summary_only.clone());
    let top_one = summary_only_mgr
        .list_sessions(SessionQuery::default().directory(&repo).limit(1))
        .await
        .unwrap();
    assert_eq!(top_one.len(), 1);
    assert_eq!(top_one[0].session_id, sids[4]);
    assert_eq!(summary_only.loads.load(Ordering::SeqCst), 0);

    // 4. Legacy fallback store (no summaries): lazily loads only 2 transcripts for limit(2), not all 5.
    let fallback = Arc::new(CountingStore {
        inner: InMemorySessionStore::new(),
        loads: AtomicUsize::new(0),
        expose_summaries: false,
        stale_id: None,
        drop_summary_id: None,
    });
    populate(fallback.as_ref(), &repo, &norm, &sids).await;
    let fallback_mgr = ExternalSessionManager::new(fallback.clone());
    let top_two = fallback_mgr
        .list_sessions(SessionQuery::default().directory(&repo).limit(2))
        .await
        .unwrap();
    assert_eq!(
        top_two
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec![sids[4], sids[3]]
    );
    assert_eq!(fallback.loads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn parallel_tool_intervening_text_survives_history_and_fork() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let store = SessionStore::new(tmp.path());
    let project = store.projects_dir().join("parallel-text");
    let backend = Arc::new(InMemorySessionStore::new());
    let remote = ExternalSessionManager::new(backend.clone());
    let key = SessionKey::new(tmp.path(), SID_A).unwrap();

    let call = |id, parent, tool, second| {
        json!({
            "type": "assistant", "uuid": id, "parentUuid": parent, "sessionId": SID_A,
            "timestamp": format!("2026-03-15T10:00:0{second}.000Z"),
            "message": {
                "role": "assistant", "id": "shared",
                "content": [{"type": "tool_use", "id": tool, "name": "demo", "input": {}}]
            }
        })
    };
    let mid_text = |id, parent, text, second| {
        json!({
            "type": "assistant", "uuid": id, "parentUuid": parent, "sessionId": SID_A,
            "timestamp": format!("2026-03-15T10:00:0{second}.000Z"),
            "message": {
                "role": "assistant", "id": "shared",
                "content": [{"type": "text", "text": text}]
            }
        })
    };
    let id_a = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1";
    let id_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2";
    let id_c = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb3";

    // Case 1: Chained assistant blocks with text between parallel tool calls,
    // where the active branch continues from tool1's result rather than tool2's.
    // Also includes out-of-order emission time and companion text on a sibling tool_result.
    let rows_chained = [
        user_entry(MSG_1, None, SID_A, "run two tools"),
        call(MSG_2, MSG_1, "tool1", 1),
        call(MSG_4, MSG_3, "tool2", 3),
        mid_text(MSG_3, MSG_2, "checking second target", 2),
        json!({
            "type": "user", "uuid": MSG_5, "parentUuid": MSG_2, "sessionId": SID_A,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tool1", "content": "r1"}]}
        }),
        json!({
            "type": "user", "uuid": MSG_6, "parentUuid": MSG_4, "sessionId": SID_A,
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tool2", "content": "r2"},
                {"type": "text", "text": "companion note"}
            ]}
        }),
        assistant_entry(id_a, Some(MSG_5), SID_A, "done"),
    ];
    write_jsonl(&project, SID_A, &rows_chained);
    backend.append(&key, &rows_chained).await.unwrap();

    let local_fork = store
        .fork_session(SID_A, ForkSessionOptions::default())
        .unwrap();
    let remote_fork = remote
        .fork_session(SID_A, ForkSessionOptions::default())
        .await
        .unwrap();

    for messages in [
        store
            .get_session_messages(SID_A, SessionQuery::default())
            .unwrap(),
        store
            .get_session_messages(&local_fork.session_id, SessionQuery::default())
            .unwrap(),
        remote
            .get_session_messages(SID_A, SessionQuery::default())
            .await
            .unwrap(),
        remote
            .get_session_messages(&remote_fork.session_id, SessionQuery::default())
            .await
            .unwrap(),
    ] {
        assert_eq!(messages.len(), 7);
        assert_eq!(messages[1].message["content"][0]["id"], "tool1");
        assert_eq!(messages[2].text(), Some("checking second target"));
        assert_eq!(messages[3].message["content"][0]["id"], "tool2");
        assert_eq!(
            messages[2].parent_uuid.as_deref(),
            Some(messages[1].uuid.as_str())
        );
        assert_eq!(
            messages[3].parent_uuid.as_deref(),
            Some(messages[2].uuid.as_str())
        );
        assert_eq!(messages[5].message["content"][0]["tool_use_id"], "tool2");
        assert_eq!(messages[5].message["content"][1]["text"], "companion note");
        assert_eq!(messages[6].text(), Some("done"));
    }

    // Case 2: Sibling assistant blocks (all sharing parentUuid: MSG_1) with text between tools.
    let rows_siblings = [
        user_entry(MSG_1, None, SID_B, "run siblings"),
        call(MSG_2, MSG_1, "t1", 1),
        mid_text(MSG_3, MSG_1, "between siblings", 2),
        call(MSG_4, MSG_1, "t2", 3),
        json!({
            "type": "user", "uuid": MSG_5, "parentUuid": MSG_2, "sessionId": SID_B,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok1"}]}
        }),
        json!({
            "type": "user", "uuid": MSG_6, "parentUuid": MSG_4, "sessionId": SID_B,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok2"}]}
        }),
        assistant_entry(id_b, Some(MSG_6), SID_B, "all done"),
    ];
    write_jsonl(&project, SID_B, &rows_siblings);
    let sib_fork = store
        .fork_session(SID_B, ForkSessionOptions::default())
        .unwrap();
    for id in [SID_B, &sib_fork.session_id] {
        let messages = store
            .get_session_messages(id, SessionQuery::default())
            .unwrap();
        assert_eq!(messages.len(), 7);
        assert_eq!(messages[1].message["content"][0]["id"], "t1");
        assert_eq!(messages[2].text(), Some("between siblings"));
        assert_eq!(messages[3].message["content"][0]["id"], "t2");
        assert_eq!(
            messages[2].parent_uuid.as_deref(),
            Some(messages[0].uuid.as_str())
        );
    }

    // Case 3: Intervening assistant text entry without message.id on the parentUuid chain.
    let rows_no_mid_id = [
        user_entry(MSG_1, None, SID_C, "run"),
        call(MSG_2, MSG_1, "t1", 1),
        assistant_entry(MSG_3, Some(MSG_2), SID_C, "unidentified text"),
        call(MSG_4, MSG_3, "t2", 3),
        json!({
            "type": "user", "uuid": MSG_5, "parentUuid": MSG_2, "sessionId": SID_C,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok1"}]}
        }),
        json!({
            "type": "user", "uuid": MSG_6, "parentUuid": MSG_4, "sessionId": SID_C,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok2"}]}
        }),
        assistant_entry(id_c, Some(MSG_5), SID_C, "finished"),
    ];
    write_jsonl(&project, SID_C, &rows_no_mid_id);
    let no_id_fork = store
        .fork_session(SID_C, ForkSessionOptions::default())
        .unwrap();
    for id in [SID_C, &no_id_fork.session_id] {
        let messages = store
            .get_session_messages(id, SessionQuery::default())
            .unwrap();
        assert_eq!(messages.len(), 7);
        assert_eq!(messages[2].text(), Some("unidentified text"));
        assert_eq!(
            messages[3].parent_uuid.as_deref(),
            Some(messages[2].uuid.as_str())
        );
    }
}

#[tokio::test]
async fn special_first_prompts_are_listed_locally_and_externally() {
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("special-prompts");
    fs::create_dir_all(&repo).unwrap();
    let norm = normalize_directory(&repo).unwrap();
    let local = SessionStore::new(tmp.path());
    let proj = local.projects_dir().join(sanitize_path_str(&norm));
    let backend = Arc::new(InMemorySessionStore::new());
    let remote = ExternalSessionManager::new(backend.clone());

    let cases: Vec<(&str, Vec<Value>, Option<&str>, &str)> = vec![
        // 1. User prompt starting with ordinary HTML/XML tag.
        (
            "11111111-1111-4111-8111-111111111201",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "message": {"role": "user", "content": "<div>Fix layout</div>"}
            })],
            Some("<div>Fix layout</div>"),
            "<div>Fix layout</div>",
        ),
        // 2. Slash command where <command-message> precedes <command-name>.
        (
            "11111111-1111-4111-8111-111111111202",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "message": {"role": "user", "content": "<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>src/lib.rs</command-args>"}
            })],
            Some("/review"),
            "/review",
        ),
        // 3. Standalone <command-message> without <command-name>.
        (
            "11111111-1111-4111-8111-111111111203",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "message": {"role": "user", "content": "<command-message>compact</command-message>"}
            })],
            Some("compact"),
            "compact",
        ),
        // 4. Bang command (<bash-input>).
        (
            "11111111-1111-4111-8111-111111111204",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "message": {"role": "user", "content": "<bash-input>git status</bash-input>"}
            })],
            Some("!git status"),
            "!git status",
        ),
        // 5. Harness tag prefix followed by real prompt in the same text block.
        (
            "11111111-1111-4111-8111-111111111205",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "message": {"role": "user", "content": "<ide_opened_file>src/lib.rs</ide_opened_file>\nFix the parser"}
            })],
            Some("Fix the parser"),
            "Fix the parser",
        ),
        // 6. Image-only first prompt.
        (
            "11111111-1111-4111-8111-111111111206",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "message": {"role": "user", "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}]}
            })],
            None,
            "[image]",
        ),
        // 7. Document-only first prompt.
        (
            "11111111-1111-4111-8111-111111111207",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "message": {"role": "user", "content": [{"type": "document", "source": {"type": "text", "data": "spec"}}]}
            })],
            None,
            "[document]",
        ),
        // 8. Queued command attachment as first prompt.
        (
            "11111111-1111-4111-8111-111111111208",
            vec![json!({
                "type": "attachment", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "attachment": {"type": "queued_command", "source_uuid": MSG_2, "prompt": "queued start"}
            })],
            Some("queued start"),
            "queued start",
        ),
        // 9. Explicit null toolUseResult on first prompt.
        (
            "11111111-1111-4111-8111-111111111209",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "toolUseResult": null,
                "message": {"role": "user", "content": "null toolUseResult"}
            })],
            Some("null toolUseResult"),
            "null toolUseResult",
        ),
        // 10. Human-origin literal harness tag prompt.
        (
            "11111111-1111-4111-8111-111111111210",
            vec![json!({
                "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
                "origin": {"kind": "human"},
                "message": {"role": "user", "content": "<system-reminder>why did this appear?</system-reminder>"}
            })],
            Some("<system-reminder>why did this appear?</system-reminder>"),
            "<system-reminder>why did this appear?</system-reminder>",
        ),
    ];

    for (sid, rows, _, _) in &cases {
        write_jsonl(&proj, sid, rows);
        let key = SessionKey::new(&repo, sid).unwrap();
        backend.append(&key, rows).await.unwrap();
    }

    // 11. Large transcript whose first prompt sits in the middle MetadataGap.
    let gap_sid = "11111111-1111-4111-8111-111111111211";
    let pad = "p".repeat(4_096);
    let mut gap_rows = vec![json!({
        "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
        "message": {"role": "user", "content": "<local-command-caveat>ignore</local-command-caveat>"}
    })];
    for i in 0..20 {
        gap_rows.push(json!({
            "type": "progress",
            "uuid": format!("cccccccc-cccc-4ccc-8ccc-{i:012}"),
            "parentUuid": MSG_1,
            "data": pad,
        }));
    }
    gap_rows.push(json!({
        "type": "user", "uuid": MSG_2, "parentUuid": MSG_1, "cwd": norm,
        "message": {"role": "user", "content": "Prompt in middle gap"}
    }));
    for i in 20..40 {
        gap_rows.push(json!({
            "type": "progress",
            "uuid": format!("cccccccc-cccc-4ccc-8ccc-{i:012}"),
            "parentUuid": MSG_2,
            "data": pad,
        }));
    }
    let gap_path = write_jsonl(&proj, gap_sid, &gap_rows);
    assert!(fs::metadata(&gap_path).unwrap().len() > (2 * transcript::METADATA_WINDOW) as u64);
    backend
        .append(&SessionKey::new(&repo, gap_sid).unwrap(), &gap_rows)
        .await
        .unwrap();

    // Caveat-only stub must still be excluded from listing.
    let stub_sid = "11111111-1111-4111-8111-111111111299";
    let stub_rows = vec![json!({
        "type": "user", "uuid": MSG_1, "parentUuid": null, "cwd": norm,
        "message": {"role": "user", "content": "<local-command-caveat>only caveat</local-command-caveat>"}
    })];
    write_jsonl(&proj, stub_sid, &stub_rows);
    backend
        .append(&SessionKey::new(&repo, stub_sid).unwrap(), &stub_rows)
        .await
        .unwrap();

    let local_listed = local
        .list_sessions(SessionQuery::default().directory(&repo))
        .unwrap();
    let remote_listed = remote
        .list_sessions(SessionQuery::default().directory(&repo))
        .await
        .unwrap();
    assert_eq!(local_listed.len(), cases.len() + 1);
    assert_eq!(remote_listed.len(), cases.len() + 1);

    for (sid, _, expected_prompt, expected_summary) in &cases {
        for listed in [&local_listed, &remote_listed] {
            let info = listed
                .iter()
                .find(|s| s.session_id == *sid)
                .unwrap_or_else(|| panic!("missing session {sid}"));
            assert_eq!(info.first_prompt.as_deref(), *expected_prompt, "sid={sid}");
            assert_eq!(info.summary, *expected_summary, "sid={sid}");
        }
        assert!(local.get_session_info(sid, Some(&repo)).unwrap().is_some());
        assert!(
            remote
                .get_session_info(sid, Some(&repo))
                .await
                .unwrap()
                .is_some()
        );
    }

    for listed in [&local_listed, &remote_listed] {
        let gap_info = listed
            .iter()
            .find(|s| s.session_id == gap_sid)
            .expect("missing gap session");
        assert_eq!(
            gap_info.first_prompt.as_deref(),
            Some("Prompt in middle gap")
        );
        assert_eq!(gap_info.summary, "Prompt in middle gap");
        assert!(listed.iter().all(|s| s.session_id != stub_sid));
    }
    assert!(
        local
            .get_session_info(stub_sid, Some(&repo))
            .unwrap()
            .is_none()
    );
    assert!(
        remote
            .get_session_info(stub_sid, Some(&repo))
            .await
            .unwrap()
            .is_none()
    );
}
