use super::*;

#[test]
fn hooks_cannot_silently_disappear_in_bare_mode() {
    let hooks = ClaudeOptions::builder()
        .env_clear()
        .hook(HookEvent::PreToolUse, None, |_| async {
            HookOutput::deny("blocked")
        });
    assert!(matches!(
        hooks.clone().bare(true).build().validate(),
        Err(Error::InvalidOption(_))
    ));
    let simple = hooks.env("CLAUDE_CODE_SIMPLE", "1");
    assert!(matches!(
        simple.clone().build().validate(),
        Err(Error::InvalidOption(_))
    ));
    assert!(
        simple
            .env_remove("CLAUDE_CODE_SIMPLE")
            .build()
            .validate()
            .is_ok()
    );
    assert!(
        ClaudeOptions::builder()
            .bare(true)
            .build()
            .validate()
            .is_ok()
    );
}

#[test]
fn options_are_separate_from_the_user_message() {
    let options = ClaudeOptions::builder()
        .model("sonnet")
        .system_prompt("--dangerously-skip-permissions")
        .tools(Vec::<String>::new())
        .permission_mode(PermissionMode::Plan)
        .can_use_tool(|_| async { PermissionDecision::allow() })
        .build();
    let args = options.args();
    assert!(
        args.windows(2)
            .any(|w| w == ["--permission-prompt-tool", "stdio"])
    );
    assert!(args.contains(&"--permission-mode=plan".into()));
    assert!(args.contains(&"--tools=".into()));
    assert!(args.contains(&"--system-prompt=--dangerously-skip-permissions".into()));
    assert!(!args.contains(&"--dangerously-skip-permissions".into()));
    assert!(
        !ClaudeOptions::default()
            .args()
            .iter()
            .any(|s| s == "--permission-prompt-tool")
    );
}

fn checked(builder: ClaudeOptionsBuilder) -> ClaudeOptions {
    let options = builder.build();
    options.validate().unwrap();
    options
}

#[test]
fn typed_permission_prompts_preserve_explicit_host_and_reject_overrides() {
    let host = checked(
        ClaudeOptions::builder()
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .permission_prompts(PermissionPrompts::Host),
    );
    assert!(host.args().contains(&"--permission-prompts=host".into()));
    assert!(host.handlers.needs_bidirectional_input());
    invalid(
        ClaudeOptions::builder()
            .permission_prompts(PermissionPrompts::None)
            .extra_args(["--permission-prompts=host"]),
    );
}

#[test]
fn aliases_and_per_task_stop_are_opt_in_initialize_fields() {
    let base = ClaudeOptions::builder().per_task_stop_affordance(true);
    let opts = checked(base.clone().tool_aliases([("A", "B"), ("B", "A")]));
    let fields = opts.extensions.initialize_fields(&opts).unwrap();
    assert_eq!(fields["toolAliases"], json!({"A":"B","B":"A"}));
    assert_eq!(fields["perTaskStopAffordance"], true);
    assert_eq!(opts.args(), ClaudeOptions::default().args());
    let disabled = checked(base.per_task_stop_affordance(false));
    assert!(
        disabled
            .extensions
            .initialize_fields(&disabled)
            .unwrap()
            .is_empty()
    );
    for bad in ["", " ", "secret\r", "a b"] {
        invalid(ClaudeOptions::builder().tool_aliases([(bad, "Read")]));
        invalid(ClaudeOptions::builder().tool_aliases([("Read", bad)]));
    }
}

fn invalid(builder: ClaudeOptionsBuilder) {
    let err = builder.build().validate().unwrap_err();
    assert!(matches!(err, Error::InvalidOption(_)));
    assert!(!format!("{err:?} {err}").contains("secret"));
}

#[test]
fn default_options_use_cli_preset_and_omit_checkpoint_env() {
    for options in [ClaudeOptions::default(), ClaudeOptions::builder().build()] {
        options.validate().unwrap();
        assert_eq!(
            options.args(),
            [
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
            ]
        );
        assert!(options.env_override(FILE_CHECKPOINTING_ENV).is_none());
    }
}

