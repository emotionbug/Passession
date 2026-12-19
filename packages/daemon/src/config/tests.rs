use super::{storage, transactions};
use serde_json::json;

#[test]
fn web_ui_defaults_off_and_resolves_persisted_and_environment_settings() {
    use super::{resolve, schema};
    use std::{collections::BTreeMap, path::Path};

    assert_eq!(schema::defaults()["daemon"]["web"]["enabled"], false);
    let home = Path::new("/unused");
    let resolve =
        |persisted: &_, env: &_| resolve::resolve(home, home, persisted, env, &json!({})).unwrap();
    let defaults = resolve(&json!({}), &BTreeMap::new());
    assert_eq!(resolve::mutable(&defaults)["web"], json!({"enabled":false}));

    let patch = transactions::supported_patch(json!({"web":{"enabled":true}}), false).unwrap();
    let mutable = transactions::next_mutable(&resolve::mutable(&defaults), &patch, &[]);
    assert_eq!(
        resolve::apply_mutable(&defaults, &mutable)["webEnabled"],
        true
    );
    let persisted = transactions::persist_patch(&json!({}), &patch, &[]).unwrap();
    assert_eq!(persisted["daemon"]["web"]["enabled"], true);
    assert_eq!(resolve(&persisted, &BTreeMap::new())["webEnabled"], true);

    let env = BTreeMap::from([("PSESS_WEB_ENABLED".into(), "off".into())]);
    let overridden = resolve(&persisted, &env);
    assert_eq!(overridden["webEnabled"], false);
    assert_eq!(
        overridden["configReload"]["overrideControlledPaths"],
        json!(["daemon.web.enabled"])
    );
    assert!(transactions::supported_patch(json!({"web":{"enabled":"true"}}), false).is_err());
}

#[test]
fn malformed_persisted_configuration_is_not_replaced() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    std::fs::write(&path, "{\"daemon\":").unwrap();
    assert!(storage::read(home.path(), true, true).is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "{\"daemon\":");
}

/// A stored setting this build cannot use is left out of what is loaded and named, so the
/// rest still loads. The file keeps it until a save replaces the file, and that save first
/// keeps the replaced file beside it.
#[test]
fn unusable_settings_are_left_out_on_read_and_kept_beside_the_file_on_save() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    let original = json!({
        "version":1,
        "daemon":{"listen":"127.0.0.1:6767","git":{"maxProcessConcurrency":"many"}},
        "log":{"level":"verbose","format":"json"}
    })
    .to_string();
    std::fs::write(&path, &original).unwrap();
    let (loaded, ignored) = storage::read_reporting(home.path(), true, true).unwrap();
    assert_eq!(
        loaded,
        json!({"version":1,"daemon":{"listen":"127.0.0.1:6767","git":{}},"log":{"format":"json"}})
    );
    assert_eq!(
        ignored,
        [
            "daemon.git.maxProcessConcurrency: Expected number",
            "log.level: Expected one of trace, debug, info, warn, error, fatal",
        ]
    );
    assert_eq!(storage::read(home.path(), true, true).unwrap(), loaded);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    let kept = home.path().join("config.json.invalid");
    assert!(!kept.exists());

    let mut edited = loaded.clone();
    edited["daemon"]["appendSystemPrompt"] = json!("saved from the app");
    storage::save(home.path(), &edited).unwrap();
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), original);
    assert_eq!(
        storage::read_reporting(home.path(), false, false).unwrap(),
        (edited.clone(), vec![])
    );
    // A file that is usable in full is replaced without another copy.
    std::fs::remove_file(&kept).unwrap();
    storage::save(home.path(), &loaded).unwrap();
    assert!(!kept.exists());

    // A setting that fails closed is never left out: nothing loads.
    std::fs::write(
        &path,
        r#"{"daemon":{"auth":{"password":"plain"},"tray":1}}"#,
    )
    .unwrap();
    assert!(storage::read_reporting(home.path(), true, true).is_err());
}

