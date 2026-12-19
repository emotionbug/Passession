use super::{storage, transactions};
use serde_json::json;

fn direct_access_source() -> crate::transport::SourceConfig {
    crate::transport::SourceConfig {
        id: "app".into(),
        session_id: "session".into(),
        client_id: "client".into(),
        capabilities: json!({"owned_subscriptions":true}),
        principal: json!({"id":"owner", "kind":"owner"}),
        permissions: std::sync::Arc::new(std::sync::RwLock::new(["daemon.manage".to_owned()].into())),
        routed: false,
        app_version: None,
        cancel: tokio_util::sync::CancellationToken::new(),
    }
}

async fn direct_access_rpc(
    service: &super::ConfigService,
    change: Option<serde_json::Value>,
) -> serde_json::Value {
    use crate::transport::{OutboundFrame, RequestContext};
    let (source, mut output) = RequestContext::attach_test_interactive_owner(direct_access_source());
    let message = match change {
        Some(change) => json!({"type":"daemon.direct_access.set.request","requestId":"rpc","change":change}),
        None => json!({"type":"daemon.direct_access.get.request","requestId":"rpc"}),
    };
    let request = source.for_request(message);
    let message = request.request().unwrap();
    assert!(service.handle(&request, message).await.unwrap());
    let frame = output.try_recv().unwrap();
    let OutboundFrame::Text(text) = &frame.frame else {
        panic!("Expected a direct access response");
    };
    let mut envelope: serde_json::Value = serde_json::from_str(text).unwrap();
    let reply = envelope["message"].take();
    assert_eq!(reply["payload"]["requestId"], "rpc");
    if reply["type"] == "rpc_error" {
        assert_eq!(reply["payload"]["requestType"], message["type"]);
    } else {
        let kind = message["type"].as_str().unwrap();
        assert_eq!(reply["type"], kind.replace(".request", ".response"));
    }
    reply
}

#[tokio::test]
async fn direct_access_rpc_persists_custom_listener_without_exposing_or_applying_secrets() {
    use std::sync::Arc;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("daemon");
    let app = crate::state::AppState::new(
        home.clone(),
        root.path().into(),
        root.path().join("psess"),
    );
    let mut service = super::ConfigService::new(Arc::downgrade(&app));
    service.environment.clear();
    let original = json!({"version":1,"daemon":{"listen":"127.0.0.1:7711","appendSystemPrompt":"unrelated"}});
    storage::save(&home, &original).unwrap();
    service.initialize().await.unwrap();
    let initial = json!({
        "listen":"127.0.0.1:7711","network":false,"passwordSet":false,
        "listenOverridden":false,"passwordOverridden":false,"restartRequired":false
    });
    assert_eq!(
        direct_access_rpc(&service, None).await["payload"]["config"],
        initial
    );
    let loopback = json!({"mode":"custom","listen":"[::1]:8888"});
    let changed = direct_access_rpc(&service, Some(loopback)).await;
    assert_eq!(changed["payload"]["config"]["restartRequired"], true);
    assert_eq!(changed["payload"]["config"]["network"], false);
    let restore = json!({"mode":"custom","listen":"127.0.0.1:7711"});
    assert_eq!(
        direct_access_rpc(&service, Some(restore.clone())).await["payload"]["config"],
        initial
    );

    for (change, code) in [
        (json!({"mode":"custom","listen":"[2001:db8::2]:8123"}), "DIRECT_ACCESS_PASSWORD_REQUIRED"),
        (json!({"mode":"custom","listen":"bad.example:9999","password":"private"}), "DIRECT_ACCESS_INVALID_LISTEN"),
        (json!({"mode":"unchanged","password":" \t"}), "DIRECT_ACCESS_INVALID_PASSWORD"),
        (json!({"mode":"local","password":null}), "DIRECT_ACCESS_INPUT"),
        (json!({"mode":"private","password":"private"}), "DIRECT_ACCESS_INPUT"),
    ] {
        let reply = direct_access_rpc(&service, Some(change)).await;
        assert_eq!(reply["payload"]["code"], code);
        assert!(!reply.to_string().contains("private"));
    }
    assert_eq!(storage::read(&home, false, false).unwrap(), original);

    let change = json!({"mode":"custom","listen":"[2001:db8::2]:8123","password":" private "});
    let reply = direct_access_rpc(&service, Some(change)).await;
    let expected = json!({
        "listen":"[2001:db8::2]:8123","network":true,"passwordSet":true,
        "listenOverridden":false,"passwordOverridden":false,"restartRequired":true
    });
    assert_eq!(reply["payload"], json!({"requestId":"rpc","config":expected}));
    assert_eq!(direct_access_rpc(&service, None).await["payload"], reply["payload"]);
    let saved = storage::read(&home, false, false).unwrap();
    assert_eq!(saved["daemon"]["listen"], expected["listen"]);
    assert_eq!(saved["daemon"]["appendSystemPrompt"], "unrelated");
    let hash = saved["daemon"]["auth"]["password"].as_str().unwrap();
    assert!(bcrypt::verify(" private ", hash).unwrap());

    // Reverting the address still leaves the password waiting for a restart.
    let reply = direct_access_rpc(&service, Some(restore)).await;
    assert_eq!(reply["payload"]["config"]["restartRequired"], true);
    assert_eq!(service.snapshot()["listen"], initial["listen"]);
    assert!(service.snapshot().get("auth").is_none());
    assert!(service.mutable_snapshot().get("auth").is_none());
    let mut next = super::ConfigService::new(Arc::downgrade(&app));
    next.environment.clear();
    next.initialize().await.unwrap();
    let reply = direct_access_rpc(&next, None).await;
    assert_eq!(reply["payload"]["config"]["restartRequired"], false);
    assert_eq!(reply["payload"]["config"]["passwordSet"], true);
    assert!(!reply.to_string().contains(hash));
}

