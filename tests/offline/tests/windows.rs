//! Windows-specific end-to-end tests for npm shim bypass, batch injection
//! defense, `.bat` / `PATH` discovery, and long-argument temp file spilling.

#![cfg(windows)]

use std::{
    fs::{self, File, TryLockError},
    path::{Path, PathBuf},
    time::Duration,
};

use claude_agent_sdk::{ClaudeClient, ClaudeOptions, ClaudeOptionsBuilder, Error, query};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

const MOCK: &str = env!("CARGO_BIN_EXE_mock-claude");
const LIMIT: Duration = Duration::from_secs(10);

// Use the Rust mock as node.exe to observe CreateProcessW arguments without
// requiring Node or evaluating JavaScript in an offline test.
fn mock_node(dir: &Path) -> PathBuf {
    let bin = dir.join("Node runtime");
    fs::create_dir(&bin).unwrap();
    fs::copy(MOCK, bin.join("node.exe")).unwrap();
    bin
}

fn base_options() -> ClaudeOptionsBuilder {
    ClaudeOptions::builder()
        .env_remove("CLAUDE_CODE_SIMPLE")
        .env_remove("MOCK_EDGE")
        .env_remove("MOCK_LOCK")
        .request_timeout(LIMIT)
        .idle_timeout(LIMIT)
        .shutdown_timeout(Duration::from_secs(5))
}

fn npm_v10_shim(rel_target: &str) -> String {
    format!(
        "@ECHO off\r\n\
         GOTO start\r\n\
         :find_dp0\r\n\
         SET dp0=%~dp0\r\n\
         EXIT /b\r\n\
         :start\r\n\
         SETLOCAL\r\n\
         CALL :find_dp0\r\n\
         \r\n\
         IF EXIST \"%dp0%\\node.exe\" (\r\n\
           SET \"_prog=%dp0%\\node.exe\"\r\n\
         ) ELSE (\r\n\
           SET \"_prog=node\"\r\n\
           SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
         )\r\n\
         \r\n\
         endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\{rel_target}\" %*\r\n"
    )
}

fn npm_v6_shim(rel_target: &str) -> String {
    format!(
        "@IF EXIST \"%~dp0\\node.exe\" (\r\n\
           \"%~dp0\\node.exe\"  \"%~dp0\\{rel_target}\" %*\r\n\
         ) ELSE (\r\n\
           @SETLOCAL\r\n\
           @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
           node  \"%~dp0\\{rel_target}\" %*\r\n\
         )\r\n"
    )
}

fn pnpm_shim(rel_target: &str) -> String {
    format!(
        "@ECHO off\r\n\
         SETLOCAL\r\n\
         CALL :find_dp0\r\n\
         IF EXIST \"%dp0%\\node.exe\" (\r\n\
           SET \"_prog=%dp0%\\node.exe\"\r\n\
         ) ELSE (\r\n\
           SET \"_prog=node\"\r\n\
           SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
         )\r\n\
         \"%_prog%\" \"%dp0%\\{rel_target}\" %*\r\n\
         EXIT /b %errorlevel%\r\n\
         :find_dp0\r\n\
         SET dp0=%~dp0\r\n\
         EXIT /b\r\n"
    )
}

