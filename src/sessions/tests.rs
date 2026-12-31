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
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].uuid, MSG_4);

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

    let proj_a = store
        .projects_dir()
        .join(sanitize_path_str(&normalize_directory(&workdir_a).unwrap()));
    let proj_b = store
        .projects_dir()
        .join(sanitize_path_str(&normalize_directory(&workdir_b).unwrap()));

    let mut a = user_entry(MSG_1, None, SID_A, "Hi A");
    let mut b = user_entry(MSG_2, None, SID_A, "Hi B");
    a["cwd"] = json!(workdir_a);
    b["cwd"] = json!(workdir_b);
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
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].text(), Some("Post compact question"));
    assert_eq!(msgs[1].text(), Some("Post compact answer"));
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
    let name = sanitize_path_str(&normalize_directory(&repo).unwrap());
    assert_eq!(
        name,
        sanitize_path_str(&normalize_directory(&other).unwrap())
    );
    let mut user = user_entry(MSG_1, None, SID_A, "private");
    user["cwd"] = json!(repo);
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
    for (msg, original) in copied.iter().zip(messages) {
        assert_eq!(msg.message, original.message);
    }
}