#[test]
fn tools_distinguish_omission_preset_and_explicit_lists() {
    let flags = |builder| {
        checked(builder)
            .args()
            .into_iter()
            .filter(|arg| arg.starts_with("--tools="))
            .collect::<Vec<_>>()
    };
    let base = ClaudeOptions::builder();
    assert!(flags(base.clone()).is_empty());
    let preset = base.clone().tools(ToolsPreset::ClaudeCode);
    assert_eq!(flags(preset.clone()), ["--tools=default"]);
    assert_eq!(
        flags(preset.clone().tools(Vec::<String>::new())),
        ["--tools="]
    );
    assert_eq!(
        flags(preset.tools(["Read", "Glob"].into_iter().map(String::from))),
        ["--tools=Read,Glob"]
    );

    let config = json!({"type":"preset","preset":"claude_code"});
    let tools: Tools = serde_json::from_value(config.clone()).unwrap();
    assert_eq!(serde_json::to_value(&tools).unwrap(), config);
    assert_eq!(
        flags(base.tools(["Read"]).tools(tools)),
        ["--tools=default"]
    );
    let list: Tools = serde_json::from_value(json!(["Read", "Glob"])).unwrap();
    assert_eq!(list, Tools::from(["Read", "Glob"]));
    assert!(serde_json::from_value::<Tools>(json!({"type":"preset","preset":"other"})).is_err());
}

#[test]
fn client_app_validates_the_effective_label_without_echoing_it() {
    let base = ClaudeOptions::builder().env_clear();
    for label in [
        "",
        "my-app",
        "@org/my.app_2",
        "@org/app/1!2.3-rc+4",
        &"a".repeat(128),
    ] {
        let opts = checked(
            base.clone()
                .client_app(label)
                .env(CLIENT_APP_ENV, "ignored"),
        );
        assert_eq!(
            opts.child_env(CLIENT_APP_ENV).as_deref(),
            Some(OsStr::new(label))
        );
        assert_eq!(opts.args(), ClaudeOptions::default().args());
    }
    for label in [
        "secret\r\n",
        "a\0b",
        "应用",
        "a b",
        "a,b",
        "a(b)",
        "./path",
        "/path",
        "-app",
        "a/",
        "a/.1",
        "a/b/c",
        "@org",
        "@/app",
        "@org//1",
        "a+b",
        &"a".repeat(129),
    ] {
        invalid(base.clone().client_app(label));
    }
    invalid(base.env(CLIENT_APP_ENV, "secret with spaces"));
    invalid(ClaudeOptions::builder().client_app("app").custom_transport(
        crate::CustomTransport::new(|_| Ok((tokio::io::empty(), tokio::io::sink()))),
    ));
}

#[test]
fn prompt_selection_preserves_appended_instructions() {
    let base = ClaudeOptions::builder().append_system_prompt("extra");
    let full = checked(base.clone()).args();
    assert!(full.contains(&"--append-system-prompt=extra".into()));
    assert!(!full.iter().any(|arg| arg.starts_with("--system-prompt")));

    let minimal = base.clone().minimal_system_prompt();
    let args = checked(minimal.clone()).args();
    assert_eq!(args, checked(base.clone().system_prompt("")).args());
    assert!(args.contains(&"--system-prompt=".into()));
    assert!(args.contains(&"--append-system-prompt=extra".into()));
    assert_eq!(checked(minimal.clone().claude_code_preset()).args(), full);
    assert_eq!(
        checked(minimal.system_prompt("custom")).args(),
        checked(base.system_prompt("custom")).args()
    );
}