fn npm_native_shim(rel_target: &str) -> String {
    format!(
        "@ECHO off\r\n\
         GOTO start\r\n\
         :find_dp0\r\n\
         SET dp0=%~dp0\r\n\
         EXIT /b\r\n\
         :start\r\n\
         SETLOCAL\r\n\
         CALL :find_dp0\r\n\
         endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%dp0%\\{rel_target}\" %*\r\n"
    )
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
async fn npm_cmd_shims_bypass_cmd_and_preserve_json_quotes_spaces_and_metachars() {
    let dir = tempfile::Builder::new()
        .prefix("npm shim dir ")
        .tempdir()
        .unwrap();
    let root = dir.path();
    let node_dir = mock_node(root);
    let marker = root.join("injected.txt");

    // Global npm layout.
    let global_cli = root.join(r"node_modules\@anthropic-ai\claude-code\cli.js");
    fs::create_dir_all(global_cli.parent().unwrap()).unwrap();
    fs::write(&global_cli, "rust-argv-fixture").unwrap();
    let global_v10 = root.join("claude.cmd");
    fs::write(
        &global_v10,
        npm_v10_shim(r"node_modules\@anthropic-ai\claude-code\cli.js"),
    )
    .unwrap();
    let global_v6 = root.join("claude-v6.cmd");
    fs::write(
        &global_v6,
        npm_v6_shim(r"node_modules\@anthropic-ai\claude-code\cli.js"),
    )
    .unwrap();

    // Local node_modules/.bin layout (npm + pnpm).
    let bin_dir = root.join(r"node_modules\.bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let local_npm = bin_dir.join("claude.cmd");
    fs::write(
        &local_npm,
        npm_v10_shim(r"..\@anthropic-ai\claude-code\cli.js"),
    )
    .unwrap();

    let pnpm_cli = root.join(
        r"node_modules\.pnpm\@anthropic-ai+claude-code@2.1.0\node_modules\@anthropic-ai\claude-code\cli.js",
    );
    fs::create_dir_all(pnpm_cli.parent().unwrap()).unwrap();
    fs::write(&pnpm_cli, "rust-argv-fixture").unwrap();
    let local_pnpm = bin_dir.join("claude-pnpm.cmd");
    fs::write(
        &local_pnpm,
        pnpm_shim(
            r"..\.pnpm\@anthropic-ai+claude-code@2.1.0\node_modules\@anthropic-ai\claude-code\cli.js",
        ),
    )
    .unwrap();

    let tricky_prompt = format!(
        "say \"hello\" & echo pwn > \"{}\" | %PATH% !OS! ^ < > \r\nline2 蓝鲸 \\trail\\",
        marker.display()
    );
    let append_prompt = "append \"quoted\" with spaces & %TEMP% \\end\\";
    let schema = json!({
        "type": "object",
        "properties": { "answer": { "type": "string" } },
        "required": ["answer"]
    });

    for shim in [&global_v10, &global_v6, &local_npm, &local_pnpm] {
        let opts = base_options()
            .cli_path(shim)
            .env("PATH", &node_dir)
            .system_prompt(tricky_prompt.clone())
            .append_system_prompt(append_prompt)
            .json_schema(schema.clone())
            .allowed_tools(["Bash(git status)", "Read"])
            .mcp_server("demo", |_| async { Ok(None) })
            .build();
        let client = ClaudeClient::connect(opts).await.unwrap();
        let init = client.initialize_response();
        let exec_path = init["execPath"].as_str().expect("missing execPath");
        assert!(
            Path::new(exec_path)
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("node.exe")),
            "expected direct node.exe execution, got {exec_path}"
        );
        let argv: Vec<String> = init["argv"]
            .as_array()
            .expect("argv array")
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert!(argv.contains(&format!("--system-prompt={tricky_prompt}")));
        assert!(argv.contains(&format!("--append-system-prompt={append_prompt}")));
        assert!(argv.contains(&format!("--json-schema={schema}")));
        assert!(argv.contains(&"--allowedTools=Bash(git status),Read".to_owned()));
        let mcp_idx = argv.iter().position(|a| a == "--mcp-config").unwrap();
        let parsed_mcp: Value = serde_json::from_str(&argv[mcp_idx + 1]).unwrap();
        assert_eq!(
            parsed_mcp,
            json!({"mcpServers": {"demo": {"type": "sdk", "name": "demo"}}})
        );

        client.send_message("ping").await.unwrap();
        let mut turn = client.receive_response();
        assert_eq!(
            turn.next().await.unwrap().unwrap().text(),
            Some("echo:ping")
        );
        assert!(turn.next().await.is_none());
        drop(turn);
        client.close().await.unwrap();
    }

    assert!(
        !marker.exists(),
        "cmd.exe injection marker must never be created"
    );
}

#[tokio::test]
async fn npm_native_exe_shim_bypasses_cmd_and_never_executes_unreferenced_siblings() {
    let dir = tempfile::Builder::new()
        .prefix("npm native ")
        .tempdir()
        .unwrap();
    let root = dir.path();

    let pkg_exe = root.join(r"node_modules\@anthropic-ai\claude-code\claude.exe");
    fs::create_dir_all(pkg_exe.parent().unwrap()).unwrap();
    fs::copy(MOCK, &pkg_exe).unwrap();

    let official_shim = root.join("claude.cmd");
    fs::write(
        &official_shim,
        npm_native_shim(r"node_modules\@anthropic-ai\claude-code\claude.exe"),
    )
    .unwrap();

    // JSON in `--mcp-config` and quotes/metachars in `--system-prompt` work through the official shim.
    let opts = base_options()
        .cli_path(&official_shim)
        .system_prompt("quoted \"prompt\" & %PATH% | ^ < >")
        .mcp_server("demo", |msg| async move {
            Ok(Some(json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": {}
            })))
        })
        .build();
    let mut stream = query("mcp", opts).await.unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap().text(), Some("mcp-ok"));
    assert!(stream.next().await.is_none());

    // Place a sibling claude.exe next to a custom .cmd and a non-official shim pointing to it.
    // Neither may silently bypass cmd or execute the sibling exe when unsafe args are passed.
    let sibling_dir = root.join("untrusted");
    fs::create_dir_all(&sibling_dir).unwrap();
    fs::copy(MOCK, sibling_dir.join("claude.exe")).unwrap();

    let custom_cmd = sibling_dir.join("claude.cmd");
    fs::write(&custom_cmd, format!("@echo off\r\n\"{MOCK}\" %*\r\n")).unwrap();
    let sibling_ref_shim = sibling_dir.join("sibling-ref.cmd");
    fs::write(&sibling_ref_shim, npm_native_shim("claude.exe")).unwrap();

    for untrusted in [&custom_cmd, &sibling_ref_shim] {
        let err = ClaudeClient::connect(
            base_options()
                .cli_path(untrusted)
                .system_prompt("unsafe \"quote\" & calc")
                .build(),
        )
        .await
        .err()
        .expect("non-official shim must reject unsafe batch args");
        assert!(matches!(err, Error::InvalidOption(_)));
    }
}