#[tokio::test]
async fn direct_access_rpc_honors_launch_overrides_instead_of_disk_changes() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("daemon");
    let app = crate::state::AppState::new(
        home.clone(),
        root.path().into(),
        root.path().join("psess"),
    );
    let mut service = super::ConfigService::new(std::sync::Arc::downgrade(&app));
    service.environment = [
        ("PSESS_LISTEN".into(), "127.0.0.1:9999".into()),
        ("PSESS_PASSWORD".into(), "env-private".into()),
    ]
    .into();
    service
        .initialize_with_overrides(&json!({"listen":"127.0.0.1:8888"}))
        .await
        .unwrap();
    let stored = json!({"daemon":{"listen":"127.0.0.1:7777"}});
    storage::save(&home, &stored).unwrap();
    let get = direct_access_rpc(&service, None).await;
    assert_eq!(get["payload"]["config"], json!({
        "listen":"127.0.0.1:8888","network":false,"passwordSet":true,
        "listenOverridden":true,"passwordOverridden":true,"restartRequired":false
    }));
    for (change, code) in [
        (json!({"mode":"custom","listen":"127.0.0.1:1234"}), "DIRECT_ACCESS_LISTEN_OVERRIDDEN"),
        (json!({"mode":"unchanged","password":"private"}), "DIRECT_ACCESS_PASSWORD_OVERRIDDEN"),
    ] {
        let reply = direct_access_rpc(&service, Some(change)).await;
        assert_eq!(reply["payload"]["code"], code);
        assert!(!reply.to_string().contains("private"));
    }
    assert_eq!(storage::read(&home, false, false).unwrap(), stored);
}

#[tokio::test]
async fn direct_access_rpc_rechecks_authority_after_waiting_for_the_config_writer() {
    use crate::transport::{OutboundFrame, RequestContext};
    use futures_util::FutureExt;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("daemon");
    let app = crate::state::AppState::new(
        home.clone(),
        root.path().into(),
        root.path().join("psess"),
    );
    let mut service = super::ConfigService::new(std::sync::Arc::downgrade(&app));
    service.environment.clear();
    service.initialize().await.unwrap();
    let writer = service.writer.lock().await;
    let (source, mut output) = RequestContext::attach_test_interactive_owner(direct_access_source());
    let request = source.for_request(json!({
        "type":"daemon.direct_access.set.request","requestId":"waiting",
        "change":{"mode":"custom","listen":"127.0.0.1:1234"}
    }));
    let task = service.handle(&request, request.request().unwrap());
    tokio::pin!(task);
    assert!(task.as_mut().now_or_never().is_none());
    source.source.permissions.write().unwrap().clear();
    drop(writer);
    assert!(task.await.unwrap());
    let frame = output.try_recv().unwrap();
    let OutboundFrame::Text(text) = &frame.frame else {
        panic!("Expected a direct access response");
    };
    assert!(text.contains("DIRECT_ACCESS_FORBIDDEN"));
    let saved = storage::read(&home, false, false).unwrap();
    assert_eq!(saved["daemon"]["listen"], service.snapshot()["listen"]);
}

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
