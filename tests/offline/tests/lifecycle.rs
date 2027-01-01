//! Real pipes and real child processes. No network or credentials are used.

use std::{
    fs::{self, File, TryLockError},
    path::{Path, PathBuf},
    time::Duration,
};

use claude_agent_sdk::{
    ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, Error, HookEvent, HookOutput, Message,
    PermissionMode, ToolsPreset, cargo_client_app, query,
};
use futures_util::StreamExt;
use tempfile::TempDir;
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

const MOCK: &str = env!("CARGO_BIN_EXE_mock-claude");
const LIMIT: Duration = Duration::from_secs(8);

fn scenario(name: &str) -> ClaudeOptionsBuilder {
    ClaudeOptions::builder()
        .cli_path(MOCK)
        .env_remove("CLAUDE_CODE_SIMPLE")
        .env_remove("MOCK_LOCK")
        .env("MOCK_EDGE", name)
        .request_timeout(LIMIT)
        .idle_timeout(LIMIT)
}

fn lock_file(dir: &TempDir) -> (PathBuf, File) {
    let path = dir.path().join("child.lock");
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    (path, file)
}

fn assert_running(lock: &File) {
    assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
}

async fn assert_released(lock: &File) {
    timeout(Duration::from_secs(3), async {
        loop {
            match lock.try_lock() {
                Ok(()) => {
                    lock.unlock().unwrap();
                    return;
                }
                Err(TryLockError::WouldBlock) => sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("file lock error: {error}"),
            }
        }
    })
    .await
    .expect("child still holds its file lock");
}

#[tokio::test]
async fn backpressure_preserves_order_and_routes_a_control_reply_while_full() {
    let client = ClaudeClient::connect(
        scenario("pressure")
            .message_buffer_capacity(1)
            .message_backpressure(LIMIT)
            .build(),
    )
    .await
    .unwrap();
    client.send_message("go").await.unwrap();
    client.interrupt().await.unwrap();
    for n in 1..=25 {
        let Message::System(status) = client.next_message().await.unwrap().unwrap() else {
            panic!("expected status");
        };
        assert_eq!(status.extra["n"], n);
    }
    assert!(client.next_message().await.is_none());
    client.close().await.unwrap();
}

#[tokio::test]
async fn a_stalled_consumer_gets_a_distinct_backpressure_error() {
    let client = ClaudeClient::connect(
        scenario("overflow")
            .message_buffer_capacity(1)
            .message_backpressure(Duration::from_millis(40))
            .build(),
    )
    .await
    .unwrap();
    client.send_message("go").await.unwrap();
    // The child doesn't service control requests. Its stdin stays open.
    assert!(matches!(
        client.interrupt().await,
        Err(Error::Timeout {
            operation: "message backpressure",
            ..
        })
    ));
    assert!(matches!(
        client.next_message().await,
        Some(Ok(Message::System(_)))
    ));
    assert!(matches!(
        client.next_message().await,
        Some(Err(Error::Timeout {
            operation: "message backpressure",
            ..
        }))
    ));
    assert!(client.next_message().await.is_none());
}

#[tokio::test]
async fn callbacks_have_independent_deadlines_and_do_not_poison_the_session() {
    let options = scenario("deadlines")
        .callback_timeout(Duration::from_millis(60))
        .hook_with_timeout(
            HookEvent::PreToolUse,
            None,
            Duration::from_millis(30),
            |_| std::future::pending(),
        )
        .hook_with_timeout(
            HookEvent::PreToolUse,
            None,
            Duration::from_secs(2),
            |_| async {
                sleep(Duration::from_millis(120)).await;
                HookOutput::default()
            },
        )
        .can_use_tool(|_| std::future::pending())
        .mcp_server("test", |_| std::future::pending())
        .build();
    let mut stream = query("test", options).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().text(),
        Some("completed")
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn close_is_graceful_idempotent_and_shared_across_clones() {
    let dir = tempfile::tempdir().unwrap();
    let (path, lock) = lock_file(&dir);
    let client = ClaudeClient::connect(scenario("graceful").env("MOCK_LOCK", &path).build())
        .await
        .unwrap();
    assert_eq!(client.initialize_response()["pid"], client.process_id());
    assert_running(&lock);
    let other = client.clone();
    let (first, second) = tokio::join!(client.close(), other.close());
    first.unwrap();
    second.unwrap();
    assert_released(&lock).await;
    assert_eq!(fs::read(path.with_extension("closed")).unwrap(), b"eof");
    assert!(matches!(
        other.send_message("later").await,
        Err(Error::Closed)
    ));
    assert!(client.next_message().await.is_none());
}

#[tokio::test]
async fn hung_child_is_reaped_and_timeout_is_visible() {
    let dir = tempfile::tempdir().unwrap();
    let (path, lock) = lock_file(&dir);
    let client = ClaudeClient::connect(
        scenario("stubborn")
            .env("MOCK_LOCK", &path)
            .shutdown_timeout(Duration::from_millis(120))
            .build(),
    )
    .await
    .unwrap();
    assert_running(&lock);
    let error = timeout(LIMIT, client.close()).await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        Error::Timeout {
            operation: "shutdown",
            ..
        }
    ));
    assert_released(&lock).await;
}