#[test]
fn custom_prompt_blocks_and_files_replace_each_other_without_flattening() {
    let blocks = ["static", SYSTEM_PROMPT_DYNAMIC_BOUNDARY, "dynamic\ncontent"];
    let builder = ClaudeOptions::builder()
        .system_prompt_file("old.md")
        .system_prompt_blocks(blocks)
        .system_prompt_snapshot(false);
    let options = checked(builder.clone());
    let fields = options.extensions.initialize_fields(&options).unwrap();
    assert_eq!(
        fields["systemPrompt"],
        json!([
            "static",
            "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__",
            "dynamic\ncontent"
        ])
    );
    assert_eq!(fields["systemPromptSnapshot"], false);
    assert!(
        !options
            .args()
            .iter()
            .any(|a| a.starts_with("--system-prompt") || a.contains("dynamic"))
    );
    invalid(builder.clone().exclude_dynamic_sections(true));
    let file = builder.system_prompt_file("--prompts/代码 审核.md");
    let options = checked(file.clone());
    assert!(
        !options
            .extensions
            .initialize_fields(&options)
            .unwrap()
            .contains_key("systemPrompt")
    );
    assert!(
        options
            .args()
            .contains(&"--system-prompt-file=--prompts/代码 审核.md".into())
    );
    assert_eq!(
        checked(file.clone().claude_code_preset()).args(),
        ClaudeOptions::default().args()
    );
    invalid(file.exclude_dynamic_sections(true));
    invalid(ClaudeOptions::builder().system_prompt_file("secret\0.md"));
    invalid(ClaudeOptions::builder().system_prompt_file("  "));
    invalid(ClaudeOptions::builder().system_prompt_blocks([SYSTEM_PROMPT_DYNAMIC_BOUNDARY; 2]));
}

#[test]
fn max_budget_usd_requires_a_positive_finite_amount() {
    for amount in [0.0, -0.0, -1.25, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        invalid(ClaudeOptions::builder().max_budget_usd(amount));
    }
    let opts = checked(ClaudeOptions::builder().max_budget_usd(1.5));
    assert!(opts.args().contains(&"--max-budget-usd=1.5".into()));
}

#[test]
fn effort_levels_map_to_cli_and_serde_values() {
    for (effort, expected) in [
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::XHigh, "xhigh"),
        (Effort::Max, "max"),
    ] {
        assert_eq!(effort.as_str(), expected);
        assert_eq!(json!(effort), expected);
        assert_eq!(
            serde_json::from_value::<Effort>(json!(expected)).unwrap(),
            effort
        );
        let options = checked(ClaudeOptions::builder().effort(effort));
        assert!(options.args().contains(&format!("--effort={expected}")));
    }
}

#[test]
fn thinking_flags_are_mutually_exclusive() {
    for (config, json, flag) in [
        (
            ThinkingConfig::Adaptive,
            json!({"type":"adaptive"}),
            "--thinking=adaptive",
        ),
        (
            ThinkingConfig::Enabled {
                budget_tokens: 2048,
            },
            json!({"type":"enabled","budget_tokens":2048}),
            "--max-thinking-tokens=2048",
        ),
        (
            ThinkingConfig::Disabled,
            json!({"type":"disabled"}),
            "--thinking=disabled",
        ),
    ] {
        assert_eq!(json!(config), json);
        assert_eq!(
            serde_json::from_value::<ThinkingConfig>(json).unwrap(),
            config
        );
        let args = checked(ClaudeOptions::builder().thinking(config)).args();
        let flags: Vec<_> = args
            .iter()
            .filter(|arg| arg.contains("thinking"))
            .map(String::as_str)
            .collect();
        assert_eq!(flags, [flag]);
    }
    invalid(ClaudeOptions::builder().thinking(ThinkingConfig::Enabled { budget_tokens: 0 }));
    for (display, value) in [
        (ThinkingDisplay::Omitted, "omitted"),
        (ThinkingDisplay::Summarized, "summarized"),
        (ThinkingDisplay::Highlights, "highlights"),
    ] {
        let opts = ClaudeOptions::builder().thinking_display(display);
        invalid(opts.clone().thinking(ThinkingConfig::Disabled));
        assert!(
            checked(opts.thinking(ThinkingConfig::Adaptive))
                .args()
                .contains(&format!("--thinking-display={value}"))
        );
    }
}

