use super::*;

#[test]
fn session_resets_missing_polls_and_mixed_turns_never_charge_the_final_model() {
    let rows = [
        json!({"provider":"profile","id":"one","labels":{"passession.team-role":"review"},"inspectorSamples":{"turns":[
            {"model":"p/a","outcome":"turn_completed","usage":{"inputTokens":90,"outputTokens":10},"costUsd":0.2},
            {"model":"p/b","outcome":"turn_failed","usage":{"inputTokens":100,"outputTokens":30},"costUsd":0.5,"startMs":15,"endMs":28},
            {"model":"p/b","outcome":"turn_completed","usage":{"inputTokens":1,"outputTokens":1},"costUsd":0.1},
            {"model":"p/b","outcome":"turn_canceled","startMs":100,"endMs":1},
            {"model":"p/b","outcome":"turn_completed","usage":{"inputTokens":100,"outputTokens":50},"costUsd":0.4},
            {"model":"p/b","mixedModels":true,"outcome":"turn_completed","usage":{"inputTokens":120,"outputTokens":60},"costUsd":0.9}
        ]}}),
    ];
    let report = history::collect(&Value::Null, &rows, &HashMap::from([("profile", "omp")]));
    let metrics = report.metrics();
    let stats = &metrics.iter().find(|r| r["model"] == "p/b").unwrap()["kinds"]["review"];
    assert_eq!(stats["completed"], 2);
    assert_eq!(stats["failed"], 1);
    assert_eq!(stats["ms"], 13);
    assert_eq!(stats["tokens"], 30);
    assert_eq!(stats["tokenSamples"], 1);
    assert_eq!(stats["costSamples"], 1);
    assert!((stats["usd"].as_f64().unwrap() - 0.3).abs() < 0.00001);
    assert!(metrics.iter().find(|r| r["model"] == "p/a").unwrap()["stats"]["tokens"].is_null());
    assert_eq!(
        metrics.iter().find(|r| r["model"].is_null()).unwrap()["stats"]["tokens"],
        30
    );
}

#[test]
fn mission_join_uses_exact_turn_and_keeps_original_retry_ordinals() {
    let board = json!({"tasks":[{"id":5,"workspaceId":"w","cwd":"/w","spec":{"title":"Sync","provider":"omp","model":"p/a","brief":"private prompt"},"tries":7,"attempts":[
        {"agentId":"old","provider":"omp","model":"p/a","outcome":"failed","cost":0.0},
        {"agentId":"worker","turnId":"t","provider":"omp","model":"p/a","reportedModel":"p/b","outcome":"completed","inputTokens":5.0,"outputTokens":10,"cost":0.3,"startedAt":400,"finishedAt":450}
    ]}]});
    let rows = [
        json!({"id":"worker","provider":"omp","workspaceId":"w","cwd":"/w","labels":{"passession.mission-attempt":"worker"},"inspectorSamples":{"turns":[
            {"id":"t","model":"p/b","outcome":"turn_completed","autoRetries":2},
            {"id":"other","model":"p/a","outcome":"turn_failed","autoRetries":99}
        ]}}),
    ];
    let report = history::collect(&board, &rows, &HashMap::from([("omp", "omp")]));
    let card = &report.cards[0];
    assert!(report.partial);
    assert_eq!(card["omitted"], 5);
    assert_eq!(card["attempts"][1]["ordinal"], 7);
    assert_eq!(card["stats"]["retries"], 4);
    assert_eq!(card["stats"]["retryUsd"], 0.3);
    assert_eq!(card["stats"]["costSamples"], 1);
    assert_eq!(card["stats"]["tokens"], 15);
    assert!(!card.to_string().contains("private prompt"));
    let metrics = report.metrics();
    let actual = &metrics.iter().find(|r| r["model"] == "p/b").unwrap()["stats"];
    assert_eq!(actual["samples"], 1);
    assert_eq!(actual["retries"], 3);
    assert_eq!(actual["ms"], 50);
}

#[test]
fn inspector_counts_only_retry_starts_and_keeps_numeric_cost_not_diagnostics() {
    let mut agent = json!({"activeTurnId":"t","runtimeInfo":{"model":"p/a"}});
    let record = super::super::inspector::record;
    record(&mut agent, &json!({"type":"turn_started","turnId":"t"}));
    for source in [
        "omp_auto_retry_start",
        "omp_auto_retry_end",
        "omp_retry_fallback_applied",
    ] {
        record(
            &mut agent,
            &json!({"type":"timeline","turnId":"t","item":{"type":"tool_call","metadata":{"synthetic":true,"source":source,"attempt":1,"reason":"untrusted diagnostic"}}}),
        );
    }
    record(&mut agent, &json!({"type":"turn_completed","turnId":"t"}));
    record(
        &mut agent,
        &json!({"type":"usage_updated","turnId":"t","usage":{"totalCostUsd":0.125}}),
    );
    let turn = &agent["inspectorSamples"]["turns"][0];
    assert_eq!(turn["autoRetries"], 1);
    assert_eq!(turn["costUsd"], 0.125);
    assert_eq!(turn["mixedModels"], true);
    assert!(!turn.to_string().contains("untrusted diagnostic"));
}