#[tokio::test]
async fn dropping_an_unpolled_query_releases_its_process() {
    let dir = tempfile::tempdir().unwrap();
    let (path, lock) = lock_file(&dir);
    let stream = query(
        "dropped",
        scenario("stubborn").env("MOCK_LOCK", &path).build(),
    )
    .await
    .unwrap();
    assert_running(&lock);
    drop(stream);
    assert_released(&lock).await;
}

#[tokio::test]
async fn startup_error_timeout_and_unapplied_hooks_are_distinct() {
    let early = ClaudeClient::connect(scenario("early-exit").build()).await;
    assert!(matches!(
        early,
        Err(Error::ProcessExited { code: Some(27) })
    ));

    let stalled = ClaudeClient::connect(
        scenario("ignore-init")
            .initialize_timeout(Duration::from_millis(300))
            .build(),
    )
    .await;
    assert!(matches!(
        stalled,
        Err(Error::Timeout {
            operation: "initialize",
            ..
        })
    ));

    let unregistered = ClaudeClient::connect(
        scenario("no-hooks")
            .hook(HookEvent::PreToolUse, None, |_| async {
                HookOutput::deny("blocked")
            })
            .build(),
    )
    .await;
    assert!(matches!(unregistered, Err(Error::Protocol(_))));
}

#[tokio::test]
async fn abnormal_exit_unblocks_all_receivers_and_pending_request() {
    let client = ClaudeClient::connect(scenario("pending-exit").build())
        .await
        .unwrap();
    let (reply, item) = timeout(LIMIT, async {
        tokio::join!(client.interrupt(), client.next_message())
    })
    .await
    .unwrap();
    assert!(matches!(
        reply,
        Err(Error::ProcessExited { code: Some(24) })
    ));
    assert!(matches!(
        item,
        Some(Err(Error::ProcessExited { code: Some(24) }))
    ));
    assert!(client.next_message().await.is_none());
    assert!(matches!(
        client.close().await,
        Err(Error::ProcessExited { code: Some(24) })
    ));
}