#[test]
fn external_mcp_can_use_stdin_without_a_temporary_file_or_argv_payload() {
    let server = || crate::McpServerConfig::Http {
        url: "https://example.invalid".into(),
        headers: BTreeMap::from([("X-Private".into(), "private-value".into())]),
    };
    let builder = ClaudeOptions::builder()
        .mcp_servers_delivery(McpServersDelivery::Initialize)
        .settings_delivery(SettingsDelivery::Initialize)
        .settings(json!({}));
    let mut opts = checked(
        builder.clone().external_mcp_server(
            "search",
            server()
                .with_timeout(Duration::from_millis(2500))
                .with_always_load(false),
        ),
    );
    assert!(opts.prepare_mcp().unwrap().is_none());
    let flags = opts.args();
    assert_eq!(
        flags.iter().filter(|s| *s == "--await-initialize").count(),
        1
    );
    assert!(
        !flags
            .iter()
            .any(|s| s.contains("private-value") || s == "--mcp-config")
    );
    let init = opts.extensions.initialize_fields(&opts).unwrap();
    assert_eq!(
        init["mcpServers"]["search"],
        json!({"type":"http","url":"https://example.invalid",
        "headers":{"X-Private":"private-value"},"timeout":2500,"alwaysLoad":false})
    );
    let bad =
        builder.external_mcp_server("search", server().with_timeout(Duration::from_millis(999)));
    assert!(bad.build().validate().is_err());
}

#[test]
fn json_schema_validates_offline_and_attaches_flag_value() {
    let schema = json!({"type":"object","$defs":{"count":{"type":"integer","minimum":1}},
        "properties":{"n":{"$ref":"#/$defs/count"}},"required":["n"]});
    let args = checked(ClaudeOptions::builder().json_schema(schema.clone())).args();
    assert!(args.contains(&format!("--json-schema={schema}")));
    assert!(!args.iter().any(|a| a == "--json-schema"));
    for bad in [
        json!(true),
        json!([]),
        json!({"type":"string"}),
        json!({"type":"object","$ref":"file:///secret-schema.json"}),
        json!({"type":"object","$ref":"https://example.invalid/secret.json"}),
        json!({"type":"object","required":"not-an-array"}),
    ] {
        invalid(ClaudeOptions::builder().json_schema(bad));
    }
}

#[test]
fn session_identity_must_be_unambiguous() {
    let id = "deddbaa2-8ea5-48e5-8e20-8dea376112d0";
    let base = ClaudeOptions::builder();
    let resume = base.clone().resume("--session-flag-like");
    let cont = base.clone().continue_conversation(true);
    let fork = base.clone().fork_session(true);
    invalid(base.clone().session_id("../invalid"));
    invalid(fork.clone());
    invalid(cont.clone().resume("id"));
    invalid(cont.clone().resume("id").fork_session(true));
    invalid(cont.clone().session_id(id));
    invalid(resume.clone().session_id(id));
    assert!(
        !checked(fork.fork_session(false))
            .args()
            .contains(&"--fork-session".into())
    );
    let continued = checked(cont.clone()).args();
    assert!(continued.contains(&"--continue".into()));
    assert!(!continued.contains(&"--fork-session".into()));
    assert!(
        checked(base.session_id(id))
            .args()
            .contains(&format!("--session-id={id}"))
    );
    for (source, expected) in [
        (resume, "--resume=--session-flag-like"),
        (cont, "--continue"),
    ] {
        let args = checked(source.fork_session(true).session_id(id)).args();
        assert!(args.contains(&expected.into()));
        assert!(!args.contains(&"--session-flag-like".into()));
        assert!(args.contains(&"--fork-session".into()));
        assert!(args.contains(&format!("--session-id={id}")));
    }
}

