use super::*;

#[test]
fn semver_requirements_preserve_ranges_and_prerelease_stable_core() {
    let manifest = json!({"id":"sample","requirements":{"paseo":"0.10.x || >=0.11.0 <0.12.0"}});
    assert!(manifest::check_version(&manifest, "0.11.0-beta.1").is_ok());
    assert!(manifest::check_version(&manifest, "0.10.9").is_ok());
    assert!(manifest::check_version(&manifest, "0.12.0").is_err());
    assert!(manifest::check_version(&json!({"id":"legacy"}), "0.8.0-beta.1").is_err());
    assert!(manifest::check_version(&json!({"id":"legacy"}), "0.7.9").is_ok());
}

#[test]
fn installation_identity_is_stricter_than_contribution_identity() {
    assert!(manifest::validate_id("sample-plugin").is_ok());
    assert!(manifest::validate_id("sample.provider").is_err());
    assert!(manifest::validate_id("sample_provider").is_err());
    assert!(manifest::validate_contribution_id("sample.provider_v2").is_ok());
    assert!(manifest::validate_contribution_id("../escape").is_err());
}

#[tokio::test]
async fn sample_manifest_rejects_unknown_requirements_and_traversing_assets() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("paseo-plugin.json");
    tokio::fs::write(
        &path,
        br#"{"id":"sample","runtime":"native","server":{"executable":"target/release/sample","args":[]},"requirements":{"paseo":">=0.11.0"},"icon":"images/logo.png"}"#,
    )
    .await
    .unwrap();
    assert_eq!(
        manifest::read(directory.path()).await.unwrap()["id"],
        "sample"
    );
    tokio::fs::write(
        &path,
        br#"{"id":"sample","runtime":"native","server":{"executable":"target/release/sample","args":[]},"requirements":{"pasoe":">=0.11.0"}}"#,
    )
    .await
    .unwrap();
    assert!(manifest::read(directory.path()).await.is_err());
    tokio::fs::write(&path, br#"{"id":"sample","runtime":"native","server":{"executable":"sample","args":[]},"icon":"../logo.png"}"#)
        .await
        .unwrap();
    assert!(manifest::read(directory.path()).await.is_err());
}

#[tokio::test]
async fn provider_icons_cannot_execute_or_fetch_external_resources() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("icon.svg");
    tokio::fs::write(&path, br##"<svg><use href="#shape"/></svg>"##)
        .await
        .unwrap();
    assert!(manifest::icon(directory.path(), "icon.svg").await.is_ok());
    for svg in [
        "<svg onload='run()'></svg>",
        "<svg><script>run()</script></svg>",
        "<svg><use href='https://example.test/payload'/></svg>",
        "<svg><style>body{}</style></svg>",
    ] {
        tokio::fs::write(&path, svg).await.unwrap();
        assert!(manifest::icon(directory.path(), "icon.svg").await.is_err());
    }
}

#[tokio::test]
async fn hooks_reject_invalid_payloads_and_unknown_events() {
    let service = PluginService::new(Weak::new());
    assert!(
        service
            .before("agent.session_open", json!({"env":{}}))
            .await
            .is_err()
    );
    assert!(service.before("not.a.hook", json!({})).await.is_err());
    let valid = json!({"title":"t","source":{"kind":"directory","path":"/repo"}});
    assert_eq!(
        service
            .before("workspace.create", valid.clone())
            .await
            .unwrap(),
        valid
    );
    for invalid in [
        json!({"source":{"kind":"directory","path":"/repo"},"requestId":"r"}),
        json!({"source":{"kind":"directory","path":"/repo"},"unknown":1}),
        json!({"source":{"kind":"elsewhere"}}),
        json!({"title":"t"}),
        json!({"source":{"kind":"worktree"},"background":"yes"}),
    ] {
        assert!(service.before("workspace.create", invalid).await.is_err());
    }
}

#[tokio::test]
async fn native_plugins_require_contained_binary_and_preserve_argument_boundaries() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("paseo-plugin.json");
    tokio::fs::write(&path, br#"{"id":"legacy"}"#)
        .await
        .unwrap();
    let error = manifest::read(directory.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("native Rust plugin release"));
    assert!(error.contains("settings and installation records are preserved"));
    let mut value = json!({"id":"sample","runtime":"native","server":{"executable":"plugin-bin","args":["two words",";not a shell",""]}});
    tokio::fs::write(&path, serde_json::to_vec(&value).unwrap())
        .await
        .unwrap();
    // Metadata may be inspected before Cargo has produced the executable.
    assert!(manifest::read(directory.path()).await.is_ok());
    assert!(manifest::native_entry(directory.path()).await.is_err());
    let binary = directory.path().join("plugin-bin");
    tokio::fs::copy(std::env::current_exe().unwrap(), &binary)
        .await
        .unwrap();
    let entry = manifest::native_entry(directory.path()).await.unwrap();
    assert_eq!(entry.args, ["two words", ";not a shell", ""]);
    assert_eq!(
        entry.executable,
        tokio::fs::canonicalize(&binary).await.unwrap()
    );
    tokio::fs::write(&binary, b"#!/usr/bin/env node\n")
        .await
        .unwrap();
    assert!(
        manifest::native_entry(directory.path())
            .await
            .unwrap_err()
            .to_string()
            .contains("not a script")
    );
    for executable in [
        "../escape",
        "/absolute",
        "C:\\escape",
        "dir/../escape",
        "dir//file",
        "./file",
    ] {
        value["server"]["executable"] = json!(executable);
        tokio::fs::write(&path, serde_json::to_vec(&value).unwrap())
            .await
            .unwrap();
        assert!(
            manifest::read(directory.path()).await.is_err(),
            "{executable}"
        );
    }
}

