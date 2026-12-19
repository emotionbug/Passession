use super::{
    refresh, require_ready,
    state::{Binding, Catalog, GLOBAL, Load, identify, same_records},
};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn waiting() -> watch::Receiver<bool> {
    watch::channel(false).1
}

#[test]
fn cached_status_does_not_invent_provider_availability() {
    for (enabled, status, expected) in [
        (true, "loading", None),
        (true, "error", None),
        (false, "unavailable", None),
        (true, "ready", Some(true)),
        (true, "unavailable", Some(false)),
    ] {
        let cached = super::state::availability(&json!({
            "provider": "antigravity",
            "enabled": enabled,
            "status": status,
        }));
        assert_eq!(cached["available"], json!(expected), "{enabled}/{status}");
    }
}

#[test]
fn refresh_intent_survives_key_lookup_supersession() {
    let first = Binding::superseding(1, None, true, waiting());
    let second = Binding::superseding(2, Some(&first), false, waiting());
    let third = Binding::superseding(3, Some(&second), false, waiting());
    assert!(third.force);
    let mut resolved = third;
    resolved.force = false;
    resolved.key = Some("host".to_owned());
    assert!(!Binding::superseding(4, Some(&resolved), false, waiting()).force);
}

#[test]
fn failed_identity_cannot_publish_the_previous_shared_success() {
    let initial = identify(json!({"provider":"codex","status":"loading","enabled":true}));
    let mut binding = Binding::superseding(1, None, true, waiting());
    binding.key = Some("previous-account".to_owned());
    binding.fail_key(&initial, "identity unavailable");
    assert!(binding.key.is_none());
    assert!(!binding.force);
    let failure = binding.failure.as_ref().unwrap();
    assert_eq!(failure.entry["status"], "error");
    assert_eq!(failure.entry["error"], "identity unavailable");
    assert!(failure.entry.get("fetchedAt").is_none());
    let pending = Binding::superseding(2, Some(&binding), false, waiting());
    assert!(Arc::ptr_eq(pending.failure.as_ref().unwrap(), failure));
}

#[test]
fn caches_reuse_all_completed_outcomes_without_a_ttl() {
    for status in ["ready", "unavailable", "error"] {
        let mut catalog = Catalog {
            result: Some(identify(json!({"provider":"codex","status":status}))),
            ..Catalog::default()
        };
        assert!(catalog.reusable(false));
        assert!(!catalog.reusable(true));
        catalog.stale = true;
        assert!(!catalog.reusable(false));
        catalog.load = Some(Load {
            id: 1,
            manual_refresh: None,
            done: waiting(),
            cancel: CancellationToken::new(),
        });
        assert!(catalog.reusable(false));
        assert!(!catalog.reusable(true));
    }
}

#[test]
fn shared_key_never_shares_across_provider_ids() {
    let mut catalogs: HashMap<String, HashMap<String, Catalog>> = HashMap::new();
    let shared = catalogs.entry("host".to_owned()).or_default();
    shared.insert(
        "claude".to_owned(),
        Catalog {
            result: Some(identify(json!({"provider":"claude","status":"ready"}))),
            ..Catalog::default()
        },
    );
    assert!(!catalogs["host"].contains_key("codex"));
    assert!(catalogs["host"]["claude"].reusable(false));
}

#[test]
fn freshness_changes_snapshot_identity_but_not_content_identity() {
    let first = identify(
        json!({"provider":"codex","status":"ready","fetchedAt":"2026-01-01T00:00:00.000Z","models":[]}),
    );
    let second = identify(
        json!({"provider":"codex","status":"ready","fetchedAt":"2026-01-02T00:00:00.000Z","models":[]}),
    );
    assert_eq!(first.content_hash, second.content_hash);
    assert!(!same_records(std::slice::from_ref(&first), &[second]));
    let unchanged = identify(first.entry.clone());
    assert!(same_records(&[first], &[unchanged]));
}