#[test]
fn file_checkpointing_survives_env_clear_and_always_replays_prompts() {
    let base = ClaudeOptions::builder();
    let checkpoint = base.clone().enable_file_checkpointing(true);
    let replayed = |opts: &ClaudeOptions| opts.args().contains(&"--replay-user-messages".into());
    let env = |opts: &ClaudeOptions| opts.env_override(FILE_CHECKPOINTING_ENV).cloned();
    let key = FILE_CHECKPOINTING_ENV;
    for cleared in [
        checkpoint.clone().env_clear(),
        base.clone().env_clear().enable_file_checkpointing(true),
        checkpoint.clone().env(key, "0").env_clear(),
    ] {
        let opts = checked(cleared);
        assert!(!opts.inherit_env);
        assert!(replayed(&opts));
        assert_eq!(env(&opts), Some(Some("1".into())));
    }
    assert_eq!(env(&checked(checkpoint.clone())), Some(Some("1".into())));
    assert!(replayed(&checked(
        checkpoint.clone().replay_user_messages(false)
    )));
    for truthy in ["1", "true", "TRUE"] {
        let opts = checked(checkpoint.clone().env(key, truthy));
        assert_eq!(env(&opts), Some(Some(truthy.into())));
    }
    for conflicting in [
        checkpoint.clone().env(key, "0"),
        checkpoint.clone().env(key, ""),
        base.clone()
            .env(key, "false")
            .enable_file_checkpointing(true),
        checkpoint.clone().env_remove(key),
        base.clone().env_remove(key).enable_file_checkpointing(true),
    ] {
        invalid(conflicting);
    }
    #[cfg(windows)]
    invalid(checkpoint.clone().env(key.to_ascii_lowercase(), "0"));
    let off = checkpoint.enable_file_checkpointing(false);
    let opts = checked(off.clone());
    assert!(!replayed(&opts));
    assert!(env(&opts).is_none());
    assert_eq!(
        env(&checked(
            base.clone()
                .env(key, "0")
                .enable_file_checkpointing(true)
                .enable_file_checkpointing(false)
        )),
        Some(Some("0".into()))
    );
    for builder in [base, off] {
        let opts = checked(builder.replay_user_messages(true));
        assert!(replayed(&opts));
        assert!(env(&opts).is_none());
    }
}

#[test]
fn resume_guards_and_extra_flags_do_not_override_protocol() {
    let a = "11111111-2222-3333-4444-555555555555";
    let b = "91111111-2222-3333-4444-555555555555";
    let base = ClaudeOptions::builder().resume("saved");
    invalid(ClaudeOptions::builder().resume_session_at(a));
    invalid(base.clone().resume_drops_turn(b));
    invalid(base.clone().resume_session_at("bad"));
    invalid(base.clone().resume_session_at(a).resume_drops_turn("bad"));
    invalid(base.clone().max_message_bytes(0));
    invalid(
        base.clone()
            .wait_for_background_agents(true)
            .env("CLAUDE_CODE_SDK_READS_SESSION_STATE", "0"),
    );
    for flag in [
        "--input-format=secret",
        "--settings=secret",
        "--bare",
        "positional",
        "--bad flag",
    ] {
        invalid(base.clone().extra_args([flag]));
    }
    let options = checked(
        base.resume_session_at(a)
            .resume_drops_turn(b)
            .extra_args(["--future", "--future-value=--bare"]),
    );
    let args = options.args();
    assert!(args.contains(&format!("--resume-session-at={a}")));
    assert!(args.contains(&format!("--resume-drops-turn={b}")));
    assert!(args.ends_with(&["--future".into(), "--future-value=--bare".into()]));
}

#[test]
fn startup_mcp_credentials_stay_off_argv() {
    let server = crate::McpServerConfig::Http {
        url: "https://example.invalid".into(),
        headers: BTreeMap::from([("X-Demo".into(), "secret".into())]),
    };
    let base = ClaudeOptions::builder().external_mcp_server("docs", server);
    invalid(base.clone().mcp_server("docs", |_| async { Ok(None) }));
    invalid(base.clone().mcp_config_file("--bare"));
    let mut opts = checked(base.mcp_config_file("local.json"));
    let file = opts.prepare_mcp().unwrap().unwrap();
    assert!(!opts.args().iter().any(|s| s.contains("secret")));
    let config: Value = serde_json::from_reader(file.reopen().unwrap()).unwrap();
    assert_eq!(config["mcpServers"]["docs"]["headers"]["X-Demo"], "secret");
    let path = file.path().to_owned();
    drop(file);
    assert!(!path.exists());
}

