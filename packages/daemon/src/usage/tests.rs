use super::*;

#[test]
fn measured_usage_does_not_bill_inherited_fork_records_twice_or_leak_other_sessions() {
    let snapshot = |agent: &str, tokens: u64, forked: bool| {
        json!({
            "agentId":agent, "nativeUsageSession":agent, "cwd":"/work",
            "usageAnalytics":{"models":[{"model":"omp/model", "tokens":tokens}],
                "totalTokens":tokens,"forked":forked}
        })
    };
    let context = UsageContext {
        env: BTreeMap::new(),
        user_home: None,
        provider_specs: Vec::new(),
        enabled_provider_ids: HashSet::new(),
        muse_providers: Vec::new(),
        plugins: None,
        sessions: vec![
            snapshot("first", 23, false),
            snapshot("fork", 28, true),
            snapshot("second", 42, false),
        ],
    };
    let all = measured_usage(&context, None).unwrap();
    assert_eq!(all["projects"], json!([{"label":"/work","tokens":65}]));
    assert_eq!(all["models"], json!([{"label":"omp/model","tokens":65}]));
    assert_eq!(all["partial"], true);
    let scoped = measured_usage(&context, Some("fork")).unwrap();
    assert_eq!(scoped["sessions"], json!([{"label":"fork","tokens":28}]));
    assert_eq!(scoped["models"], json!([{"label":"omp/model","tokens":28}]));
}

