use super::*;
use crate::ClaudeOptions;
use serde_json::json;

fn merge_with_home(base: Value, sandbox: SandboxSettings, home: &str) -> Value {
    settings_json_with_home(Some(&base), Some(&sandbox), home)
        .unwrap()
        .unwrap()
}

fn dispatched_settings(builder: crate::ClaudeOptionsBuilder) -> Value {
    let options = builder.build();
    options.validate().unwrap();
    let flag = options
        .args()
        .into_iter()
        .find_map(|arg| arg.strip_prefix("--settings=").map(str::to_owned))
        .expect("missing --settings flag");
    serde_json::from_str(&flag).unwrap()
}

fn assert_invalid_redacted(base: Option<Value>, sandbox: Option<SandboxSettings>, secret: &str) {
    let err = settings_json_with_home(base.as_ref(), sandbox.as_ref(), "/home/tester").unwrap_err();
    assert!(matches!(err, Error::InvalidOption(_)));
    let rendered = format!("{err:?} {err}");
    assert!(
        !rendered.contains(secret),
        "error leaked sensitive value: {rendered}"
    );
}

#[test]
fn combined_lists_append_and_dedupe_strings_while_preserving_credential_entries() {
    let base = json!({
        "sandbox": {
            "filesystem": {
                "denyRead": ["/etc/shadow", "~/.ssh"],
                "denyWrite": ["/etc", "/usr"]
            },
            "network": {
                "deniedDomains": ["evil.example", "bad.example"]
            },
            "credentials": {
                "files": [{"path": "~/.aws/credentials", "mode": "mask"}],
                "envVars": [{"name": "API_TOKEN", "mode": "mask"}]
            }
        }
    });
    let sandbox = SandboxSettings {
        filesystem: Some(SandboxFilesystemConfig {
            deny_read: Some(vec!["~/.ssh".into(), "/var/secrets".into()]),
            deny_write: Some(vec!["/usr".into(), "/opt".into()]),
            ..Default::default()
        }),
        network: Some(SandboxNetworkConfig {
            denied_domains: Some(vec!["bad.example".into(), "blocked.example".into()]),
            ..Default::default()
        }),
        credentials: Some(SandboxCredentialsConfig {
            files: Some(vec![SandboxCredentialFileEntry::deny("~/.aws/credentials")]),
            env_vars: Some(vec![SandboxCredentialEnvVarEntry::deny("API_TOKEN")]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let merged = merge_with_home(base, sandbox, "/home/alice");
    assert_eq!(
        merged["sandbox"],
        json!({
            "filesystem": {
                "denyRead": ["/etc/shadow", "~/.ssh", "/var/secrets"],
                "denyWrite": ["/etc", "/usr", "/opt"]
            },
            "network": {
                "deniedDomains": ["evil.example", "bad.example", "blocked.example"]
            },
            "credentials": {
                "files": [
                    {"path": "~/.aws/credentials", "mode": "mask"},
                    {"path": "~/.aws/credentials", "mode": "deny"}
                ],
                "envVars": [
                    {"name": "API_TOKEN", "mode": "mask"},
                    {"name": "API_TOKEN", "mode": "deny"}
                ]
            }
        })
    );
}

#[test]
fn non_combined_lists_and_replaced_whole_objects_do_not_retain_old_entries() {
    let base = json!({
        "sandbox": {
            "excludedCommands": ["docker", "git"],
            "ignoreViolations": {"*": ["/old"], "git": ["/kept"]},
            "network": {
                "allowedDomains": ["old.example", "shared.example"],
                "allowUnixSockets": ["/var/run/old.sock"],
                "allowMachLookup": ["com.old.service"],
                "tlsTerminate": {
                    "caCertPath": "/old/ca.pem",
                    "caKeyPath": "/old/ca.key"
                }
            },
            "filesystem": {
                "allowWrite": ["/tmp/old"],
                "allowRead": ["/tmp/old-read"]
            },
            "credentials": {
                "awsPairs": [{"accessKeyIdVar": "OLD_ID", "secretAccessKeyVar": "OLD_SECRET"}],
                "sigv4": {"streaming": "passthrough", "presigned": "passthrough"}
            },
            "ripgrep": {"command": "old-rg", "args": ["--hidden"]}
        }
    });
    let sandbox = SandboxSettings {
        excluded_commands: Some(vec!["cargo".into()]),
        ignore_violations: Some(BTreeMap::from([("*".into(), vec!["/new".into()])])),
        network: Some(SandboxNetworkConfig {
            allowed_domains: Some(vec![]),
            allow_unix_sockets: Some(vec!["/var/run/new.sock".into()]),
            allow_mach_lookup: Some(vec!["com.new.service".into()]),
            tls_terminate: Some(SandboxTlsTerminateConfig {
                ca_cert_path: Some("/new/ca.pem".into()),
                ca_key_path: None,
            }),
            ..Default::default()
        }),
        filesystem: Some(SandboxFilesystemConfig {
            allow_write: Some(vec!["/tmp/new".into()]),
            allow_read: Some(vec!["/tmp/new-read".into()]),
            ..Default::default()
        }),
        credentials: Some(SandboxCredentialsConfig {
            aws_pairs: Some(vec![SandboxAwsPair::new("NEW_ID", "NEW_SECRET")]),
            sigv4: Some(SandboxSigv4Config {
                streaming: Some(SandboxSigv4Policy::Deny),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ripgrep: Some(SandboxRipgrep {
            command: "rg".into(),
            args: vec![],
        }),
        ..Default::default()
    };

    let merged = merge_with_home(base, sandbox, "/home/alice");
    assert_eq!(
        merged["sandbox"],
        json!({
            "excludedCommands": ["cargo"],
            "ignoreViolations": {"*": ["/new"], "git": ["/kept"]},
            "network": {
                "allowedDomains": [],
                "allowUnixSockets": ["/var/run/new.sock"],
                "allowMachLookup": ["com.new.service"],
                "tlsTerminate": {"caCertPath": "/new/ca.pem"}
            },
            "filesystem": {
                "allowWrite": ["/tmp/new"],
                "allowRead": ["/tmp/new-read"]
            },
            "credentials": {
                "awsPairs": [{"accessKeyIdVar": "NEW_ID", "secretAccessKeyVar": "NEW_SECRET"}],
                "sigv4": {"streaming": "deny", "presigned": "passthrough"}
            },
            "ripgrep": {"command": "rg"}
        })
    );
}

#[test]
fn filesystem_disabled_is_dropped_when_option_configures_filesystem_or_file_credentials() {
    let base = json!({"sandbox": {"filesystem": {"disabled": true}}});

    for sandbox in [
        SandboxSettings {
            filesystem: Some(SandboxFilesystemConfig::default()),
            ..Default::default()
        },
        SandboxSettings {
            credentials: Some(SandboxCredentialsConfig {
                preset: Some(SandboxCredentialsPreset::Standard),
                ..Default::default()
            }),
            ..Default::default()
        },
        SandboxSettings {
            credentials: Some(SandboxCredentialsConfig {
                files: Some(vec![SandboxCredentialFileEntry::mask("~/.netrc")]),
                ..Default::default()
            }),
            ..Default::default()
        },
    ] {
        let merged = merge_with_home(base.clone(), sandbox, "/home/alice");
        assert!(merged["sandbox"]["filesystem"].get("disabled").is_none());
    }

    // Explicit disabled: true or non-filesystem credential options keep disabled: true.
    for sandbox in [
        SandboxSettings {
            filesystem: Some(SandboxFilesystemConfig {
                disabled: Some(true),
                deny_read: Some(vec!["/secret".into()]),
                ..Default::default()
            }),
            ..Default::default()
        },
        SandboxSettings {
            credentials: Some(SandboxCredentialsConfig {
                preset: Some(SandboxCredentialsPreset::None),
                files: Some(vec![]),
                env_vars: Some(vec![SandboxCredentialEnvVarEntry::deny("SECRET_KEY")]),
                ..Default::default()
            }),
            ..Default::default()
        },
    ] {
        let merged = merge_with_home(base.clone(), sandbox, "/home/alice");
        assert_eq!(merged["sandbox"]["filesystem"]["disabled"], json!(true));
    }
}

#[test]
fn allow_read_entries_reopening_option_deny_read_are_removed_unix_and_windows() {
    let base = json!({
        "sandbox": {
            "filesystem": {
                "allowRead": [
                    "/etc/secrets",
                    "/ETC/SECRETS/key.pem",
                    "//etc/secrets/sub",
                    "/etc/other/../secrets/key.pem",
                    "/etc/secrets/**",
                    "/etc/secrets/sub/**",
                    "/etc/*",
                    "/etc/sec*",
                    "/etc/foo*",
                    "/etc/secrets/a?b",
                    "/etc/secrets/[a-z]",
                    "/etc/sub/*\nignored",
                    "relative/path",
                    "./local",
                    "~/.ssh/id_rsa",
                    "/home/alice/.aws/credentials",
                    "/etc/**",
                    "/etc/secrets2",
                    "/var/public"
                ]
            }
        }
    });
    let sandbox = SandboxSettings {
        filesystem: Some(SandboxFilesystemConfig {
            deny_read: Some(vec![
                "/etc/secrets".into(),
                "/etc/sub/token".into(),
                "/home/alice/.ssh".into(),
                "~/.aws/**".into(),
            ]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let merged = merge_with_home(base, sandbox, "/home/alice");
    assert_eq!(
        merged["sandbox"]["filesystem"]["allowRead"],
        json!(["/etc/**", "/etc/secrets2", "/var/public"])
    );

    // Windows drive paths, mixed slashes, drive-relative paths, and ~ expansion.
    let win_base = json!({
        "sandbox": {
            "filesystem": {
                "allowRead": [
                    "C:\\Users\\Alice\\.ssh\\id_ed25519",
                    "c:/users/alice/.ssh/**",
                    "~/.ssh/config",
                    "C:/Users/*",
                    "C:relative\\file",
                    "D:\\Users\\Alice\\.ssh\\id_ed25519",
                    "C:\\Users\\Alice\\.ssh2\\pub"
                ]
            }
        }
    });
    let win_sandbox = SandboxSettings {
        filesystem: Some(SandboxFilesystemConfig {
            deny_read: Some(vec!["~/.ssh".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let win_merged = merge_with_home(win_base, win_sandbox, "C:\\Users\\Alice");
    assert_eq!(
        win_merged["sandbox"]["filesystem"]["allowRead"],
        json!([
            "D:\\Users\\Alice\\.ssh\\id_ed25519",
            "C:\\Users\\Alice\\.ssh2\\pub"
        ])
    );

    // Empty option denyRead keeps existing allowRead, including relative entries.
    let empty_deny = merge_with_home(
        json!({"sandbox": {"filesystem": {"allowRead": ["relative/a", "/etc/secrets"]}}}),
        SandboxSettings {
            filesystem: Some(SandboxFilesystemConfig {
                deny_read: Some(vec![]),
                ..Default::default()
            }),
            ..Default::default()
        },
        "/home/alice",
    );
    assert_eq!(
        empty_deny["sandbox"]["filesystem"]["allowRead"],
        json!(["relative/a", "/etc/secrets"])
    );

    // Explicit option allowRead replaces base allowRead without filtering.
    let explicit_allow = merge_with_home(
        json!({"sandbox": {"filesystem": {"allowRead": ["/etc/secrets/a"]}}}),
        SandboxSettings {
            filesystem: Some(SandboxFilesystemConfig {
                deny_read: Some(vec!["/etc/secrets".into()]),
                allow_read: Some(vec!["/etc/secrets/public.crt".into()]),
                ..Default::default()
            }),
            ..Default::default()
        },
        "/home/alice",
    );
    assert_eq!(
        explicit_allow["sandbox"]["filesystem"]["allowRead"],
        json!(["/etc/secrets/public.crt"])
    );
}

#[test]
fn inline_and_typed_network_denials_are_combined_in_dispatched_settings() {
    let rule = json!({
        "domain": ["one.example", "*.two.example"],
        "access": "write",
        "path": "/api/**",
        "when": "request_method == 'POST'",
        "unless": ["/api/health", {
            "domain":"one.example", "path":["/graphql"], "mutations":[],
            "when":"request_port == 443"
        }],
        "reason": "Read only",
        "yesLasts": "session",
        "yesCovers": ["/api/*"]
    });
    let base = json!({"sandbox":{"network":{
        "deny":["base.example", "shared.example"],
        "deniedDomains":["legacy.example"],
        "httpProxyPort":8080,
        "socksProxyPort":1080
    }}});
    assert_eq!(
        dispatched_settings(ClaudeOptions::builder().settings(base.clone())),
        base
    );
    let sandbox = SandboxSettings {
        network: Some(SandboxNetworkConfig {
            deny: Some(vec![
                "shared.example".into(),
                serde_json::from_value(rule.clone()).unwrap(),
                "new.example".into(),
            ]),
            http_proxy_port: Some(9090),
            ..Default::default()
        }),
        ..Default::default()
    };
    let dispatched = dispatched_settings(ClaudeOptions::builder().settings(base).sandbox(sandbox));
    assert_eq!(
        dispatched["sandbox"]["network"],
        json!({
            "deny":["base.example", "shared.example", rule, "new.example"],
            "deniedDomains":["legacy.example"],
            "httpProxyPort":9090
        })
    );
}

#[test]
fn malformed_network_denials_fail_before_launch_without_echoing_the_rule() {
    let secret = "private.example";
    for rule in [
        json!({"domain":[], "reason":secret}),
        json!({"domain":secret,"access":"read"}),
        json!({"domain":secret,"path":[]}),
        json!({"domain":secret,"unless":[{"domain":[]}]}),
        json!({"domain":secret,"unless":[{"unknown":true}]}),
        json!({"domain":secret,"unexpected":true}),
        json!({"domain":secret,"yesCovers":[]}),
        json!({"path":secret}),
    ] {
        assert_invalid_redacted(
            Some(json!({"sandbox":{"network":{"deny":[rule]}}})),
            None,
            secret,
        );
    }
}

#[test]
fn inherited_proxy_ports_are_removed_when_network_domain_rules_are_added() {
    let base = json!({
        "sandbox": {
            "network": {
                "httpProxyPort": 8080,
                "socksProxyPort": 1080,
                "allowLocalBinding": true
            }
        }
    });

    // Empty allowedDomains, non-empty deniedDomains, and strictAllowlist: true drop both ports.
    for network in [
        SandboxNetworkConfig {
            allowed_domains: Some(vec![]),
            ..Default::default()
        },
        SandboxNetworkConfig {
            denied_domains: Some(vec!["blocked.example".into()]),
            ..Default::default()
        },
        SandboxNetworkConfig {
            deny: Some(vec!["blocked.example".into()]),
            ..Default::default()
        },
        SandboxNetworkConfig {
            strict_allowlist: Some(true),
            ..Default::default()
        },
    ] {
        let merged = merge_with_home(
            base.clone(),
            SandboxSettings {
                network: Some(network),
                ..Default::default()
            },
            "/home/alice",
        );
        let net = &merged["sandbox"]["network"];
        assert!(net.get("httpProxyPort").is_none());
        assert!(net.get("socksProxyPort").is_none());
        assert_eq!(net["allowLocalBinding"], json!(true));
    }

    // Explicitly keeping one port preserves only that port and drops the other.
    let partial_keep = merge_with_home(
        base.clone(),
        SandboxSettings {
            network: Some(SandboxNetworkConfig {
                strict_allowlist: Some(true),
                http_proxy_port: Some(9090),
                ..Default::default()
            }),
            ..Default::default()
        },
        "/home/alice",
    );
    assert_eq!(
        partial_keep["sandbox"]["network"]["httpProxyPort"],
        json!(9090)
    );
    assert!(
        partial_keep["sandbox"]["network"]
            .get("socksProxyPort")
            .is_none()
    );

    // Empty deniedDomains or strictAllowlist: false do not drop inherited proxies.
    for network in [
        SandboxNetworkConfig {
            denied_domains: Some(vec![]),
            ..Default::default()
        },
        SandboxNetworkConfig {
            deny: Some(vec![]),
            ..Default::default()
        },
        SandboxNetworkConfig {
            strict_allowlist: Some(false),
            ..Default::default()
        },
    ] {
        let merged = merge_with_home(
            base.clone(),
            SandboxSettings {
                network: Some(network),
                ..Default::default()
            },
            "/home/alice",
        );
        assert_eq!(merged["sandbox"]["network"]["httpProxyPort"], json!(8080));
        assert_eq!(merged["sandbox"]["network"]["socksProxyPort"], json!(1080));
    }
}

#[test]
fn final_dispatched_cli_settings_apply_all_python_fields_and_fail_safe_defaults() {
    let base = json!({
        "language": "en",
        "sandbox": {
            "filesystem": {
                "disabled": true,
                "allowRead": ["/etc/secrets/token", "/var/public"]
            },
            "network": {
                "allowedDomains": ["legacy.example"],
                "httpProxyPort": 3128,
                "socksProxyPort": 1080,
                "tlsTerminate": {
                    "caCertPath": "/old.crt",
                    "caKeyPath": "/old.key"
                }
            }
        }
    });

    let mut file_entry = SandboxCredentialFileEntry::mask("/etc/app/token.jwt");
    file_entry.decode = Some(SandboxCredentialDecode::Jwt);
    file_entry.mask_claims = Some(vec!["sub".into()]);
    file_entry.on_extract_no_match = Some(SandboxExtractNoMatch::Warn);
    file_entry.mask_duplicates = Some(true);
    file_entry.inject_hosts = Some(vec!["api.example".into()]);

    let mut env_entry = SandboxCredentialEnvVarEntry::mask("SERVICE_TOKEN");
    env_entry.extract = Some("Bearer (.+)".into());
    env_entry.on_extract_no_match = Some(SandboxExtractNoMatch::Error);
    env_entry.inject_hosts = Some(vec!["api.example".into()]);

    let mut aws_pair = SandboxAwsPair::new("CUSTOM_AWS_ID", "CUSTOM_AWS_SECRET");
    aws_pair.session_token_var = Some("CUSTOM_AWS_SESSION".into());

    let builder = ClaudeOptions::builder()
        .settings(base)
        .sandbox(SandboxSettings {
            network: Some(SandboxNetworkConfig {
                allowed_domains: Some(vec!["api.example".into()]),
                strict_allowlist: Some(true),
                allow_mach_lookup: Some(vec!["com.example.xpc".into()]),
                tls_terminate: Some(SandboxTlsTerminateConfig::default()),
                ..Default::default()
            }),
            filesystem: Some(SandboxFilesystemConfig {
                deny_read: Some(vec!["/etc/secrets".into()]),
                allow_managed_read_paths_only: Some(true),
                ..Default::default()
            }),
            credentials: Some(SandboxCredentialsConfig {
                preset: Some(SandboxCredentialsPreset::Standard),
                files: Some(vec![file_entry]),
                env_vars: Some(vec![env_entry]),
                allow_plaintext_inject: Some(false),
                aws_pairs: Some(vec![aws_pair]),
                sigv4: Some(SandboxSigv4Config {
                    streaming: Some(SandboxSigv4Policy::Deny),
                    presigned: Some(SandboxSigv4Policy::Passthrough),
                    sigv4a: Some(SandboxSigv4Policy::Deny),
                }),
            }),
            enable_weaker_network_isolation: Some(false),
            allow_apple_events: Some(false),
            ..SandboxSettings::enabled()
        });

    let dispatched = dispatched_settings(builder);
    assert_eq!(
        dispatched,
        json!({
            "language": "en",
            "sandbox": {
                "enabled": true,
                "failIfUnavailable": true,
                "autoAllowBashIfSandboxed": false,
                "enableWeakerNetworkIsolation": false,
                "allowAppleEvents": false,
                "network": {
                    "allowedDomains": ["api.example"],
                    "strictAllowlist": true,
                    "allowMachLookup": ["com.example.xpc"],
                    "tlsTerminate": {}
                },
                "filesystem": {
                    "allowRead": ["/var/public"],
                    "denyRead": ["/etc/secrets"],
                    "allowManagedReadPathsOnly": true
                },
                "credentials": {
                    "preset": "standard",
                    "files": [{
                        "path": "/etc/app/token.jwt",
                        "mode": "mask",
                        "onExtractNoMatch": "warn",
                        "decode": "jwt",
                        "maskClaims": ["sub"],
                        "maskDuplicates": true,
                        "injectHosts": ["api.example"]
                    }],
                    "envVars": [{
                        "name": "SERVICE_TOKEN",
                        "mode": "mask",
                        "extract": "Bearer (.+)",
                        "onExtractNoMatch": "error",
                        "injectHosts": ["api.example"]
                    }],
                    "allowPlaintextInject": false,
                    "awsPairs": [{
                        "accessKeyIdVar": "CUSTOM_AWS_ID",
                        "secretAccessKeyVar": "CUSTOM_AWS_SECRET",
                        "sessionTokenVar": "CUSTOM_AWS_SESSION"
                    }],
                    "sigv4": {
                        "streaming": "deny",
                        "presigned": "passthrough",
                        "sigv4a": "deny"
                    }
                }
            }
        })
    );
}

#[test]
fn invalid_sandbox_and_credential_configs_reject_without_leaking_values() {
    let secret = "super-secret-credential-marker";

    // Malformed base sandbox is never silently overwritten or echoed.
    assert_invalid_redacted(
        Some(json!({"sandbox": {"network": {"allowedDomains": secret}}})),
        Some(SandboxSettings {
            network: Some(SandboxNetworkConfig {
                allowed_domains: Some(vec!["ok.example".into()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        secret,
    );
    assert_invalid_redacted(
        Some(json!({"sandbox": {"unknownField": secret}})),
        Some(SandboxSettings::enabled()),
        secret,
    );
    assert_invalid_redacted(
        Some(json!({"sandbox": {"credentials": {"files": [{"path": secret, "mode": "invalid"}]}}})),
        None,
        secret,
    );
    assert_invalid_redacted(
        Some(json!({"sandbox": {"network": {"socksProxyPort": 0}}})),
        Some(SandboxSettings {
            network: Some(SandboxNetworkConfig {
                allowed_domains: Some(vec!["ok.example".into()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        secret,
    );

    // Empty required credential, TLS, and ripgrep fields are rejected cleanly.
    for sandbox in [
        SandboxSettings {
            credentials: Some(SandboxCredentialsConfig {
                files: Some(vec![SandboxCredentialFileEntry::deny("  ")]),
                ..Default::default()
            }),
            ..Default::default()
        },
        SandboxSettings {
            credentials: Some(SandboxCredentialsConfig {
                env_vars: Some(vec![SandboxCredentialEnvVarEntry::mask("")]),
                ..Default::default()
            }),
            ..Default::default()
        },
        SandboxSettings {
            credentials: Some(SandboxCredentialsConfig {
                aws_pairs: Some(vec![SandboxAwsPair {
                    access_key_id_var: secret.into(),
                    secret_access_key_var: " ".into(),
                    session_token_var: None,
                }]),
                ..Default::default()
            }),
            ..Default::default()
        },
        SandboxSettings {
            network: Some(SandboxNetworkConfig {
                tls_terminate: Some(SandboxTlsTerminateConfig {
                    ca_cert_path: Some(secret.into()),
                    ca_key_path: Some("".into()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
        SandboxSettings {
            ripgrep: Some(SandboxRipgrepConfig {
                command: " ".into(),
                args: vec![secret.into()],
            }),
            ..Default::default()
        },
    ] {
        assert_invalid_redacted(None, Some(sandbox), secret);
    }
}

#[test]
fn sandbox_uses_the_cli_home_and_normalizes_unc_separators() {
    let base = ClaudeOptions::builder()
        .env(
            if cfg!(windows) { "USERPROFILE" } else { "HOME" },
            "D:/fixture",
        )
        .settings(json!({"sandbox":{"filesystem":{"allowRead":[
            "D:/fixture/.ssh/key", "//host/share/private/file", "D:/public"
        ]}}}))
        .sandbox(SandboxSettings {
            filesystem: Some(SandboxFilesystemConfig {
                deny_read: Some(vec!["~/.ssh".into(), r"\\host\share\private".into()]),
                ..Default::default()
            }),
            ..Default::default()
        });
    let sent = dispatched_settings(base.clone());
    assert_eq!(
        sent["sandbox"]["filesystem"]["allowRead"],
        json!(["D:/public"])
    );
    let options = base
        .settings_delivery(crate::SettingsDelivery::Initialize)
        .build();
    assert_eq!(
        options.extensions.initialize_fields(&options).unwrap()["settings"],
        sent
    );
}