#[tokio::test]
async fn native_manifest_rejects_invalid_argument_vectors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("paseo-plugin.json");
    for args in [
        Value::Null,
        json!("--flag value"),
        json!([1]),
        json!(["bad\u{0}argument"]),
    ] {
        let value = json!({"id":"sample","runtime":"native","server":{"executable":"plugin-bin","args":args}});
        tokio::fs::write(&path, serde_json::to_vec(&value).unwrap())
            .await
            .unwrap();
        assert!(manifest::read(directory.path()).await.is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn native_executable_symlinks_cannot_escape_installation() {
    let directory = tempfile::tempdir().unwrap();
    tokio::fs::write(
        directory.path().join("paseo-plugin.json"),
        br#"{"id":"sample","runtime":"native","server":{"executable":"plugin-bin","args":[]}}"#,
    )
    .await
    .unwrap();
    std::os::unix::fs::symlink(
        std::env::current_exe().unwrap(),
        directory.path().join("plugin-bin"),
    )
    .unwrap();
    assert!(
        manifest::native_entry(directory.path())
            .await
            .unwrap_err()
            .to_string()
            .contains("escapes")
    );
}

#[test]
fn log_tail_bounds_entries_and_utf8_without_losing_sequence() {
    let service = PluginService::new(Weak::new());
    for _ in 0..600 {
        service.append_log("muse-provider", "stdout", "message");
    }
    let logs = service.get_logs("muse-provider").unwrap();
    assert_eq!(logs.len(), 500);
    assert_eq!(logs[0]["sequence"], 101);
    service.append_log("muse-provider", "stderr", &"한".repeat(6000));
    let logs = service.get_logs("muse-provider").unwrap();
    let message = logs.last().unwrap()["message"].as_str().unwrap();
    assert!(message.len() <= 16384);
    assert!(message.chars().all(|character| character == '한'));
}

#[tokio::test]
async fn corrupt_managed_registry_does_not_block_local_plugin_loading() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let home = temporary.path().join("daemon");
    let directory = temporary.path().join("local");
    tokio::fs::create_dir_all(home.join("plugins")).await?;
    tokio::fs::create_dir_all(&directory).await?;
    let registry = home.join("plugins/sources.json");
    let corrupt = br#"{"unusable":{"kind":"not-a-source"}}"#;
    tokio::fs::write(&registry, corrupt).await?;
    tokio::fs::write(
        home.join("config.json"),
        json!({"plugins":{"local":{"source":"directory","path":directory}}}).to_string(),
    )
    .await?;
    tokio::fs::write(directory.join("paseo-plugin.json"), b"{").await?;
    let app = crate::state::AppState::new(
        home,
        temporary.path().join("user"),
        temporary.path().join("bin/psess"),
    );
    app.config.initialize_with_overrides(&json!({})).await?;
    app.plugins.initialize().await?;

    let local = app.plugins.item("local").await?;
    assert_eq!(local["status"], "failed");
    assert!(local["error"].as_str().unwrap().contains("manifest"));
    let error = app.plugins.remove_plugin("local").await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Managed plugin sources are unavailable")
    );
    assert!(app.plugins.item("local").await.is_ok());
    assert_eq!(tokio::fs::read(&registry).await?.as_slice(), corrupt);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn concurrent_handshakes_publish_in_configured_order() {
    let service = PluginService::new(Weak::new());
    let completed = Mutex::new(Vec::new());
    // Deliberately use non-lexical configuration order and reverse completion.
    let configured = [("z-first", 30), ("a-second", 20), ("m-third", 10)];
    let startups = stream::iter(configured)
        .map(|(id, delay)| {
            let completed = &completed;
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                completed.lock().unwrap().push(id);
                (
                    id.to_owned(),
                    Ok(PreparedPlugin {
                        directory: PathBuf::new(),
                        manifest: json!({"id":id}),
                        metadata: json!({}),
                        worker: None,
                    }),
                )
            }
        })
        .buffered(STARTUP_CONCURRENCY)
        .inspect(|(id, _)| {
            let loaded = service.loaded.read().unwrap();
            match id.as_str() {
                "z-first" => assert!(loaded.is_empty()),
                "a-second" => {
                    assert!(loaded.contains_key("z-first"));
                    assert!(!loaded.contains_key("m-third"));
                }
                "m-third" => assert_eq!(loaded.len(), 2),
                _ => unreachable!(),
            }
        });
    service.publish_startups(startups).await;
    assert_eq!(
        *completed.lock().unwrap(),
        ["m-third", "a-second", "z-first"]
    );
    assert_eq!(service.loaded.read().unwrap().len(), 3);
    assert!(service.errors.read().unwrap().is_empty());
}