#[tokio::test]
async fn query_drains_frames_before_reporting_exit_even_after_a_result() {
    for (case, code) in [("exit", 23), ("post-result-exit", 25)] {
        let mut stream = query("go", scenario(case).build()).await.unwrap();
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first.is_result(), code == 25);
        assert!(
            matches!(stream.next().await, Some(Err(Error::ProcessExited {code:Some(n)})) if n==code)
        );
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn eof_malformed_frame_turn_error_and_idle_timeout_are_distinguishable() {
    let mut eof = query("go", scenario("eof").build()).await.unwrap();
    assert!(matches!(eof.next().await, Some(Err(Error::MissingResult))));
    let mut corrupt = query("go", scenario("malformed").build()).await.unwrap();
    assert!(matches!(
        corrupt.next().await,
        Some(Err(Error::Json { .. }))
    ));
    let mut failed = query("go", scenario("turn-error").build()).await.unwrap();
    assert!(matches!(failed.next().await, Some(Ok(Message::Result(r)))
        if r.is_error && r.subtype == "error_max_turns"));
    assert!(failed.next().await.is_none());
    let mut idle = query(
        "go",
        scenario("stubborn")
            .idle_timeout(Duration::from_millis(120))
            .build(),
    )
    .await
    .unwrap();
    assert!(matches!(
        idle.next().await,
        Some(Err(Error::Timeout {
            operation: "receive_response",
            ..
        }))
    ));
}

#[tokio::test]
async fn child_receives_the_callers_cargo_label_and_explicit_tool_preset() {
    let options = ClaudeOptions::builder()
        .cli_path(MOCK)
        .client_app(cargo_client_app!())
        .env_clear()
        .env("MOCK_EDGE", "sdk-identity")
        .env("CLAUDE_AGENT_SDK_CLIENT_APP", "other")
        .env("CLAUDE_AGENT_SDK_DERIVED_CLIENT_APP", "outer")
        .tools(ToolsPreset::ClaudeCode)
        .build();
    let client = ClaudeClient::connect(options).await.unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn large_utf8_frame_and_live_stderr_survive_custom_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (lines, mut read) = mpsc::unbounded_channel();
    let opts = scenario("stdio")
        .env_remove("PATH")
        .cwd(dir.path())
        .env("EXPECTED_CWD", dir.path())
        .stderr(move |line| lines.send(line.to_owned()).unwrap())
        .build();
    let client = ClaudeClient::connect(opts).await.unwrap();
    assert_eq!(
        timeout(LIMIT, read.recv()).await.unwrap().unwrap().len(),
        256 * 1024
    );
    assert_eq!(
        timeout(LIMIT, read.recv()).await.unwrap().as_deref(),
        Some("ready")
    );
    let content = format!("first\n{}\r\nlast", "流".repeat(750_000));
    client.send_message(content.clone()).await.unwrap();
    let mut messages = client.receive_response();
    let result = messages.next().await.unwrap().unwrap();
    assert_eq!(result.text(), Some(content.as_str()));
    assert!(messages.next().await.is_none());
    client.close().await.unwrap();
    assert_eq!(read.recv().await.as_deref(), Some("last line"));
}

#[tokio::test]
async fn concurrent_control_responses_can_arrive_out_of_order_with_data() {
    let client = ClaudeClient::connect(scenario("parallel").build())
        .await
        .unwrap();
    let (model, mode, interrupt, message) = timeout(LIMIT, async {
        tokio::join!(
            client.set_model("rejected"),
            client.set_permission_mode(PermissionMode::Plan),
            client.interrupt(),
            client.next_message()
        )
    })
    .await
    .unwrap();
    let error = model.unwrap_err();
    assert!(!format!("{error:?} {error}").contains("private diagnostic"));
    assert!(
        matches!(error, Error::ControlRejected { operation: "set_model", detail }
        if detail.message() == "private diagnostic")
    );
    assert_eq!(mode.unwrap(), Some(PermissionMode::Plan));
    interrupt.unwrap();
    assert!(matches!(message, Some(Ok(Message::System(s))) if s.subtype == "status"));
    client.close().await.unwrap();
}

#[tokio::test]
async fn late_reply_after_timeout_cannot_complete_a_new_request() {
    let opts = scenario("late")
        .request_timeout(Duration::from_millis(300))
        .initialize_timeout(LIMIT)
        .build();
    let client = ClaudeClient::connect(opts).await.unwrap();
    assert!(matches!(
        client.set_model("slow").await,
        Err(Error::Timeout {
            operation: "set_model",
            ..
        })
    ));
    assert_eq!(
        client
            .set_permission_mode(PermissionMode::AcceptEdits)
            .await
            .unwrap(),
        Some(PermissionMode::AcceptEdits)
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn full_queue_cannot_block_the_control_plane_forever() {
    let opts = scenario("overflow").message_buffer_capacity(1).build();
    let client = ClaudeClient::connect(opts).await.unwrap();
    client.send_message("go").await.unwrap();
    assert!(matches!(
        client.interrupt().await,
        Err(Error::BufferFull { capacity: 1 })
    ));
    assert!(
        matches!(client.next_message().await, Some(Ok(Message::System(s))) if s.extra["n"] == 1)
    );
    assert!(matches!(
        client.next_message().await,
        Some(Err(Error::BufferFull { capacity: 1 }))
    ));
}

async fn check_auto_discovery(dir: &Path) {
    let options = ClaudeOptions::builder()
        .env("PATH", dir)
        .env_remove("MOCK_EDGE")
        .request_timeout(LIMIT)
        .idle_timeout(LIMIT)
        .build();
    let mut stream = query("path", options).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().text(),
        Some("echo:path")
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn discovers_a_native_executable_on_the_child_path() {
    let dir = tempfile::tempdir().unwrap();
    let filename = format!("claude{}", std::env::consts::EXE_SUFFIX);
    fs::copy(MOCK, dir.path().join(filename)).unwrap();
    check_auto_discovery(dir.path()).await;
}

#[cfg(windows)]
#[tokio::test]
async fn discovers_a_windows_cmd_shim_in_a_path_with_spaces() {
    let dir = tempfile::Builder::new()
        .prefix("mock cli ")
        .tempdir()
        .unwrap();
    fs::write(
        dir.path().join("claude.cmd"),
        format!("@echo off\r\n\"{MOCK}\" %*\r\n"),
    )
    .unwrap();
    check_auto_discovery(dir.path()).await;

    // The native process started by cmd.exe must not survive a forced shutdown.
    let (path, lock) = lock_file(&dir);
    let opts = scenario("stubborn")
        .cli_path(dir.path().join("claude.cmd"))
        .env("MOCK_LOCK", path)
        .shutdown_timeout(Duration::from_millis(100))
        .build();
    let client = ClaudeClient::connect(opts).await.unwrap();
    assert_running(&lock);
    assert!(matches!(
        client.close().await,
        Err(Error::Timeout {
            operation: "shutdown",
            ..
        })
    ));
    assert_released(&lock).await;
}

#[tokio::test]
async fn explicit_missing_executable_and_invalid_options_fail_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let opts = ClaudeOptions::builder()
        .cli_path(dir.path().join("absent"))
        .build();
    assert!(matches!(
        ClaudeClient::connect(opts).await,
        Err(Error::CliNotFound(_))
    ));
    let opts = ClaudeOptions::builder().message_buffer_capacity(0).build();
    assert!(matches!(
        ClaudeClient::connect(opts).await,
        Err(Error::InvalidOption(_))
    ));
}