#[test]
fn permission_prompt_tool_auto_fallback_and_mcp_tool_policies_validate() {
    let prompt_tool = checked(
        ClaudeOptions::builder()
            .permission_prompt_tool_name("mcp__approver__approve")
            .ask_when_auto_mode_cannot_check(true),
    );
    assert!(
        prompt_tool
            .args()
            .contains(&"--permission-prompt-tool=mcp__approver__approve".into())
    );
    assert!(prompt_tool.ask_when_auto_mode_cannot_check);

    // Mutually exclusive with can_use_tool; rejects invalid tool names.
    invalid(
        ClaudeOptions::builder()
            .can_use_tool(|_| async { PermissionDecision::allow() })
            .permission_prompt_tool_name("mcp__approver__approve"),
    );
    for bad_name in ["", "  ", "bad name", "bad\nname"] {
        invalid(ClaudeOptions::builder().permission_prompt_tool_name(bad_name));
    }

    // Per-tool policies on SDK server and external HTTP server.
    let sdk = McpServer::new("tools", "1.0.0")
        .unwrap()
        .always_ask_tool("approve_me")
        .unwrap();
    let opts = checked(ClaudeOptions::builder().sdk_mcp_server(sdk));
    assert_eq!(
        opts.handlers.server_tools["tools"],
        [McpServerToolPolicy::always_ask("approve_me")]
    );

    // Unregistered SDK server or SDK always_allow fails validation.
    invalid(
        ClaudeOptions::builder()
            .sdk_mcp_server_tool_policies("missing", [McpServerToolPolicy::always_ask("x")]),
    );
    invalid(
        ClaudeOptions::builder()
            .mcp_server("raw", |_| async { Ok(None) })
            .sdk_mcp_server_tool_policies("raw", [McpServerToolPolicy::always_allow("x")]),
    );

    // External HTTP server accepts per-tool policies; stdio rejects them; SDK rejected in external_mcp_server.
    let http_with_policies = crate::McpServerConfig::Http {
        url: "https://example.invalid".into(),
        headers: BTreeMap::new(),
    }
    .with_tool_policies([
        McpServerToolPolicy::always_allow("read")
            .with_org_max_permission(crate::McpOrgMaxPermission::Ask),
        McpServerToolPolicy::always_deny("delete"),
    ]);
    let mut ext = checked(ClaudeOptions::builder().external_mcp_server("api", http_with_policies));
    let file = ext.prepare_mcp().unwrap().unwrap();
    let config: Value = serde_json::from_reader(file.reopen().unwrap()).unwrap();
    assert_eq!(
        config["mcpServers"]["api"]["tools"],
        json!([
            { "name": "read", "permission_policy": "always_allow", "org_max_permission": "ask" },
            { "name": "delete", "permission_policy": "always_deny" }
        ])
    );

    invalid(
        ClaudeOptions::builder().external_mcp_server(
            "bad-stdio",
            crate::McpServerConfig::Stdio {
                command: "echo".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            }
            .with_tool_policies([McpServerToolPolicy::always_ask("x")]),
        ),
    );
    invalid(
        ClaudeOptions::builder().external_mcp_server(
            "bad-sdk",
            crate::McpServerConfig::ExistingSdk
                .with_tool_policies([McpServerToolPolicy::always_ask("x")]),
        ),
    );
}

#[test]
fn background_ceiling_matches_child_environment_and_timer_range() {
    const NAME: &str = "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS";
    let base = ClaudeOptions::builder().env_clear();
    for (value, ms) in [
        ("0", None),
        (" 250 ", Some(250)),
        ("-100", Some(600_000)),
        ("invalid", Some(600_000)),
        ("3000000000", Some(2_147_483_647)),
    ] {
        assert_eq!(
            checked(base.clone().env(NAME, value)).background_wait_ceiling(),
            ms.map(Duration::from_millis)
        );
    }
    let options = checked(
        base.clone()
            .env(NAME, "100")
            .background_wait_ceiling(Duration::ZERO),
    );
    assert_eq!(options.background_wait_ceiling(), None);
    assert_eq!(options.child_env(NAME), Some("0".into()));
    invalid(
        base.clone()
            .background_wait_ceiling(Duration::from_nanos(1)),
    );
    invalid(base.background_wait_ceiling(Duration::from_millis(2_147_483_648)));
}