#[test]
fn only_active_account_scoped_saved_candidates_with_compatible_effort_are_offered() -> Result<()> {
    let reports = json!([
        {"id":"active","sourceId":"omp","analytics":{"active":true,"provider":"p","windows":{"a":{"modelId":"a"},"b":{"modelId":"b"},"c":{"modelId":"c"}}},
            "report":{"status":"available","windows":[{"id":"a","remainingPct":0},{"id":"b","remainingPct":9},{"id":"c","remainingPct":65}]}},
        {"id":"spare","sourceId":"omp","analytics":{"active":false,"provider":"p"},"report":{"status":"available","windows":[{"id":"other","remainingPct":100}]}}
    ]);
    let catalog = json!([{"id":"p/a"},{"id":"p/b","thinkingOptions":[{"id":"high"}]},{"id":"p/c","thinkingOptions":[{"id":"high"}]},{"id":"p/d"},{"id":"other/c"},{"id":"p/not-saved","thinkingOptions":[{"id":"high"}]}]);
    let agent = json!({"lifecycle":"error","runtimeInfo":{"thinkingOptionId":"high"}});
    let policy = routing::Policy::default();
    let roles = BTreeMap::from([("default".into(), "p/a,p/b,p/d,other/c,p/c:high".into())]);
    let mut market = Recovery {
        provider: "omp",
        native: "p",
        account: routing::active_account(array(&reports), "omp", "p"),
        failed: None,
        session_role: None,
        catalog: array(&catalog)
            .iter()
            .map(|m| (m["id"].as_str().unwrap(), m))
            .collect(),
        policy: &policy,
        roles: &roles,
        rules: &rules::ProjectRules::default(),
        scope: "scope".into(),
    };
    let history = History::default();
    let offer = market.offer(&agent, &history, None, "p/a", None, &Value::Null)?;
    assert_eq!(offer["reason"], "quota");
    assert_eq!(
        offer["choices"],
        json!([{"model":"p/c","source":"role","left":65}])
    );
    market.scope = "another-account".into();
    let refreshed = market.offer(&agent, &history, None, "p/a", None, &Value::Null)?;
    assert_ne!(refreshed["proposal"], offer["proposal"]);
    let busy = market.offer(
        &json!({"lifecycle":"idle","queuedMessages":[{}]}),
        &history,
        None,
        "p/a",
        None,
        &Value::Null,
    )?;
    assert!(busy["proposal"].is_null());
    assert_eq!(busy["choices"], json!([]));
    Ok(())
}

#[test]
fn ambiguous_credentials_and_stale_turns_are_not_recovery_authority() -> Result<()> {
    let managed = json!({"model":"p/a","activeUsageCredential":1});
    let account = json!({"sourceId":"omp","analytics":{"provider":"p","active":true}});
    assert!(account_ambiguous(&managed, &json!([]), "p"));
    assert!(account_ambiguous(&managed, &json!([account, account]), "p"));
    let mut agent = json!({"id":"parent","provider":"omp","workspaceId":"w","cwd":"/w","lastTurnOutcome":"turn_failed","lastError":{"message":"HTTP 429"},
        "lastTurnId":"turn","inspectorSamples":{"turns":[{"id":"turn","model":"p/a"}]}});
    assert_eq!(failure(&agent, "p/a"), Some("limit"));
    assert_eq!(failure(&agent, "p/b"), None);
    assert_ne!(
        identity(&agent, &managed)?,
        identity(&agent, &json!({"model":"p/a","activeUsageCredential":2}))?
    );
    agent["lastError"] = json!("cargo test failed");
    assert_eq!(failure(&agent, "p/a"), None);
    let mut task = json!({"lane":"blocked","queued":false,"cwd":"/w","workspaceId":"w","spec":{"provider":"omp"}});
    assert!(eligible(&task, &agent));
    for (key, value) in [
        ("workspaceId", json!("other")),
        ("cwd", json!("/other")),
        ("queued", json!(true)),
        ("paused", json!(true)),
        ("lane", json!("running")),
        ("lane", json!("review")),
    ] {
        let old = std::mem::replace(&mut task[key], value);
        assert!(!eligible(&task, &agent));
        task[key] = old;
    }
    Ok(())
}