#[test]
fn content_hash_preserves_js_object_order_and_number_semantics() {
    let first = identify(
        serde_json::from_str(r#"{"provider":"x","metadata":{"10":10,"2":2,"z":9007199254740993}}"#)
            .unwrap(),
    );
    let equivalent = identify(
        serde_json::from_str(r#"{"provider":"x","metadata":{"2":2,"10":10,"z":9007199254740992}}"#)
            .unwrap(),
    );
    assert_eq!(first.content_hash, equivalent.content_hash);
    let reordered = identify(
        serde_json::from_str(r#"{"metadata":{"2":2,"10":10,"z":9007199254740992},"provider":"x"}"#)
            .unwrap(),
    );
    assert_ne!(first.content_hash, reordered.content_hash);
}

#[test]
fn deadline_uses_config_then_js_numeric_environment_then_default() {
    assert_eq!(refresh::deadline_with_env(Some(&json!(5)), Some("1")), 5);
    assert_eq!(
        refresh::deadline_with_env(Some(&json!(0)), Some("0x10")),
        16
    );
    assert_eq!(refresh::deadline_with_env(None, Some(" 1e3 ")), 1_000);
    assert_eq!(refresh::deadline_with_env(None, Some("0b100")), 4);
    for invalid in ["0", "-1", "1.5", "Infinity", "2147483648", ""] {
        assert_eq!(refresh::deadline_with_env(None, Some(invalid)), 120_000);
    }
}

#[test]
fn global_scope_is_not_the_home_workspace() {
    assert_eq!(refresh::target(None).unwrap(), GLOBAL);
    assert_eq!(
        refresh::fetch_options(GLOBAL, true),
        json!({"scope":"global","force":true})
    );
    assert_eq!(
        refresh::fetch_options("/workspace", false),
        json!({"scope":"workspace","cwd":"/workspace","force":false})
    );
}

#[test]
fn creation_reads_require_an_enabled_ready_entry() {
    let message = |entry| require_ready("codex", entry).unwrap_err().to_string();
    assert_eq!(
        message(json!({"provider":"codex","enabled":false,"status":"unavailable"})),
        "Provider 'codex' is disabled"
    );
    assert_eq!(
        message(
            json!({"provider":"codex","enabled":true,"status":"error","error":"login required"})
        ),
        "login required"
    );
    assert_eq!(
        message(json!({"provider":"codex","enabled":true,"status":"error"})),
        "Failed to load provider 'codex'"
    );
    for status in ["loading", "unavailable"] {
        assert_eq!(
            message(json!({"provider":"codex","enabled":true,"status":status})),
            "Provider 'codex' is not available"
        );
    }
    let ready = json!({"provider":"codex","enabled":true,"status":"ready","modes":[]});
    assert_eq!(require_ready("codex", ready.clone()).unwrap(), ready);
}

#[tokio::test]
async fn omp_live_workspace_catalogs_survive_other_workspaces_and_probes() {
    use crate::providers::{api::ProviderSpec, pi_omp::JsonlProvider, registry::ProviderEntry};
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path();
    let other = cwd.join("other");
    std::fs::create_dir(&other).unwrap();
    let service = super::CatalogService::new(std::sync::Weak::new());
    let spec = ProviderSpec {
        id: "alias-omp".into(),
        family: "omp".into(),
        command: vec!["false".into()],
        env: Default::default(),
        options: json!({}),
        defaults: json!({}),
        runtime_settings: json!({}),
        configured_models: Vec::new(),
    };
    let entry = Arc::new(ProviderEntry {
        definition: Arc::new(json!({"label":"OMP","defaultModeId":"write"})),
        client: Arc::new(JsonlProvider::new(spec.clone())),
        spec,
        enabled: true,
        source: "custom",
        update_supported: true,
        profile_models: Vec::new(),
        additional_models: vec![json!({"id":"local/test","label":"Local"})],
        profile_models_are_additive: true,
        identity: json!({}),
    });
    {
        let mut cache = service.inner.cache.lock().unwrap();
        cache.order.push("alias-omp".into());
        cache.providers.insert(
            "alias-omp".into(),
            Arc::new(super::state::ProviderState {
                initial: super::state::initial(&entry),
                entry,
                limit: Arc::new(tokio::sync::Semaphore::new(1)),
                cancel: service.inner.cancel.child_token(),
                replacement_models: None,
            }),
        );
    }
    service
        .omp_catalog_changed(
            "alias-omp",
            cwd,
            vec![
                json!({"id":"kiro-work-team/auto","label":"Account A"}),
                json!({"id":"kiro-work-team/auto","label":"Duplicate"}),
            ],
        )
        .unwrap();
    let updated = service
        .catalog("alias-omp", Some(cwd), false)
        .await
        .unwrap();
    assert_eq!(updated["status"], "ready");
    assert_eq!(updated["defaultModeId"], "write");
    assert_eq!(updated["models"][0]["label"], "Account A");
    assert_eq!(updated["models"][1]["id"], "local/test");
    assert_eq!(updated["models"].as_array().unwrap().len(), 2);
    assert_ne!(
        service.catalog("alias-omp", None, false).await.unwrap()["models"],
        updated["models"],
    );
    service
        .omp_catalog_changed(
            "alias-omp",
            &other,
            vec![json!({"id":"kiro-other/auto","label":"Account B"})],
        )
        .unwrap();
    assert_eq!(
        service
            .catalog("alias-omp", Some(&other), true)
            .await
            .unwrap()["models"][0]["label"],
        "Account B",
    );
    assert_eq!(
        service.catalog("alias-omp", Some(cwd), true).await.unwrap()["models"],
        updated["models"],
    );
    service.refresh(Some(cwd), None, true).await.unwrap();
    assert_eq!(
        service.catalog("alias-omp", Some(cwd), true).await.unwrap()["models"],
        updated["models"],
    );
    service
        .omp_catalog_changed("alias-omp", cwd, Vec::new())
        .unwrap();
    let updated = service
        .catalog("alias-omp", Some(cwd), false)
        .await
        .unwrap();
    assert_eq!(updated["models"].as_array().unwrap().len(), 1);
    assert_eq!(updated["models"][0]["id"], "local/test");
    assert_eq!(
        service
            .catalog("alias-omp", Some(&other), true)
            .await
            .unwrap()["models"][0]["label"],
        "Account B",
    );
    service.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn manual_omp_refresh_runs_only_target_helper_and_reads_native_models() {
    use crate::providers::{
        api::ProviderSpec,
        pi_omp::JsonlProvider,
        registry::{ProviderEntry, client::wrap_client},
    };
    use std::{fs, time::Duration};

    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace with spaces");
    fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let control = root.path().join("control");
    let service = super::CatalogService::new(std::sync::Weak::new());
    let helper = r#"
        printf 'helper:%s\n' "$PWD" >> "$ACTIVITY"
        case "$(cat "$CONTROL")" in
            error) printf 'private stdout'; printf 'private stderr' >&2; exit 13 ;;
            malformed) printf 'private malformed response'; exit 0 ;;
            empty) printf '[]'; exit 0 ;;
            wait) until [ -f "$CONTROL.release" ]; do sleep 0.01; done ;;
        esac
        printf '[{"id":"must-not-appear"}]'
    "#;
    let omp = r#"
        printf 'rpc:%s\n' "$PWD" >> "$ACTIVITY"
        printf '%s\n' '{"type":"ready"}'
        while IFS= read -r frame; do
            case "$frame" in
                *'"type":"get_available_models"'*)
                    printf '%s\n' '{"type":"response","id":"req_1","command":"get_available_models","success":true,"data":{"models":[{"provider":"extension","id":"live"},{"provider":"extension","id":"live"},{"provider":"extension","id":"extra"}]}}'
                    ;;
                *) exit 3 ;;
            esac
        done
    "#;
    let manual_options = json!({
        "catalogDiscovery":"manual",
        "catalogRefreshCommand":["/bin/sh","-c",helper],
        "setupCommand":["/bin/sh","-c","exit 1"],
    });
    for (id, options, additional, program) in [
        ("manual-omp", manual_options.clone(), vec![], "/bin/sh"),
        ("auto-omp", json!({}), vec![], "/bin/sh"),
        (
            "manual-configured",
            manual_options.clone(),
            vec![json!({"id":"extension/live","label":"Configured label"})],
            "/bin/sh",
        ),
        (
            "manual-unavailable",
            manual_options,
            vec![],
            "/missing/omp-fixture",
        ),
    ] {
        let spec = ProviderSpec {
            id: id.into(),
            family: "omp".into(),
            command: vec![program.into(), "-c".into(), omp.into()],
            env: [
                (
                    "ACTIVITY".into(),
                    root.path().join(id).to_str().unwrap().into(),
                ),
                ("CONTROL".into(), control.to_str().unwrap().into()),
            ]
            .into(),
            options: options.clone(),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: additional.clone(),
        };
        let client = wrap_client(
            Arc::new(JsonlProvider::new(spec.clone())),
            id.into(),
            vec![],
            additional.clone(),
            false,
            options,
        )
        .unwrap();
        let entry = Arc::new(ProviderEntry {
            definition: Arc::new(json!({"label":id,"defaultModeId":"write"})),
            spec,
            client,
            enabled: true,
            source: "custom",
            update_supported: false,
            profile_models: Vec::new(),
            additional_models: additional,
            profile_models_are_additive: false,
            identity: json!({}),
        });
        let mut cache = service.inner.cache.lock().unwrap();
        cache.order.push(id.into());
        cache.providers.insert(
            id.into(),
            Arc::new(super::state::ProviderState {
                initial: super::state::initial(&entry),
                entry,
                limit: Arc::new(tokio::sync::Semaphore::new(1)),
                cancel: service.inner.cancel.child_token(),
                replacement_models: None,
            }),
        );
    }

    let manual = ["manual-omp".to_owned()];
    let manual_log = root.path().join(&manual[0]);
    let auto_log = root.path().join("auto-omp");
    let configured_log = root.path().join("manual-configured");
    let inherited = root.path().join("inherited workspace");
    let explicit_empty = root.path().join("explicit empty workspace");
    fs::create_dir(&inherited).unwrap();
    fs::create_dir(&explicit_empty).unwrap();
    let initial = service.catalog(&manual[0], Some(&cwd), true).await.unwrap();
    assert_eq!(initial["catalogDiscovery"], "manual");
    assert_eq!(initial["setupAvailable"], true);
    assert_eq!(initial["models"], json!([]));
    assert_eq!(
        service
            .catalog(&manual[0], Some(&inherited), true)
            .await
            .unwrap()["models"],
        json!([])
    );
    assert_eq!(super::state::availability(&initial)["available"], true);
    let configured = service
        .catalog("manual-configured", Some(&cwd), true)
        .await
        .unwrap();
    assert_eq!(configured["models"][0]["id"], "extension/live");
    let unavailable = service
        .catalog("manual-unavailable", Some(&cwd), true)
        .await
        .unwrap();
    assert_eq!(unavailable["status"], "unavailable");
    service
        .refresh(Some(&cwd), Some(&["manual-unavailable".into()]), true)
        .await
        .unwrap();
    assert!(!root.path().join("manual-unavailable").exists());
    assert!(!manual_log.exists() && !auto_log.exists() && !configured_log.exists());
    assert!(
        service
            .refresh(Some(&cwd), Some(&manual), false)
            .await
            .is_err()
    );
    assert!(!manual_log.exists(), "unauthorized request started refresh");

    fs::write(&control, "empty").unwrap();
    service
        .refresh(Some(&cwd), Some(&manual), true)
        .await
        .unwrap();
    let expected = format!("helper:{}\n", cwd.display());
    assert_eq!(fs::read_to_string(&manual_log).unwrap(), expected);
    assert_eq!(
        service.catalog(&manual[0], Some(&cwd), true).await.unwrap()["models"],
        json!([])
    );

    // Overlapping explicit refreshes join one helper. A live catalog delivered
    // before that helper completes must not be replaced by its cold result.
    fs::write(&control, "wait").unwrap();
    let first_refresh = service.refresh(Some(&cwd), Some(&manual), true);
    let concurrent_refresh = async {
        let target = refresh::target(Some(&cwd)).unwrap();
        let first_id = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if fs::read_to_string(&manual_log).unwrap().lines().count() == 2 {
                    let cache = service.inner.cache.lock().unwrap();
                    break cache.targets[&target].bindings[&manual[0]].id;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        service
            .omp_catalog_changed(
                &manual[0],
                &cwd,
                vec![json!({"id":"new-session/model","label":"Live session"})],
            )
            .unwrap();
        let release = async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let joined = {
                        let cache = service.inner.cache.lock().unwrap();
                        let binding = &cache.targets[&target].bindings[&manual[0]];
                        binding.id > first_id && !binding.force
                    };
                    if joined {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            fs::write(control.with_extension("release"), "").unwrap();
        };
        let (refreshed, ()) =
            tokio::join!(service.refresh(Some(&cwd), Some(&manual), true), release);
        refreshed.unwrap();
    };
    let (refreshed, ()) = tokio::join!(first_refresh, concurrent_refresh);
    refreshed.unwrap();
    assert_eq!(
        fs::read_to_string(&manual_log).unwrap(),
        format!("{expected}{expected}rpc:{}\n", cwd.display()),
    );
    assert_eq!(
        service.catalog(&manual[0], Some(&cwd), true).await.unwrap()["models"][0]["id"],
        "new-session/model",
    );

    fs::write(&control, "success").unwrap();
    service
        .refresh(Some(&cwd), Some(&manual), true)
        .await
        .unwrap();
    let fresh = service.catalog(&manual[0], Some(&cwd), true).await.unwrap();
    assert_eq!(fresh["models"].as_array().unwrap().len(), 2);
    assert_eq!(fresh["models"][0]["id"], "extension/live");
    assert_eq!(fresh["models"][1]["id"], "extension/extra");
    assert!(
        !auto_log.exists(),
        "scoped refresh started another provider"
    );

    service
        .refresh(Some(&cwd), Some(&["manual-configured".into()]), true)
        .await
        .unwrap();
    let configured = service
        .catalog("manual-configured", Some(&cwd), true)
        .await
        .unwrap();
    assert_eq!(configured["models"].as_array().unwrap().len(), 2);
    assert_eq!(configured["models"][0]["label"], "Configured label");
    let before_global = fs::read_to_string(&manual_log).unwrap();
    service.refresh(None, Some(&manual), true).await.unwrap();
    let after_global = fs::read_to_string(&manual_log).unwrap();
    assert!(after_global.starts_with(&before_global));
    assert_eq!(
        after_global.lines().count(),
        before_global.lines().count() + 2
    );
    assert_eq!(
        service.catalog(&manual[0], Some(&cwd), true).await.unwrap(),
        fresh
    );
    assert_eq!(
        service
            .catalog(&manual[0], Some(&inherited), true)
            .await
            .unwrap()["models"],
        fresh["models"],
    );
    // A newly opened target also inherits the explicit global catalog.
    assert_eq!(
        service
            .catalog(&manual[0], Some(&explicit_empty), false)
            .await
            .unwrap()["models"],
        fresh["models"],
    );
    fs::write(&control, "empty").unwrap();
    service
        .refresh(Some(&explicit_empty), Some(&manual), true)
        .await
        .unwrap();
    assert_eq!(
        service
            .catalog(&manual[0], Some(&explicit_empty), true)
            .await
            .unwrap()["models"],
        json!([]),
        "an explicitly refreshed empty catalog takes precedence over global models",
    );
    service.refresh(None, Some(&manual), true).await.unwrap();
    assert_eq!(
        service
            .catalog(&manual[0], Some(&inherited), true)
            .await
            .unwrap()["models"],
        json!([]),
        "an empty global refresh after logout must clear inherited models",
    );

    for (mode, expected) in [
        ("error", "OMP catalog refresh command exited with status 13"),
        (
            "malformed",
            "OMP catalog refresh command must return a JSON array",
        ),
    ] {
        fs::write(&control, mode).unwrap();
        let error = service
            .refresh(Some(&cwd), Some(&manual), true)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), expected);
        let failure = service.catalog(&manual[0], Some(&cwd), true).await.unwrap();
        assert_eq!(failure["status"], "error");
        assert_eq!(failure["error"], expected);
    }
    assert_eq!(
        fs::read_to_string(&manual_log).unwrap().lines().count(),
        after_global.lines().count() + 4,
        "failed helpers must not start OMP or rerun on cached reads",
    );
    assert_eq!(
        service.catalog("auto-omp", Some(&cwd), true).await.unwrap()["status"],
        "ready"
    );
    assert!(fs::read_to_string(&auto_log).unwrap().starts_with("rpc:"));

    let batch = [manual[0].clone(), "auto-omp".to_owned()];
    service
        .refresh(Some(&cwd), Some(&batch), true)
        .await
        .unwrap();
    let failed = service.catalog(&manual[0], Some(&cwd), true).await.unwrap();
    assert_eq!(failed["status"], "error");
    assert_eq!(
        failed["error"],
        "OMP catalog refresh command must return a JSON array"
    );
    let healthy = service.catalog("auto-omp", Some(&cwd), true).await.unwrap();
    assert_eq!(healthy["status"], "ready");
    assert_eq!(healthy["models"][0]["id"], "extension/live");
    service.shutdown().await;
}