#[tokio::test]
async fn npm_node_shim_reports_missing_node_cleanly_when_path_excludes_node() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cli_js = root.join(r"node_modules\@anthropic-ai\claude-code\cli.js");
    fs::create_dir_all(cli_js.parent().unwrap()).unwrap();
    fs::write(&cli_js, "rust-argv-fixture").unwrap();

    let shim = root.join("claude.cmd");
    fs::write(
        &shim,
        npm_v10_shim(r"node_modules\@anthropic-ai\claude-code\cli.js"),
    )
    .unwrap();

    let err = ClaudeClient::connect(base_options().cli_path(&shim).env("PATH", root).build())
        .await
        .err()
        .expect("missing node.exe must fail cleanly");
    assert!(matches!(
        err,
        Error::Spawn { ref path, .. } if path == Path::new("node.exe")
    ));
}

#[tokio::test]
async fn arbitrary_cmd_and_bat_reject_injection_and_never_execute_payload() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let marker = root.join("pwned.txt");

    let custom_cmd = root.join("custom.cmd");
    fs::write(&custom_cmd, format!("@echo off\r\n\"{MOCK}\" %*\r\n")).unwrap();

    let custom_bat = root.join("custom.bat");
    fs::write(&custom_bat, format!("@echo off\r\n\"{MOCK}\" %*\r\n")).unwrap();

    // Modified npm shim (extra SET) and `.bat` containing npm shim text must NOT bypass.
    let cli_js = root.join(r"node_modules\@anthropic-ai\claude-code\cli.js");
    fs::create_dir_all(cli_js.parent().unwrap()).unwrap();
    fs::write(&cli_js, "rust-argv-fixture").unwrap();

    let modified_npm = root.join("modified.cmd");
    fs::write(
        &modified_npm,
        format!(
            "SET CUSTOM=1\r\n{}",
            npm_v10_shim(r"node_modules\@anthropic-ai\claude-code\cli.js")
        ),
    )
    .unwrap();

    let bat_with_npm_body = root.join("npm-copy.bat");
    fs::write(
        &bat_with_npm_body,
        npm_v10_shim(r"node_modules\@anthropic-ai\claude-code\cli.js"),
    )
    .unwrap();

    let payloads = [
        format!("ok & echo pwn > {}", marker.display()),
        format!("ok | echo pwn > {}", marker.display()),
        format!("ok > {}", marker.display()),
        "ok < nul".to_owned(),
        "expand %OS%".to_owned(),
        "expand !OS!".to_owned(),
        "has \"quote\"".to_owned(),
        "caret^escape".to_owned(),
        "line1\nline2".to_owned(),
        "line1\rline2".to_owned(),
    ];

    for batch_file in [&custom_cmd, &custom_bat, &modified_npm, &bat_with_npm_body] {
        for payload in &payloads {
            let err = ClaudeClient::connect(
                base_options()
                    .cli_path(batch_file)
                    .system_prompt(payload)
                    .build(),
            )
            .await
            .err()
            .expect("dangerous batch arg must be rejected");
            assert!(
                matches!(err, Error::InvalidOption(_)),
                "expected InvalidOption for {batch_file:?} with {payload:?}, got {err:?}"
            );
        }

        // JSON options (`--mcp-config` and `--json-schema`) contain quotes and must also be rejected.
        let mcp_err = ClaudeClient::connect(
            base_options()
                .cli_path(batch_file)
                .mcp_server("demo", |_| async { Ok(None) })
                .build(),
        )
        .await
        .err()
        .expect("batch file must reject JSON --mcp-config");
        assert!(matches!(mcp_err, Error::InvalidOption(_)));

        let schema_err = ClaudeClient::connect(
            base_options()
                .cli_path(batch_file)
                .json_schema(json!({"type": "object"}))
                .build(),
        )
        .await
        .err()
        .expect("batch file must reject JSON --json-schema");
        assert!(matches!(schema_err, Error::InvalidOption(_)));
    }

    assert!(!marker.exists(), "injection payload must never execute");
}