#[test]
fn malformed_plugin_accounts_preserve_healthy_accounts_and_mark_discovery_partial() {
    let discovered = plugin_discovered_accounts(json!([
        {"key":"first","input":{"locator":"first"}},
        {"key":"invalid-label","label":7,"input":{}},
        {"key":"path/escape","input":{}},
        {"key":"last","harness":"Fixture","input":{"locator":"last"}}
    ]))
    .unwrap();

    assert!(discovered.invalid_accounts);
    let accounts: Vec<_> = discovered
        .accounts
        .iter()
        .map(|account| {
            (
                account.key.as_str(),
                account.input["locator"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(accounts, [("first", "first"), ("last", "last")]);
}

#[test]
fn canonical_login_identity_preserves_ordered_fallbacks() {
    let first = Login {
        harness: "Codex".into(),
        input: json!({"route":{"store":"codex","path":"/fixture/auth.json"}}),
    };
    let reordered = Login {
        harness: "Codex".into(),
        input: json!({"route":{"path":"/fixture/auth.json","store":"codex"}}),
    };
    let second = Login {
        harness: "Pi".into(),
        input: json!({"route":{"store":"pi","path":"/fixture/pi.json"}}),
    };
    assert_eq!(login_key(&first), login_key(&reordered));
    let mut report = KnownReport {
        source: Source::Codex,
        label: None,
        logins: vec![first, second],
    };
    let original = cache_identity("codex:account", &report);
    report.logins.reverse();
    assert_ne!(original, cache_identity("codex:account", &report));
}

#[test]
fn global_merge_preserves_each_sessions_fallback_and_cache_identity() {
    let login = |harness: &str, path: &str| Login {
        harness: harness.into(),
        input: json!({"route":{"store":"codex","path":path}}),
    };
    let report = |login| KnownReport {
        source: Source::Codex,
        label: Some("Account".into()),
        logins: vec![login],
    };
    let global = report(login("Codex", "/global/auth.json"));
    let session = report(login("Codex", "/session/auth.json"));
    let mut state = State::default();
    state
        .defaults
        .push(("codex:account".into(), global.clone()));
    state.by_agent.push((
        "agent".into(),
        AgentReports {
            signature: json!(["codex", null, "launch"]),
            reports: vec![("codex:account".into(), session.clone())],
            complete: true,
        },
    ));
    let merged = merged_reports(&state);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].1.logins.len(), 2);
    let active = active_cache_keys(&state);
    assert!(active.contains(&cache_identity("codex:account", &global)));
    assert!(active.contains(&cache_identity("codex:account", &session)));
    assert!(active.contains(&cache_identity("codex:account", &merged[0].1)));
    state.by_agent.clear();
    assert!(!active_cache_keys(&state).contains(&cache_identity("codex:account", &session)));
}

#[test]
fn reported_duration_does_not_invent_a_window_length() {
    let unknown = common::duration_window(
        None,
        None,
        ("primary", "Current window", ""),
        Some(25.0),
        None,
        true,
        Some("ok"),
    );
    assert_eq!(
        unknown,
        json!({"id":"primary","label":"Current window","shortLabel":"","usedPct":25.0,
        "remainingPct":75.0,"resetsAt":null,"summary":true,"tone":"ok"})
    );
    let weekly = common::duration_window(
        Some(604800.0),
        Some(("model", "Model")),
        ("unknown", "Unknown", ""),
        Some(105.0),
        None,
        false,
        None,
    );
    assert_eq!(weekly["id"], "model:weekly");
    assert_eq!(weekly["shortLabel"], "Model wk");
    assert_eq!(weekly["remainingPct"], 0.0);
    assert_eq!(common::tone(Some(90.0)), "warning");
    assert_eq!(common::tone(Some(90.1)), "danger");
}

#[test]
fn api_coercion_matches_javascript_scalars_and_arrays() {
    assert_eq!(common::api_number(&json!(null)), Some(0.0));
    assert_eq!(common::api_number(&json!(" 0x10 ")), Some(16.0));
    assert_eq!(common::api_number(&json!([])), Some(0.0));
    assert_eq!(common::api_number(&json!(["7"])), Some(7.0));
    assert_eq!(common::api_number(&json!([1, 2])), None);
    assert_eq!(common::api_number(&json!("Infinity")), None);
    assert_eq!(common::api_string(&json!(1.0)), "1");
    assert_eq!(common::api_string(&json!(-0.0)), "0");
    assert_eq!(common::api_string(&json!([1.0, null, "x"])), "1,,x");
}

#[test]
fn reloaded_plugin_source_cannot_reuse_previous_worker_cache() {
    let source = |generation: &str| Source::Plugin {
        id: "fixture".into(),
        label: "Fixture".into(),
        icon: None,
        plugin_id: "fixture-plugin".into(),
        generation: generation.into(),
    };
    let report = |generation| KnownReport {
        source: source(generation),
        label: None,
        logins: vec![Login {
            harness: "Fixture".into(),
            input: json!({"locator":"same-store"}),
        }],
    };
    assert_ne!(
        cache_identity("fixture:account", &report("first")),
        cache_identity("fixture:account", &report("second"))
    );
}

#[tokio::test]
async fn disabling_codex_excludes_both_login_paths_and_cached_agent_and_report_reads() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let spec = |id: &str| ProviderSpec {
        id: id.into(),
        family: id.into(),
        command: vec![],
        env: BTreeMap::new(),
        options: json!({}),
        defaults: json!({}),
        runtime_settings: json!({}),
        configured_models: vec![],
    };
    for name in [".codex", "custom", ".pi/agent"] {
        std::fs::create_dir_all(home.join(name)).unwrap();
    }
    for name in [".codex", "custom"] {
        std::fs::write(
            home.join(name).join("auth.json"),
            json!({"tokens":{"account_id":name,"access_token":"fixture"}}).to_string(),
        )
        .unwrap();
    }
    std::fs::write(
        home.join(".pi/agent/auth.json"),
        json!({"openai-codex":{"type":"oauth","access":"fixture","accountId":"pi-login"}})
            .to_string(),
    )
    .unwrap();
    let mut context = UsageContext {
        env: BTreeMap::from([(
            "CODEX_HOME".into(),
            home.join("custom").to_string_lossy().into_owned(),
        )]),
        user_home: Some(home.into()),
        provider_specs: vec![spec("codex"), spec("pi")],
        enabled_provider_ids: HashSet::from(["codex".into(), "pi".into()]),
        sessions: vec![json!({"agentId":"a","provider":"codex"})],
        muse_providers: vec![],
        plugins: None,
    };
    let service = UsageService::with_http_client(
        home.into(),
        reqwest::Client::new(),
        BTreeMap::from([("https://".into(), "http://127.0.0.1:0/".into())]),
    );
    let scope = UsageScope {
        provider: None,
        model: None,
        env: BTreeMap::new(),
    };
    let discover = |context: &UsageContext| {
        let rt = service.runtime(context, CancellationToken::new(), None, false);
        let scope = &scope;
        async move { codex::discover(&rt, scope).await.unwrap() }
    };
    let accounts = discover(&context).await;
    assert_eq!(
        accounts.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(),
        ["custom", ".codex", "pi-login"]
    );
    let id = "codex:custom".to_owned();
    let known = KnownReport {
        source: Source::Codex,
        label: None,
        logins: vec![Login {
            harness: "Codex".into(),
            input: accounts[0].input.clone(),
        }],
    };
    {
        let mut state = service.inner.state.lock().unwrap();
        state.defaults.push((id.clone(), known.clone()));
        state.by_agent.push((
            "a".into(),
            AgentReports {
                signature: session_signature(&context.sessions[0]),
                reports: vec![(id.clone(), known.clone())],
                complete: true,
            },
        ));
        state.cache.insert(
            cache_identity(&id, &known),
            CacheEntry {
                at: Instant::now(),
                entry: json!({"id":id}),
            },
        );
    }
    context.enabled_provider_ids.remove("codex");
    let remaining = discover(&context).await;
    assert_eq!(
        remaining.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(),
        ["pi-login"]
    );
    for query in [
        json!({"reportIds":[id]}),
        json!({"agentId":"a"}),
        json!({"reportIds":[id],"forceRefresh":true}),
    ] {
        assert_eq!(
            service
                .list_reports(&query, &context, CancellationToken::new())
                .await
                .unwrap(),
            json!([])
        );
    }
    context.enabled_provider_ids.clear();
    assert!(discover(&context).await.is_empty());
    context.enabled_provider_ids.insert("codex".into());
    assert_eq!(discover(&context).await.len(), 2);
}

#[tokio::test]
async fn a_second_window_joins_an_active_refresh_instead_of_returning_the_previous_quota() {
    let dir = tempfile::tempdir().unwrap();
    let context = UsageContext {
        env: BTreeMap::new(),
        user_home: Some(dir.path().into()),
        provider_specs: Vec::new(),
        enabled_provider_ids: HashSet::new(),
        sessions: Vec::new(),
        muse_providers: Vec::new(),
        plugins: None,
    };
    let service = UsageService::new(dir.path().into());
    let id = "codex:account".to_owned();
    let known = KnownReport {
        source: Source::Codex,
        label: None,
        logins: vec![Login {
            input: json!({"route":{"store":"codex","path":dir.path().join("signed-out.json")}}),
            harness: "Codex".into(),
        }],
    };
    let key = cache_identity(&id, &known);
    {
        let mut state = service.inner.state.lock().unwrap();
        state.defaults.push((id.clone(), known.clone()));
        state.cache.insert(
            key,
            CacheEntry {
                at: Instant::now(),
                entry: json!({"id":id,"report":{"status":"available","windows":[{"usedPct":20}]}}),
            },
        );
    }
    let read = |force| {
        service.fetch_id(
            id.clone(),
            known.clone(),
            force,
            service.runtime(&context, CancellationToken::new(), None, force),
            CancellationToken::new(),
        )
    };
    let (refresh, viewer) = tokio::join!(biased; read(true), read(false));
    let refreshed = refresh.unwrap();
    assert_ne!(refreshed["report"]["status"], "available");
    assert_eq!(viewer.unwrap(), refreshed);
}

#[tokio::test]
async fn builtin_kiro_reports_expiry_without_an_external_plugin_or_auth_writes() {
    let home = tempfile::tempdir().unwrap();
    let auth = home.path().join("auth.sqlite3");
    let db = rusqlite::Connection::open(&auth).unwrap();
    db.execute_batch("CREATE TABLE credentials (id TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .unwrap();
    db.execute(
        "INSERT INTO credentials VALUES ('active', ?1)",
        [json!({
            "kind":"social","provider":"github","access_token":"private-fixture-token",
            "expires_at":"2000-01-01T00:00:00Z"
        })
        .to_string()],
    )
    .unwrap();
    drop(db);
    let before = std::fs::read(&auth).unwrap();
    let context = UsageContext {
        env: BTreeMap::from([("OMP_KIRO_AUTH_FILE".into(), auth.to_str().unwrap().into())]),
        user_home: Some(home.path().into()),
        provider_specs: Vec::new(),
        enabled_provider_ids: HashSet::new(),
        sessions: Vec::new(),
        muse_providers: Vec::new(),
        plugins: None,
    };
    let service = UsageService::new(home.path().into());
    let runtime = service.runtime(&context, CancellationToken::new(), None, true);
    let sources: Vec<_> = registered_sources(&runtime)
        .unwrap()
        .into_iter()
        .filter(|source| matches!(source, Source::Kiro))
        .collect();
    let scope = UsageScope {
        provider: None,
        model: None,
        env: BTreeMap::new(),
    };
    let result = service
        .discover_and_fetch(
            super::DiscoveryContext {
                runtime: &runtime,
                scope: &scope,
                agent: None,
            },
            &sources,
            true,
            &runtime.cancel,
            None,
        )
        .await
        .unwrap();
    let expected_id = format!(
        "kiro:{}",
        hash_account_key(auth.canonicalize().unwrap().to_str().unwrap())
    );
    assert_eq!(result.entries[0]["id"], expected_id);
    assert_eq!(
        result.entries[0]["report"],
        json!({
            "status":"unavailable","problem":{
                "kind":"expired","expiresAt":"2000-01-01T00:00:00.000Z","refreshedBy":"omp-kiro"
            }
        })
    );
    assert!(!result.entries.to_string().contains("private-fixture-token"));
    assert_eq!(std::fs::read(auth).unwrap(), before);
}