/// The daemon starts and reloads with a stored setting it cannot use, runs with the rest, and
/// names what it left out: once after startup, and in every reload report.
#[tokio::test]
async fn startup_and_reload_run_without_an_unusable_setting_and_name_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("daemon");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.json"),
        r#"{"version":1,"daemon":{"appendSystemPrompt":"kept"},"log":{"level":"verbose"}}"#,
    )
    .unwrap();
    let app = crate::state::AppState::new(
        home,
        dir.path().join("user"),
        dir.path().join("bin").join("psess"),
    );
    app.config.initialize().await.unwrap();
    let ignored = ["log.level: Expected one of trace, debug, info, warn, error, fatal"];
    assert_eq!(app.config.take_startup_ignored(), ignored);
    assert!(app.config.take_startup_ignored().is_empty());
    assert_eq!(app.config.snapshot()["appendSystemPrompt"], "kept");
    assert!(app.config.snapshot()["log"].get("level").is_none());

    let report = app.config.reload().await.unwrap();
    assert_eq!(report["ignoredSettings"], json!(ignored));
    assert_eq!(report["appliedPaths"], json!([]));
    assert_eq!(report["restartRequiredPaths"], json!([]));
}

#[tokio::test]
async fn legacy_relay_settings_are_ignored_on_read_and_rejected_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("daemon");
    std::fs::create_dir(&home).unwrap();
    let path = home.join("config.json");
    let original = json!({
        "version": 1,
        "daemon": {
            "listen": "127.0.0.1:17849",
            "hostnames": ["direct.example"],
            "relay": {"enabled": true, "endpoint": "obsolete.example"}
        },
        "app": {"baseUrl": "https://obsolete.example"},
        "agents": {"providers": {"claude": {"enabled": false}}}
    });
    std::fs::write(&path, original.to_string()).unwrap();
    let app = crate::state::AppState::new(
        home.clone(),
        dir.path().join("user"),
        dir.path().join("bin").join("psess"),
    );
    app.config.initialize().await.unwrap();
    let ignored = ["daemon.relay: Relay is no longer supported"];
    assert_eq!(app.config.take_startup_ignored(), ignored);
    assert_eq!(
        app.config.reload().await.unwrap()["ignoredSettings"],
        json!(ignored)
    );
    let config = app.config.mutable_snapshot();
    assert!(config.get("relay").is_none());
    assert!(config.get("app").is_none());
    assert_eq!(config["providers"], original["agents"]["providers"]);
    assert_eq!(
        super::configured_listen(&home).await.unwrap(),
        "127.0.0.1:17849"
    );

    let patch = json!({"relay":{"enabled":true}, "appendSystemPrompt":"must not apply"});
    assert!(app.config.patch(patch).await.is_err());
    assert_eq!(app.config.mutable_snapshot(), config);
    assert!(
        super::edit_persisted(&home, "daemon", Some(original["daemon"].clone()))
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original.to_string()
    );

    super::edit_persisted(&home, "daemon.tray", Some(json!(false)))
        .await
        .unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["daemon"],
        json!({
            "listen": "127.0.0.1:17849", "hostnames": ["direct.example"], "tray": false
        })
    );
    assert_eq!(saved["agents"], original["agents"]);
    assert!(saved.get("app").is_none());
}

#[test]
fn unknown_persisted_settings_do_not_block_loading_or_change_current_settings() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    let plugins =
        json!({"omp-kiro":{"source":"directory","path":"/plugins/omp-kiro","enabled":false}});
    let original = json!({
        "version":1,
        "daemon":{"listen":"127.0.0.1:6767","hostnames":["current.example"],"allowedHosts":["old.example"],"browserTools":null},
        "features":{"dictation":null,"voiceMode":true,"webUi":{"enabled":true}},
        "providers":{"old":{"apiKey":"unused"}},
        "plugins":plugins,
        "agents":{"providers":{"claude":{"enabled":false}}}
    });
    std::fs::write(&path, original.to_string()).unwrap();
    let loaded = storage::read(home.path(), false, false).unwrap();
    assert_eq!(
        loaded,
        json!({
            "version":1,
            "daemon":{"listen":"127.0.0.1:6767","hostnames":["current.example"]},
            "features":{},
            "plugins":plugins,
            "agents":{"providers":{"claude":{"enabled":false}}}
        })
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), original.to_string());
    let resolved = super::resolve::resolve(
        home.path(),
        home.path(),
        &loaded,
        &std::collections::BTreeMap::new(),
        &json!({}),
    )
    .unwrap();
    assert_eq!(resolved["providerOverrides"], loaded["agents"]["providers"]);
    assert_eq!(resolved["plugins"], plugins);
}

