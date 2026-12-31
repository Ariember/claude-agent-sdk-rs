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
    let shared_name = sanitize_path_str(&normalize_directory(&repo).unwrap());
    assert_eq!(
        shared_name,
        sanitize_path_str(&normalize_directory(&other).unwrap())
    );
    let mut entry = user_entry(MSG_3, None, SID_B, "private");
    entry["cwd"] = json!(repo);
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

    // Subagent alpha respects compact_boundary and hides isCompactSummary.
    let alpha_msgs = store
        .get_subagent_messages(SID_A, "alpha", SessionQuery::default().directory(&workdir))
        .unwrap();
    assert_eq!(alpha_msgs.len(), 1);
    assert_eq!(alpha_msgs[0].uuid, MSG_4);
    assert_eq!(alpha_msgs[0].text(), Some("After compact"));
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