#[tokio::test]
async fn bat_discovery_path_precedence_and_process_tree_termination() {
    let dir = tempfile::Builder::new()
        .prefix("bat path ")
        .tempdir()
        .unwrap();
    let root = dir.path();

    // Directory with spaces containing a POSIX extensionless script AND claude.bat.
    let bat_dir = root.join("first bin");
    fs::create_dir_all(&bat_dir).unwrap();
    fs::write(bat_dir.join("claude"), "#!/bin/sh\nexit 99\n").unwrap();
    fs::write(
        bat_dir.join("claude.bat"),
        format!("@echo off\r\n\"{MOCK}\" %*\r\n"),
    )
    .unwrap();

    // Second directory on PATH has a native exe; PATH order must pick first_dir\claude.bat.
    let exe_dir = root.join("second bin");
    fs::create_dir_all(&exe_dir).unwrap();
    fs::copy(MOCK, exe_dir.join("claude.exe")).unwrap();

    // Quoted PATH entry + mixed-case `Path` env var override.
    let path_value = format!("\"{}\";{}", bat_dir.display(), exe_dir.display());
    let mut stream = query("from-bat", base_options().env("Path", &path_value).build())
        .await
        .unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().text(),
        Some("echo:from-bat")
    );
    assert!(stream.next().await.is_none());

    // Confirm PATH actually chose bat_dir\claude.bat (unsafe batch arg gets rejected,
    // whereas exe_dir\claude.exe would accept it).
    let err = ClaudeClient::connect(
        base_options()
            .env("Path", &path_value)
            .system_prompt("has \"quote\"")
            .build(),
    )
    .await
    .err()
    .expect("PATH order should select bat_dir\\claude.bat before exe_dir\\claude.exe");
    assert!(matches!(err, Error::InvalidOption(_)));

    // Trailing dot on a `.bat` path normalizes to `.bat` on Windows and must still
    // enforce batch argument safety (never bypass batch detection).
    let trailing_dot = format!("{}.", bat_dir.join("claude.bat").display());
    assert!(matches!(
        ClaudeClient::connect(
            base_options()
                .cli_path(trailing_dot)
                .system_prompt("has \"quote\" & calc")
                .build()
        )
        .await,
        Err(Error::InvalidOption(_))
    ));

    // Forced shutdown of a `.bat` wrapper must reap the native child process tree.
    let (lock_path, lock) = lock_file(&dir);
    let opts = base_options()
        .cli_path(bat_dir.join("claude.bat"))
        .env("MOCK_EDGE", "stubborn")
        .env("MOCK_LOCK", &lock_path)
        .shutdown_timeout(Duration::from_millis(120))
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
async fn long_arguments_spill_to_temp_files_for_native_and_npm_and_clean_up_on_exit() {
    let long_system = format!("SYS-蓝鲸-\"quote\"-\r\n-{}", "S".repeat(36_000));
    let long_append = format!("APP-蓝鲸-\"quote\"-{}", "A".repeat(36_000));

    // 1. Native Windows `.exe` handles >32KB system + append prompts cleanly via temp files.
    let native_opts = base_options()
        .cli_path(MOCK)
        .system_prompt(long_system.clone())
        .append_system_prompt(long_append.clone())
        .build();
    let mut stream = query("long-native", native_opts).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().text(),
        Some("echo:long-native")
    );
    assert!(stream.next().await.is_none());

    // 2. Official npm `.cmd` shim spills --system-prompt, --append-system-prompt, and
    //    large --mcp-config to temp files, preserves exact contents, and cleans up on close.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cli_js = root.join(r"node_modules\@anthropic-ai\claude-code\cli.js");
    fs::create_dir_all(cli_js.parent().unwrap()).unwrap();
    fs::write(&cli_js, "rust-argv-fixture").unwrap();
    let shim = root.join("claude.cmd");
    fs::write(
        &shim,
        npm_v10_shim(r"node_modules\@anthropic-ai\claude-code\cli.js"),
    )
    .unwrap();

    let node_dir = mock_node(root);
    let mut builder = base_options()
        .cli_path(&shim)
        .env("PATH", &node_dir)
        .system_prompt(long_system.clone())
        .settings(json!({"env":{"FIXTURE": "t".repeat(36000)}}))
        .append_system_prompt(long_append.clone());
    for i in 0..350 {
        let name = format!("srv_{i:03}_{}", "m".repeat(50));
        builder = builder.mcp_server(name, |_| async { Ok(None) });
    }

    let client = ClaudeClient::connect(builder.build()).await.unwrap();
    let argv: Vec<String> =
        serde_json::from_value(client.initialize_response()["argv"].clone()).unwrap();
    let spilled = |flag: &str| {
        let prefix = format!("{flag}=");
        let path = argv
            .iter()
            .find_map(|s| s.strip_prefix(&prefix))
            .or_else(|| {
                argv.windows(2)
                    .find(|w| w[0] == flag)
                    .map(|w| w[1].as_str())
            })
            .expect("missing file argument");
        PathBuf::from(path)
    };

    let sys_path = spilled("--system-prompt-file");
    assert_eq!(fs::read_to_string(&sys_path).unwrap(), long_system);
    let settings_path = spilled("--settings");
    let settings: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    assert_eq!(settings["env"]["FIXTURE"].as_str().unwrap().len(), 36000);
    assert!(
        sys_path.exists(),
        "temp file must stay alive while child runs"
    );

    let app_path = spilled("--append-system-prompt-file");
    assert_eq!(fs::read_to_string(&app_path).unwrap(), long_append);
    assert!(
        app_path.exists(),
        "temp file must stay alive while child runs"
    );

    let mcp_path = spilled("--mcp-config");
    assert!(
        mcp_path.exists(),
        "mcp temp file must stay alive while child runs"
    );
    let mcp_json: Value = serde_json::from_slice(&fs::read(&mcp_path).unwrap()).unwrap();
    assert_eq!(mcp_json["mcpServers"].as_object().unwrap().len(), 350);

    client.close().await.unwrap();

    assert!(!settings_path.exists());
    // Temp files are owned by supervise and dropped before close() resolves.
    assert!(
        !sys_path.exists(),
        "system prompt temp file was not cleaned up"
    );
    assert!(
        !app_path.exists(),
        "append prompt temp file was not cleaned up"
    );
    assert!(
        !mcp_path.exists(),
        "mcp config temp file was not cleaned up"
    );

    // 3. Dropping a client without explicit close also cleans up spilled temp files.
    let drop_client = ClaudeClient::connect(
        base_options()
            .cli_path(&shim)
            .env("PATH", &node_dir)
            .system_prompt(long_system.clone())
            .build(),
    )
    .await
    .unwrap();
    let drop_path = PathBuf::from(
        drop_client.initialize_response()["argv"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .find_map(|s| s.strip_prefix("--system-prompt-file="))
            .expect("drop temp path"),
    );
    assert!(drop_path.exists());
    drop(drop_client);
    timeout(Duration::from_secs(3), async {
        while drop_path.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("spilled temp file leaked after dropping client");

    // 4. Unspillable over-limit argument fails with a clear error for both native and npm.
    let huge_schema = json!({
        "type": "object",
        "description": "x".repeat(40_000)
    });
    for target in [Path::new(MOCK), shim.as_path()] {
        let err = ClaudeClient::connect(
            base_options()
                .cli_path(target)
                .env("PATH", &node_dir)
                .json_schema(huge_schema.clone())
                .build(),
        )
        .await
        .err()
        .expect("unspillable >32K schema must error");
        assert!(matches!(
            err,
            Error::InvalidOption("command line exceeds Windows length limit")
        ));
    }

    // 5. Batch file with an unspillable >8K argument fails with batch length error.
    let bat = root.join("batch.bat");
    fs::write(&bat, format!("@echo off\r\n\"{MOCK}\" %*\r\n")).unwrap();
    let err = ClaudeClient::connect(
        base_options()
            .cli_path(&bat)
            .model("m".repeat(8_500))
            .build(),
    )
    .await
    .err()
    .expect("over-limit batch arg must error");
    assert!(matches!(
        err,
        Error::InvalidOption("command line exceeds Windows batch length limit")
    ));
}