#[test]
fn profile_replacement_preserves_unknown_metadata_and_feature_nulls() {
    let home = tempfile::tempdir().unwrap();
    let original = json!({"version":1,"daemon":{"agentProfiles":[{"id":"existing","name":"Existing","provider":"claude"}]}});
    storage::save(home.path(), &original).unwrap();
    let patch = transactions::supported_patch(json!({"agentProfiles":[{"id":"custom","name":"Custom","provider":"claude","cliDefault":false,"featureValues":{"enabled":false,"clear":null},"futureMetadata":{"id":17}}],"terminalProfiles":[]}),false).unwrap();
    let next = transactions::persist_patch(&original, &patch, &[]).unwrap();
    storage::save(home.path(), &next).unwrap();
    let stored = storage::read(home.path(), false, false).unwrap();
    assert_eq!(stored["daemon"]["agentProfiles"], patch["agentProfiles"]);
    assert_eq!(stored["daemon"]["terminalProfiles"], json!([]));
    assert!(stored["daemon"]["agentProfiles"][0].get("modeId").is_none());
}

#[test]
fn provider_removal_prunes_metadata_without_touching_profiles() {
    let original = json!({"agents":{"providers":{"custom":{"extends":"claude","command":["custom-agent"]}},"metadataGeneration":{"providers":[{"provider":"custom"},{"provider":"claude"}]}},"daemon":{"agentProfiles":[{"id":"p","name":"P","provider":"custom"}]}});
    let next = transactions::persist_patch(&original, &json!({}), &["custom".to_owned()]).unwrap();
    assert!(next["agents"].get("providers").is_none());
    assert_eq!(
        next["agents"]["metadataGeneration"]["providers"],
        json!([{"provider":"claude"}])
    );
    assert_eq!(
        next["daemon"]["agentProfiles"],
        original["daemon"]["agentProfiles"]
    );
}

#[test]
fn plugin_opt_out_survives_config_updates_and_reload() {
    let home = tempfile::tempdir().unwrap();
    let environment = std::collections::BTreeMap::new();
    let initial =
        json!({"plugins":{"held":{"source":"directory","path":"/plugins/held","enabled":false}}});
    let resolve = |persisted: &serde_json::Value| {
        super::resolve::resolve(
            home.path(),
            home.path(),
            persisted,
            &environment,
            &json!({}),
        )
        .unwrap()
    };
    assert_eq!(resolve(&initial)["pluginsEnabled"], true);
    let disabled =
        transactions::persist_patch(&initial, &json!({"pluginsEnabled":false}), &[]).unwrap();
    let updated = transactions::persist_patch(
        &disabled,
        &json!({"appendSystemPrompt":"Keep plugin opt-out"}),
        &[],
    )
    .unwrap();
    storage::save(home.path(), &updated).unwrap();
    let reloaded = storage::read(home.path(), false, false).unwrap();
    let resolved = resolve(&reloaded);
    assert_eq!(resolved["pluginsEnabled"], false);
    assert_eq!(super::resolve::mutable(&resolved)["pluginsEnabled"], false);
    let enabled =
        transactions::persist_patch(&reloaded, &json!({"pluginsEnabled":true}), &[]).unwrap();
    let resolved = resolve(&enabled);
    assert_eq!(resolved["pluginsEnabled"], true);
    assert_eq!(resolved["plugins"]["held"]["enabled"], false);
}

#[test]
fn reload_diff_distinguishes_missing_and_explicit_null() {
    let mut paths = Vec::new();
    transactions::diff(
        Some(&json!({"option":null})),
        Some(&json!({})),
        "",
        &mut paths,
    );
    assert_eq!(paths, vec!["option"]);
}

#[cfg(unix)]
#[test]
fn atomic_configuration_write_preserves_symlink_and_private_mode() {
    use std::os::unix::{fs::PermissionsExt, fs::symlink};
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let actual = root.path().join("actual.json");
    std::fs::write(&actual, "{}").unwrap();
    symlink(&actual, home.join("config.json")).unwrap();
    storage::save(&home, &json!({"version":1})).unwrap();
    assert!(
        std::fs::symlink_metadata(home.join("config.json"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        storage::read(&home, false, false).unwrap(),
        json!({"version":1})
    );
    assert_eq!(
        std::fs::metadata(actual).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn launch_overrides_survive_reload_without_erasing_hostname_sources() {
    let home = tempfile::tempdir().unwrap();
    let environment = std::collections::BTreeMap::from([(
        "PSESS_HOSTNAMES".to_owned(),
        "env.example".to_owned(),
    )]);
    let cli = json!({"mcpEnabled":false,"hostnames":["cli.example"]});
    let persisted = json!({"daemon":{"hostnames":["disk.example"]}});
    let initial =
        super::resolve::resolve(home.path(), home.path(), &persisted, &environment, &cli).unwrap();
    assert_eq!(
        initial["hostnames"],
        json!(["disk.example", "env.example", "cli.example"])
    );
    assert_eq!(initial["mcpEnabled"], false);
    let changed = json!({"daemon":{"hostnames":["changed.example"]}});
    let reloaded =
        super::resolve::resolve(home.path(), home.path(), &changed, &environment, &cli).unwrap();
    assert_eq!(
        reloaded["hostnames"],
        json!(["changed.example", "env.example", "cli.example"])
    );
    assert_eq!(reloaded["mcpEnabled"], false);
}

#[test]
fn tray_setting_resolves_persisted_and_foreground_opt_out() {
    let home = tempfile::tempdir().unwrap();
    let resolve = |persisted, cli| {
        super::resolve::resolve(
            home.path(),
            home.path(),
            &persisted,
            &Default::default(),
            &cli,
        )
        .unwrap()
    };
    assert_eq!(resolve(json!({}), json!({}))["tray"], true);
    let persisted = super::schema::normalize_persisted(json!({"daemon":{"tray":false}})).unwrap();
    assert_eq!(resolve(persisted, json!({}))["tray"], false);
    let overridden = resolve(json!({"daemon":{"tray":true}}), json!({"tray":false}));
    assert_eq!(overridden["tray"], false);
    assert_eq!(
        overridden["configReload"]["overrideControlledPaths"],
        json!(["daemon.tray"])
    );
    assert!(super::schema::normalize_persisted(json!({"daemon":{"tray":"false"}})).is_err());
}

#[test]
fn json_failure_is_not_accepted_as_a_different_document_format() {
    assert!(storage::parse_document(std::path::Path::new("config.json"), "version: 1").is_err());
    assert_eq!(
        storage::parse_document(std::path::Path::new("config.yaml"), "version: 1").unwrap(),
        json!({"version":1})
    );
    assert_eq!(
        storage::parse_document(
            std::path::Path::new("config.json"),
            "\u{feff}{\"version\":1}"
        )
        .unwrap(),
        json!({"version":1})
    );
}

#[test]
fn public_patch_cannot_bypass_the_skills_transaction() {
    assert_eq!(
        transactions::supported_patch(json!({"skills":null}), false).unwrap(),
        json!({})
    );
    assert!(transactions::supported_patch(json!({"skills":null}), true).is_err());
}

#[test]
fn editable_configuration_paths_stop_at_dynamic_boundaries() {
    for path in [
        "daemon.listen",
        "agents.providers",
        "agents.skills.selection",
        "agents.idleRuntimeTimeoutMs",
        "daemon.agentProfiles",
        "worktrees.servicePorts.range",
    ] {
        assert!(super::validate_persisted_path(path).is_ok(), "{path}");
    }
    for path in [
        "daemon..listen",
        "daemon.__proto__",
        "agents.providers.claude",
        "daemon.agentProfiles.0",
        "agents.skills.selection.mode",
        "daemon.browserTools",
        "daemon.relay.enabled",
        "app.baseUrl",
        "features.webUi",
        "providers",
        "features.dictation",
        "features.voiceMode",
    ] {
        assert!(super::validate_persisted_path(path).is_err(), "{path}");
    }
}

#[tokio::test]
async fn offline_edits_cannot_change_authentication_through_daemon_replacement() {
    let home = tempfile::tempdir().unwrap();
    assert!(
        super::edit_persisted(home.path(), "daemon.auth.password", Some(json!("secret")))
            .await
            .is_err()
    );
    assert!(!home.path().join("config.json").exists());
    let password = format!("$2b$12${}", "a".repeat(53));
    storage::save(
        home.path(),
        &json!({"daemon":{"listen":"127.0.0.1:6767","auth":{"password":password}}}),
    )
    .unwrap();
    assert!(
        super::edit_persisted(
            home.path(),
            "daemon",
            Some(json!({"listen":"127.0.0.1:7000"}))
        )
        .await
        .is_err()
    );
    assert!(
        super::edit_persisted(home.path(), "daemon", None)
            .await
            .is_err()
    );
    super::edit_persisted(home.path(), "daemon.listen", Some(json!("127.0.0.1:7000")))
        .await
        .unwrap();
    let persisted = storage::read(home.path(), false, false).unwrap();
    assert_eq!(persisted["daemon"]["auth"]["password"], password);
    assert_eq!(persisted["daemon"]["listen"], "127.0.0.1:7000");
}
