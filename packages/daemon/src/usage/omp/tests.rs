use super::*;
use crate::providers::api::ProviderSpec;
use crate::usage::{DiscoveryContext, Source, UsageService, validate_report};

fn usage() -> Value {
    json!({
        "generatedAt":1750000000000u64,
        "reports":[
            {"provider":"anthropic","fetchedAt":1750000000000u64,
             "metadata":{"credentialId":4,"email":"dev@example.test","orgId":"work","orgName":"Work",
                         "planType":"max","subscriptionPlan":"Max 20x","accessToken":"private-metadata"},
             "limits":[{"id":"five_hour","label":"5 Hour","scope":{"provider":"anthropic"},
                         "window":{"id":"5h","label":"5 Hour","durationMs":18000000,"resetsAt":1750000010000u64},
                         "amount":{"usedFraction":0.5,"used":51,"limit":100,"unit":"percent"},"status":"ok"}],
             "raw":{"private":"private-raw"}},
            {"provider":"openai-codex","fetchedAt":1750000000000u64,
             "metadata":{"credentialId":5,"email":"dev@example.test","orgId":"chat","planType":"plus"},
             "limits":[{"id":"weekly","label":"Weekly","scope":{"provider":"openai-codex"},
                         "amount":{"remainingFraction":0.05,"unit":"percent"}}]},
            {"provider":"kiro","fetchedAt":1750000000000u64,
             "metadata":{"credentialId":6,"accountId":"native-account","planType":"Kiro Pro"},
             "limits":[{"id":"monthly","label":"Monthly credits","scope":{"provider":"kiro"},
                         "window":{"id":"monthly","label":"Monthly","resetsAt":1750000010000u64},
                         "amount":{"used":12.5,"limit":100.0,"unit":"credits"},"status":"ok"},
                        {"id":"reserve","label":"Reserve","scope":{"provider":"kiro"},
                         "amount":{"remaining":15.75,"unit":"credits"}}]},
            {"provider":"kiro-http","metadata":{"credentialId":7},"limits":[]},
            {"provider":"kiro-work-key","metadata":{"credentialId":8},"limits":[]}
        ],
        "accountsWithoutUsage":[{"type":"oauth","provider":"anthropic","email":"dev@example.test","orgId":"personal"},
                                {"type":"api_key","provider":"openrouter","key":"private-api-key"}],
        "disabledCredentials":[{"id":5,"type":"oauth","provider":"anthropic","email":"expired@example.test","cause":"private-cause"}],
        "capacity":{}
    })
}

fn accounts() -> Value {
    json!({"accounts":[
        {"provider":"anthropic","identityKey":"email:dev@example.test|org:work","orgName":"Work"},
        {"provider":"anthropic","identityKey":"email:dev@example.test|org:personal"},
        {"provider":"openai-codex","identityKey":"email:dev@example.test|org:chat"},
        {"provider":"kiro","identityKey":"account:native-account"},
        {"provider":"github-models","identityKey":"account:octocat"},
        {"provider":"unmeasured","identityKey":null}
    ]})
}

#[test]
fn omp_projects_both_cli_versions_without_forwarding_provider_data() {
    let payload = usage();
    let rows = normalize::project(
        serde_json::from_value(payload.clone()).unwrap(),
        Some(serde_json::from_value(accounts()).unwrap()),
        "fixture",
    );
    assert_eq!(rows.len(), 8);
    let get = |provider: &str, label: &str| {
        &rows
            .values()
            .find(|row| row.provider == provider && row.label == label)
            .unwrap()
            .report
    };
    let anthropic = get("anthropic", "dev@example.test · Work");
    assert_eq!(anthropic["planLabel"], "Max 20x");
    assert_eq!(anthropic["windows"][0]["usedPct"], 50.0);
    assert_eq!(
        anthropic["windows"][0]["resetsAt"],
        "2025-06-15T15:06:50.000Z"
    );
    assert_eq!(
        get("openai-codex", "dev@example.test · chat")["planLabel"],
        "plus"
    );
    let kiro = get("kiro", "native-account");
    assert_eq!(kiro["windows"][0]["label"], "Monthly credits");
    assert_eq!(kiro["windows"][0]["usedPct"], 12.5);
    assert_eq!(kiro["balances"][0]["used"], 12.5);
    assert_eq!(kiro["balances"][0]["limit"], 100.0);
    assert_eq!(kiro["balances"][0]["remaining"], 87.5);
    assert_eq!(kiro["balances"][1]["remaining"], 15.75);
    assert_eq!(get("github-models", "octocat")["status"], "unavailable");
    assert_eq!(get("openrouter", "API key")["status"], "unavailable");
    assert!(
        get("anthropic", "expired@example.test")["problem"]["detail"]
            .as_str()
            .unwrap()
            .contains("Sign in again")
    );
    for row in rows.values() {
        assert!(!row.label.contains("private-"));
        let report = validate_report(row.report.clone()).unwrap();
        assert!(!report.to_string().contains("private-"));
    }
    let mut installed = payload;
    installed["reports"][0]["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("subscriptionPlan");
    let installed = normalize::project(serde_json::from_value(installed).unwrap(), None, "fixture");
    assert_eq!(
        installed
            .values()
            .find(|row| row.provider == "anthropic" && row.report["status"] == "available")
            .unwrap()
            .report["planLabel"],
        "max"
    );
}

#[test]
fn omp_pass_distinguishes_shared_meter_windows_without_changing_their_ids() {
    let usage = json!({"reports":[{
        "provider":"stencil","metadata":{"credentialId":9,"accountId":"wrk_test"},
        "limits":[
            {"id":"stencil:7d","label":"omp pass","scope":{"provider":"stencil","windowId":"7d","shared":true},
             "window":{"id":"7d","label":"Weekly","durationMs":604800000},
             "amount":{"unit":"percent","usedFraction":0.93},"status":"warning"},
            {"id":"stencil:5h","label":"omp pass","scope":{"provider":"stencil","windowId":"5h","shared":true},
             "window":{"id":"5h","label":"5 Hour","durationMs":18000000},
             "amount":{"unit":"percent","usedFraction":0.42},"status":"ok"}
        ]
    }]});
    let rows = normalize::project(serde_json::from_value(usage).unwrap(), None, "fixture");
    let row = rows.into_values().next().unwrap();
    let report = validate_report(row.report).unwrap();
    let windows = &report["windows"];
    assert_eq!(windows[0]["id"], "stencil:5h");
    assert_eq!(windows[0]["label"], "omp pass (5 Hour)");
    assert_eq!(windows[0]["usedPct"], 42.0);
    assert_eq!(windows[0]["summary"], true);
    assert_eq!(windows[1]["id"], "stencil:7d");
    assert_eq!(windows[1]["label"], "omp pass (Weekly)");
    assert_eq!(windows[1]["usedPct"], 93.0);
}

#[test]
fn omp_window_titles_skip_generic_periods_and_keep_balance_names() {
    for (period, expected) in [
        ("", "Build credits"),
        ("  Quota window ", "Build credits"),
        ("Allowance", "Build credits"),
        ("Daily\nlimit", "Build credits (Daily limit)"),
    ] {
        let usage = json!({"reports":[{"provider":"custom","limits":[{
            "id":"build","label":"Build credits","scope":{},
            "window":{"label":period},"amount":{"used":1,"limit":10,"unit":"credits"}
        }]}]});
        let rows = normalize::project(serde_json::from_value(usage).unwrap(), None, "fixture");
        let report = &rows.values().next().unwrap().report;
        assert_eq!(report["windows"][0]["label"], expected);
        assert_eq!(report["balances"][0]["label"], "Build credits");
    }
}

#[test]
fn omp_window_periods_prefer_explicit_duration_then_window_scope_and_meter_ids() {
    let usage = json!({"reports":[{"provider":"custom","limits":[
        {"id":"opaque","label":"Unknown","scope":{},"amount":{"unit":"percent","used":10}},
        {"id":"meter:12h","label":"Long","scope":{},"amount":{"unit":"percent","used":20}},
        {"id":"meter:weekly","label":"Scoped","scope":{"windowId":"6h"},
         "window":{"id":"rolling"},"amount":{"unit":"percent","used":30}},
        {"id":"other","label":"Window","scope":{"windowId":"daily"},
         "window":{"id":"90m"},"amount":{"unit":"percent","used":40}},
        {"id":"explicit","label":"Short","scope":{},
         "window":{"id":"7d","durationMs":60000},"amount":{"unit":"percent","used":50}}
    ]}]});
    let rows = normalize::project(serde_json::from_value(usage).unwrap(), None, "fixture");
    let report = &rows.values().next().unwrap().report;
    let windows = report["windows"].as_array().unwrap();
    let ids: Vec<_> = windows.iter().map(|w| w["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        ["explicit", "other", "meter:weekly", "meter:12h", "opaque"]
    );
    assert_eq!(windows[0]["summary"], true);
    let metadata = &report["windowMetadata"];
    assert_eq!(metadata["explicit"]["durationMs"], 60_000);
    assert_eq!(metadata["other"]["durationMs"], 5_400_000);
    assert_eq!(metadata["meter:weekly"]["durationMs"], 21_600_000);
    assert_eq!(metadata["meter:12h"]["durationMs"], 43_200_000);
    assert!(metadata["opaque"]["durationMs"].is_null());
}

#[test]
fn omp_disabled_login_beats_cached_quota_even_when_only_id_is_available() {
    let mut payload = usage();
    payload["disabledCredentials"] = json!([{
        "id":4,"type":"oauth","provider":"anthropic","cause":"private-cause"
    }]);
    let rows = normalize::project(serde_json::from_value(payload).unwrap(), None, "fixture");
    let matching = rows
        .values()
        .filter(|row| row.credentials.contains(&4))
        .collect::<Vec<_>>();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].report["status"], "unavailable");
    assert_eq!(matching[0].report["authFailure"], true);
    assert!(!matching[0].report.to_string().contains("private-cause"));
}

/// `omp usage` 19.2 and later lists OAuth logins a provider refused under its organization's
/// policy. OMP sends nothing through such a login, so its row says that instead of a quota,
/// and the login is not listed twice.
#[test]
fn omp_org_policy_rejection_outranks_the_login_quota() {
    let mut payload = usage();
    let baseline = normalize::project(
        serde_json::from_value(payload.clone()).unwrap(),
        Some(serde_json::from_value(accounts()).unwrap()),
        "fixture",
    )
    .len();
    payload["orgPolicyRejectedAccounts"] = json!([{"provider":"anthropic","type":"oauth",
        "email":"dev@example.test","orgId":"work","orgName":"Work",
        "status":"rejected by org policy","eligible":false,"blockedUntilMs":1750003600000u64}]);
    let rows = normalize::project(
        serde_json::from_value(payload).unwrap(),
        Some(serde_json::from_value(accounts()).unwrap()),
        "fixture",
    );
    assert_eq!(rows.len(), baseline);
    let report = &rows
        .values()
        .find(|row| row.provider == "anthropic" && row.label == "dev@example.test · Work")
        .unwrap()
        .report;
    assert_eq!(report["status"], "unavailable");
    let detail = report["problem"]["detail"].as_str().unwrap();
    assert!(detail.contains("organization's policy"), "{detail}");
    assert!(detail.contains("2025-06-15 16:06 UTC"), "{detail}");
    validate_report(report.clone()).unwrap();
}

#[test]
fn omp_org_policy_rejection_without_identity_is_still_reported() {
    let rows = normalize::project(
        serde_json::from_value(json!({"reports":[],"orgPolicyRejectedAccounts":[
            {"provider":"anthropic","type":"oauth","status":"rejected by org policy",
             "eligible":false,"blockedUntilMs":1750003600000u64}
        ]}))
        .unwrap(),
        Some(
            serde_json::from_value(json!({
                "accounts":[{"provider":"anthropic","identityKey":null}]
            }))
            .unwrap(),
        ),
        "fixture",
    );
    assert_eq!(rows.len(), 1);
    let row = rows.values().next().unwrap();
    assert_eq!(row.provider, "anthropic");
    assert_eq!(row.label, "Account 1");
    assert_eq!(row.report["status"], "unavailable");
    assert!(
        row.report["problem"]["detail"]
            .as_str()
            .unwrap()
            .contains("organization's policy")
    );
}

#[cfg(unix)]
fn spec(
    id: &str,
    script: &Path,
    command_env: impl IntoIterator<Item = (String, String)>,
) -> ProviderSpec {
    ProviderSpec {
        id: id.into(),
        family: "omp".into(),
        command: vec![
            "/bin/sh".into(),
            script.to_string_lossy().into_owned(),
            "--profile".into(),
            "fixture".into(),
            "--mode=rpc-ui".into(),
        ],
        env: command_env.into_iter().collect(),
        options: json!({}),
        defaults: json!({}),
        runtime_settings: json!({}),
        configured_models: Vec::new(),
    }
}

#[cfg(unix)]
fn fixture_files(path: &Path, report: &Value) {
    std::fs::write(path.join("usage.json"), report.to_string()).unwrap();
    std::fs::write(path.join("accounts.json"), accounts().to_string()).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn omp_fake_cli_uses_launch_settings_and_refreshes_agent_inventory() {
    let home = tempfile::tempdir().unwrap();
    let agent_home = home.path().join("agent");
    std::fs::create_dir(&agent_home).unwrap();
    let script = home.path().join("fixture.sh");
    std::fs::write(
        &script,
        r#"
set -eu
[ "${HOME:?}" = "$PWD" ]
[ "${PSESS_NODE_ENV-unset}" = unset ]
[ "$1" = --profile ] && [ "$2" = fixture ] && [ "$3" = usage ]
shift 3
kind=usage
if [ "$1" = invalidate ]; then
    shift
    [ "$1" = --no-extensions ]
    shift
    if [ "$PWD" != "$GLOBAL_HOME" ]; then
        [ "$1" = --provider ]
        [ "$2" = kiro ]
        shift 2
    fi
    [ "$#" = 0 ]
    printf '%s\n' invalidate >> calls
    if [ -f fail-invalidate ]; then
        echo 'private-native-error' >&2
        exit 1
    fi
    exit 0
fi
if [ "$1" = accounts ]; then kind=accounts; shift; fi
[ "$1" = --json ] && [ "$2" = --no-extensions ]
shift 2
[ "$#" = 0 ]
printf '%s\n' "$kind" >> calls
/bin/cat "$kind.json"
"#,
    )
    .unwrap();
    fixture_files(home.path(), &usage());
    fixture_files(&agent_home, &usage());
    let snapshot = spec("custom-omp", &script, []).command;
    let session = json!({"agentId":"agent","provider":"custom-omp","providerFamily":"omp","model":"kiro/auto","sessionKey":"session",
        "command":snapshot,"cwd":agent_home,"env":{"HOME":agent_home,"GLOBAL_HOME":home.path(),"OMP_KIRO_TRANSPORT":"http"}});
    let mut context = UsageContext {
        env: BTreeMap::from([(
            "HOME".into(),
            "/global-env-does-not-override-provider".into(),
        )]),
        user_home: Some(home.path().into()),
        provider_specs: vec![
            spec(
                "omp",
                &script,
                [
                    ("HOME".into(), home.path().to_string_lossy().into_owned()),
                    (
                        "GLOBAL_HOME".into(),
                        home.path().to_string_lossy().into_owned(),
                    ),
                    ("PSESS_NODE_ENV".into(), "private-wrapper-env".into()),
                ],
            ),
            spec(
                "custom-omp",
                &home.path().join("changed-config-never-called.sh"),
                [],
            ),
        ],
        enabled_provider_ids: HashSet::from(["omp".into()]),
        sessions: vec![session],
        muse_providers: Vec::new(),
        plugins: None,
    };
    let service = UsageService::new(home.path().into());
    let rt = service.runtime(&context, CancellationToken::new(), None, true);
    let scope = UsageScope {
        provider: None,
        model: None,
        env: BTreeMap::new(),
    };
    let result = service
        .discover_and_fetch(
            DiscoveryContext {
                runtime: &rt,
                scope: &scope,
                agent: None,
            },
            &[Source::Omp],
            true,
            &rt.cancel,
            None,
        )
        .await
        .unwrap();
    assert!(result.unavailable_sources.is_empty());
    assert_eq!(result.entries.as_array().unwrap().len(), 8);
    assert_eq!(
        std::fs::read_to_string(home.path().join("calls"))
            .unwrap()
            .lines()
            .count(),
        3
    );
    let request = json!({"agentId":"agent","forceRefresh":true});
    // A retained session cannot launch the disabled provider's saved command.
    assert_eq!(
        service
            .list_reports(&request, &context, CancellationToken::new())
            .await
            .unwrap(),
        json!([])
    );
    assert!(!agent_home.join("calls").exists());
    context.enabled_provider_ids.insert("custom-omp".into());
    let entries = service
        .list_reports(&request, &context, CancellationToken::new())
        .await
        .unwrap();
    let entries = entries.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["sourceId"], "omp");
    assert_eq!(entries[0]["sourceLabel"], "kiro (Oh My Pi)");
    assert_eq!(entries[0]["account"]["label"], "native-account");
    assert_eq!(entries[0]["report"]["planLabel"], "Kiro Pro");
    assert_eq!(entries[0]["fetchedAt"], "2025-06-15T15:06:40.000Z");
    assert_eq!(entries[0]["successfulAt"], entries[0]["fetchedAt"]);
    let mut changed = usage();
    changed["reports"].as_array_mut().unwrap()[2]["metadata"]["accountId"] = json!("other-account");
    std::fs::write(agent_home.join("usage.json"), changed.to_string()).unwrap();
    std::fs::write(
        agent_home.join("accounts.json"),
        r#"{"accounts":[{"provider":"kiro","identityKey":"account:other-account"}]}"#,
    )
    .unwrap();
    let refreshed = service
        .list_reports(&request, &context, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(refreshed[0]["sourceLabel"], "kiro (Oh My Pi)");
    assert_eq!(refreshed[0]["account"]["label"], "other-account");
    assert_eq!(
        std::fs::read_to_string(agent_home.join("calls"))
            .unwrap()
            .lines()
            .count(),
        6
    );

    std::fs::write(agent_home.join("fail-invalidate"), "").unwrap();
    let failed = service
        .list_reports(&request, &context, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(failed[0]["id"], refreshed[0]["id"]);
    assert_eq!(failed[0]["report"]["status"], "error");
    assert!(
        failed[0]["report"]["error"]
            .as_str()
            .unwrap()
            .contains("refresh")
    );
    assert!(!failed.to_string().contains("private-native-error"));
    assert_eq!(
        failed[0]["lastSuccessful"]["report"],
        refreshed[0]["report"]
    );

    std::fs::remove_file(agent_home.join("fail-invalidate")).unwrap();
    let normal = json!({"agentId":"agent"});
    let recovered = service
        .list_reports(&normal, &context, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(recovered[0]["report"], refreshed[0]["report"]);

    std::fs::write(agent_home.join("fail-invalidate"), "").unwrap();
    changed["reports"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["provider"] != "kiro");
    std::fs::write(agent_home.join("usage.json"), changed.to_string()).unwrap();
    std::fs::write(agent_home.join("accounts.json"), r#"{"accounts":[]}"#).unwrap();
    let logged_out = service
        .list_reports(&request, &context, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(logged_out, json!([]));

    std::fs::remove_file(agent_home.join("fail-invalidate")).unwrap();
    context.sessions[0]["model"] = json!("anthropic/claude-sonnet");
    let switched = service
        .list_reports(&normal, &context, CancellationToken::new())
        .await
        .unwrap();
    let labels: HashMap<_, _> = switched
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["account"]["label"].as_str().unwrap(),
                row["report"]["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        labels,
        HashMap::from([
            ("dev@example.test · personal", "unavailable"),
            ("dev@example.test · Work", "available"),
            ("expired@example.test", "unavailable"),
        ])
    );
    let calls = std::fs::read_to_string(agent_home.join("calls")).unwrap();

    context.sessions[0]["_runtimeUnavailable"] = json!(true);
    let unavailable = service
        .list_reports(&normal, &context, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(unavailable.to_string().contains("temporarily unavailable"));
    context.sessions[0] = json!({"agentId":"agent"});
    let absent = service
        .list_reports(&request, &context, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(absent, json!([]));
    assert_eq!(
        std::fs::read_to_string(agent_home.join("calls")).unwrap(),
        calls
    );
}

#[cfg(unix)]
#[tokio::test]
async fn omp_usage_analytics_identifies_live_credentials_without_reusing_another_sessions_pin() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script = home.join("fixture.sh");
    std::fs::write(
        &script,
        r#"
        set -eu
        [ "$3" = usage ]
        cd "$HOME"
        case "$4" in
            --history) echo history >> calls; echo '{"entries":[]}' ;;
            accounts) echo '{"accounts":[]}' ;;
            --json) /bin/cat usage.json ;;
            *) exit 1 ;;
        esac
    "#,
    )
    .unwrap();
    let mut payload = usage();
    let mut personal = payload["reports"][0].clone();
    personal["metadata"] = json!({
        "credentialId":9,"email":"dev@example.test","orgId":"personal","orgName":"Personal"
    });
    payload["reports"].as_array_mut().unwrap().push(personal);
    payload["accountsWithoutUsage"] = json!([]);
    fixture_files(home, &payload);
    let mut context = fixture_context(home, vec![spec("omp", &script, [])]);
    for (agent, credential, target) in [("a", 4, "anthropic/4"), ("b", 9, "anthropic/9")] {
        let cwd = home.join(agent);
        std::fs::create_dir(&cwd).unwrap();
        context.sessions.push(json!({
            "agentId":agent,"provider":"omp","providerFamily":"omp",
            "model":"anthropic/claude-sonnet","sessionKey":agent,
            "command":context.provider_specs[0].command,"cwd":cwd,
            "env":{"HOME":home, "PSESS_AGENT_CWD":cwd,"PSESS_AGENT_ID":agent,
                "PSESS_ROOT_PATH":cwd,"PSESS_OMP_INITIAL_CONTROLS":agent},
            "activeUsageCredential":credential,"oauthTargets":[target],
        }));
    }
    let service = UsageService::new(home.into());
    for (agent, plan, target) in [
        ("a", "Work", "anthropic/4"),
        ("b", "Personal", "anthropic/9"),
    ] {
        let reports = service
            .list_reports(
                &json!({"agentId":agent,"analytics":true}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let rows = reports.as_array().unwrap();
        let active: Vec<_> = rows
            .iter()
            .filter(|row| row["analytics"]["active"] == true)
            .collect();
        assert_eq!(active.len(), 1);
        assert!(
            active[0]["account"]["label"]
                .as_str()
                .unwrap()
                .ends_with(plan)
        );
        assert_eq!(active[0]["analytics"]["switchTargets"], json!([target]));
        assert!(
            rows.iter()
                .filter(|row| row["analytics"]["active"] != true)
                .all(|row| row["analytics"]["switchTargets"] == json!([]))
        );
    }
    assert_eq!(
        std::fs::read_to_string(home.join("calls")).unwrap(),
        "history\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn omp_unavailable_cli_failures_hide_raw_output() {
    let dir = tempfile::tempdir().unwrap();
    let command = |program: String, args: Vec<String>| {
        let prefix = std::iter::once(program).chain(args).collect::<Vec<_>>();
        Launch::new(
            &prefix,
            std::env::vars().collect(),
            dir.path().into(),
            dir.path(),
            None,
        )
    };
    let missing = command(
        dir.path()
            .join("nonexistent")
            .to_string_lossy()
            .into_owned(),
        Vec::new(),
    );
    let cancel = CancellationToken::new();
    assert!(
        missing
            .collect(&Refresh::Cached, &cancel)
            .await
            .err()
            .unwrap()
            .contains("not found")
    );
    let old = command(
        "/bin/sh".into(),
        vec![
            "-c".into(),
            "printf '%s' private-output; printf '%s' private-error >&2; exit 0".into(),
        ],
    );
    let error = old.collect(&Refresh::Cached, &cancel).await.err().unwrap();
    assert!(error.contains("recognized usage JSON"));
    assert!(!error.contains("private-"));
    let oversized = command(
        "/bin/sh".into(),
        vec!["-c".into(), "head -c 4194305 /dev/zero".into()],
    );
    assert!(
        oversized
            .collect(&Refresh::Cached, &cancel)
            .await
            .err()
            .unwrap()
            .contains("exceeded its output limit")
    );
    cancel.cancel();
    let cancelled = command(
        "/bin/sh".into(),
        vec!["-c".into(), "touch not-spawned".into()],
    );
    assert!(
        cancelled
            .collect(&Refresh::Cached, &cancel)
            .await
            .err()
            .unwrap()
            .contains("cancelled")
    );
    assert!(!dir.path().join("not-spawned").exists());
}

#[cfg(unix)]
fn fixture_context(home: &Path, provider_specs: Vec<ProviderSpec>) -> UsageContext {
    UsageContext {
        env: BTreeMap::from([("HOME".into(), home.to_string_lossy().into_owned())]),
        user_home: Some(home.into()),
        enabled_provider_ids: provider_specs.iter().map(|spec| spec.id.clone()).collect(),
        provider_specs,
        sessions: Vec::new(),
        muse_providers: Vec::new(),
        plugins: None,
    }
}

#[cfg(unix)]
async fn only_omp(
    service: &UsageService,
    context: &UsageContext,
    force: bool,
) -> crate::usage::UsageReports {
    let rt = service.runtime(context, CancellationToken::new(), None, force);
    service
        .discover_and_fetch(
            DiscoveryContext {
                runtime: &rt,
                scope: &UsageScope {
                    provider: None,
                    model: None,
                    env: BTreeMap::new(),
                },
                agent: None,
            },
            &[Source::Omp],
            force,
            &rt.cancel,
            None,
        )
        .await
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn omp_optional_cli_absence_and_disabled_provider_are_complete() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let forbidden = home.join("forbidden.sh");
    std::fs::write(&forbidden, "/bin/touch must-not-spawn\nexit 42").unwrap();
    let mut missing = spec("custom-missing-omp", &forbidden, []);
    missing.command = vec!["missing-omp".into()];
    missing
        .env
        .insert("PATH".into(), home.to_str().unwrap().to_owned());
    let disabled = spec("omp", &forbidden, []);
    let mut context = fixture_context(home, vec![disabled, missing]);
    context.enabled_provider_ids.remove("omp");
    let service = UsageService::new(home.into());
    let reports = only_omp(&service, &context, true).await;
    assert!(reports.unavailable_sources.is_empty());
    assert_eq!(reports.entries, json!([]));
    assert!(!home.join("must-not-spawn").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn omp_global_discovers_distinct_custom_stores_once_and_keeps_partial_results() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script = home.join("fixture.sh");
    std::fs::write(
        &script,
        r#"
        set -eu
        if [ "$1" = --profile ]; then shift 2; fi
        [ "$1" = usage ]; shift
        printf '%s\n' "$1" >> "$PROBE"
        if [ "${BROKEN-}" ]; then exit 22; fi
        if [ "$1" = invalidate ]; then
            [ "$#" = 2 ] && [ "$2" = --no-extensions ]
        elif [ "$1" = accounts ]; then
            /bin/cat accounts.json
        else
            /bin/cat usage.json
        fi
    "#,
    )
    .unwrap();
    let provider = |id: &str| spec(id, &script, [("PROBE".into(), id.into())]);
    let base = provider("omp");
    let mut same = provider("alias");
    same.command.drain(2..4);
    same.env.insert("OMP_PROFILE".into(), "fixture".into());
    let mut second = provider("second");
    second.command[3] = "other-store".into();
    let mut broken = provider("broken");
    broken.command[3] = "broken-store".into();
    broken.env.insert("BROKEN".into(), "1".into());
    let context = fixture_context(home, vec![base, same, second, broken]);
    fixture_files(home, &usage());
    let service = UsageService::new(home.into());
    let reports = only_omp(&service, &context, true).await;
    assert_eq!(reports.unavailable_sources, vec!["omp"]);
    for id in ["omp", "second", "broken"] {
        assert_eq!(
            std::fs::read_to_string(home.join(id))
                .unwrap()
                .lines()
                .count(),
            if id == "broken" { 2 } else { 3 }
        );
    }
    assert!(!home.join("alias").exists());
    let rows = reports.entries.as_array().unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row["sourceLabel"] == "openrouter (Oh My Pi)"
                && row["account"]["label"] == "API key")
            .count(),
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row["sourceLabel"] == "kiro (Oh My Pi)"
                && row["account"]["label"] == "native-account")
            .count(),
        1
    );
}

#[test]
fn omp_anonymous_ids_follow_the_resolved_agent_dir_profile_and_broker() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let first = home.join("first");
    let second = home.join("second");
    std::fs::create_dir_all(first.join("relative-agent")).unwrap();
    std::fs::create_dir_all(second.join("relative-agent")).unwrap();
    let mut env = BTreeMap::from([("PI_CODING_AGENT_DIR".into(), "relative-agent".into())]);
    let id = |env: &BTreeMap<String, String>, cwd: &Path, profile: Option<&str>| {
        normalize::project(
            serde_json::from_value(json!({"reports":[],"accountsWithoutUsage":[{"provider":"openrouter","type":"api_key","id":7}]})).unwrap(),
            None,
            &store_namespace(profile, env, cwd, home),
        ).into_keys().next().unwrap()
    };
    assert_ne!(id(&env, &first, None), id(&env, &second, None));
    let a = id(&env, &first, None);
    env.insert(
        "PI_CODING_AGENT_DIR".into(),
        first.join("relative-agent").to_string_lossy().into_owned(),
    );
    assert_eq!(a, id(&env, &second, None));
    let profile = id(&env, &first, Some("one"));
    assert_ne!(profile, id(&env, &first, Some("two")));
    env.insert("OMP_PROFILE".into(), "one".into());
    assert_eq!(profile, id(&env, &second, None));
    env.insert(
        "OMP_AUTH_BROKER_URL".into(),
        "https://first.example.test".into(),
    );
    env.insert(
        "OMP_AUTH_BROKER_TOKEN".into(),
        "private-broker-token".into(),
    );
    let broker = id(&env, &first, None);
    assert_ne!(profile, broker);
    env.insert(
        "OMP_AUTH_BROKER_URL".into(),
        "https://second.example.test".into(),
    );
    assert_ne!(broker, id(&env, &first, None));

    env.remove("OMP_AUTH_BROKER_URL");
    env.remove("OMP_AUTH_BROKER_TOKEN");
    let settings = home.join(".omp/profiles/one/agent");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("config.yml"),
        "auth:\n  broker:\n    url: FIXTURE_BROKER_URL\n    token: private-broker-token\n",
    )
    .unwrap();
    env.insert(
        "FIXTURE_BROKER_URL".into(),
        "https://first.example.test".into(),
    );
    assert_eq!(broker, id(&env, &first, None));
    env.insert(
        "FIXTURE_BROKER_URL".into(),
        "https://third.example.test".into(),
    );
    assert_ne!(broker, id(&env, &first, None));
}

#[test]
fn omp_anonymous_inventory_preserves_logins_with_no_usage_rows_without_duplicates() {
    let rows = normalize::project(
        serde_json::from_value(json!({"reports":[{
            "provider":"github-copilot","metadata":{"accountId":"known-account","credentialId":-7},
            "limits":[{"id":"quota","label":"Quota","scope":{},"amount":{"usedFraction":0.2,"unit":"percent"}}]
        }],"accountsWithoutUsage":[{"provider":"github-copilot","id":-7,"type":"oauth"}]})).unwrap(),
        Some(serde_json::from_value(json!({"accounts":[
            {"provider":"github-copilot","identityKey":null},
            {"provider":"ambiguous","identityKey":null},
            {"provider":"ambiguous","identityKey":null}
        ]})).unwrap()),
        "store",
    );
    let labels: HashMap<_, _> = rows
        .values()
        .map(|row| ((row.provider.as_str(), row.label.as_str()), &row.report))
        .collect();
    assert_eq!(
        labels[&("github-copilot", "known-account")]["status"],
        "available"
    );
    assert!(!labels.contains_key(&("github-copilot", "OAuth account 1")));
    assert!(!labels.contains_key(&("github-copilot", "Account 1")));
    for label in ["OAuth account 1", "OAuth account 2"] {
        assert_eq!(labels[&("ambiguous", label)]["problem"]["kind"], "no_quota");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn omp_concurrent_scoped_and_global_reads_share_batch_but_force_refreshes_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script = home.join("fixture.sh");
    std::fs::write(
        &script,
        r#"
        set -eu
        [ "$1" = --profile ] && [ "$2" = fixture ] && [ "$3" = usage ]
        cd "$HOME"
        shift 3
        if [ "$1" = invalidate ]; then
            [ "$2" = --no-extensions ]
            [ "$3" = --provider ]
            [ "$4" = anthropic ]
            [ "$#" = 4 ]
            printf '%s\n' invalidate >> calls
            /bin/cp usage.json cached-usage.json
            exit 0
        fi
        kind=cached-usage
        if [ "$1" = accounts ]; then kind=accounts; shift; fi
        [ "$1" = --json ] && [ "$2" = --no-extensions ] && [ "$#" = 2 ]
        printf '%s\n' "$kind" >> calls
        /bin/sleep 0.05
        /bin/cat "$kind.json"
    "#,
    )
    .unwrap();
    let mut context = fixture_context(home, vec![spec("omp", &script, [])]);
    for agent in ["agent", "other"] {
        let cwd = home.join(agent);
        std::fs::create_dir(&cwd).unwrap();
        context.sessions.push(
            json!({"agentId":agent,"provider":"omp","providerFamily":"omp",
            "model":"anthropic/claude-sonnet","sessionKey":agent,
            "command":context.provider_specs[0].command,"cwd":cwd,
            "env":{"HOME":home,"PSESS_AGENT_ID":agent,"PSESS_AGENT_CWD":cwd,
                "PSESS_WORKTREE_PATH":cwd,"PSESS_BRANCH_NAME":agent}}),
        );
    }
    fixture_files(home, &usage());
    std::fs::copy(home.join("usage.json"), home.join("cached-usage.json")).unwrap();
    let service = UsageService::new(home.into());
    let scoped = json!({"agentId":"agent"});
    let other = json!({"agentId":"other"});
    let (global, scoped_entries, other_entries) = tokio::join!(
        only_omp(&service, &context, false),
        service.list_reports(&scoped, &context, CancellationToken::new()),
        service.list_reports(&other, &context, CancellationToken::new()),
    );
    assert!(global.unavailable_sources.is_empty());
    let rows = scoped_entries.unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert_eq!(other_entries.unwrap(), rows);
    for row in rows.as_array().unwrap() {
        let global_row = global
            .entries
            .as_array()
            .unwrap()
            .iter()
            .find(|global| global["id"] == row["id"])
            .unwrap();
        assert!(row["quotaScope"].is_string());
        assert_eq!(global_row["quotaScope"], row["quotaScope"]);
        assert_eq!(global_row["observedAt"], row["observedAt"]);
    }
    let read_calls = || {
        std::fs::read_to_string(home.join("calls"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(read_calls(), 2);
    let fresh = only_omp(&service, &context, false).await;
    let project = |entries: &Value| {
        entries
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                json!([
                    row["id"],
                    row["account"],
                    row["report"],
                    row["successfulAt"]
                ])
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(project(&fresh.entries), project(&global.entries));
    assert_eq!(read_calls(), 2);
    let ids: Vec<_> = global
        .entries
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["sourceLabel"] == "anthropic (Oh My Pi)")
        .map(|row| &row["id"])
        .collect();
    let mut changed = usage();
    changed["reports"][0]["fetchedAt"] = json!(1750000005000u64);
    fixture_files(home, &changed);
    let refresh = json!({"reportIds":ids,"forceRefresh":true});
    let refresh_other = json!({"agentId":"other","forceRefresh":true});
    let (reports, other_refresh) = tokio::join!(
        service.list_reports(&refresh, &context, CancellationToken::new()),
        service.list_reports(&refresh_other, &context, CancellationToken::new()),
    );
    let reports = reports.unwrap();
    let changed_at = |entries: &Value| {
        entries
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["account"]["label"] == "dev@example.test · Work")
            .unwrap()["successfulAt"]
            .clone()
    };
    assert_eq!(changed_at(&reports), "2025-06-15T15:06:45.000Z");
    assert_eq!(changed_at(&other_refresh.unwrap()), changed_at(&reports));
    assert_eq!(read_calls(), 5);
    let scoped_entries = service
        .list_reports(&scoped, &context, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(changed_at(&scoped_entries), changed_at(&reports));
    assert_eq!(read_calls(), 5);
}

#[cfg(unix)]
#[tokio::test]
async fn omp_usage_same_account_in_different_login_environments_stays_separate() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script = home.join("quota.sh");
    std::fs::write(
        &script,
        r#"
        case "$4" in
            accounts) echo '{"accounts":[]}' ;;
            --json) /bin/cat "$HOME/$LOGIN/usage.json" ;;
            *) exit 1 ;;
        esac
    "#,
    )
    .unwrap();
    let mut context = fixture_context(home, vec![spec("omp", &script, [])]);
    for (agent, remaining) in [("one", 0.05), ("two", 0.9)] {
        let mut data = usage();
        data["reports"][1]["limits"][0]["amount"]["remainingFraction"] = json!(remaining);
        let cwd = home.join(agent);
        std::fs::create_dir(&cwd).unwrap();
        fixture_files(&cwd, &data);
        context.sessions.push(json!({
            "agentId":agent,"provider":"omp","providerFamily":"omp","model":"openai-codex/gpt",
            "sessionKey":agent,"command":context.provider_specs[0].command,"cwd":cwd,
            "env":{"HOME":home,"LOGIN":agent}
        }));
    }
    let service = UsageService::new(home.into());
    let mut rows = Vec::new();
    for agent in ["one", "two"] {
        let reports = service
            .list_reports(
                &json!({"agentId":agent}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        rows.push(reports[0].clone());
    }
    assert_eq!(rows[0]["id"], rows[1]["id"]);
    assert_ne!(rows[0]["quotaScope"], rows[1]["quotaScope"]);
    assert_eq!(
        rows[0]["report"]["windows"][0]["usedPct"]
            .as_f64()
            .unwrap()
            .round(),
        95.0
    );
    assert_eq!(
        rows[1]["report"]["windows"][0]["usedPct"]
            .as_f64()
            .unwrap()
            .round(),
        10.0
    );
}

#[test]
fn omp_usage_authorization_rejection_overrides_cached_quota_until_recovery() {
    let mut rejected = usage();
    rejected["accountsWithoutUsage"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "provider":"kiro","type":"oauth","accountId":"native-account",
            "usageAuthRejected":403
        }));
    let project = |payload| {
        normalize::project(
            serde_json::from_value(payload).unwrap(),
            Some(serde_json::from_value(accounts()).unwrap()),
            "fixture",
        )
    };
    let rows = project(rejected);
    let (key, login) = rows
        .iter()
        .find(|(_, row)| row.provider == "kiro" && row.label == "native-account")
        .unwrap();
    assert_eq!(
        validate_report(login.report.clone()).unwrap(),
        json!({"status":"unavailable","problem":{"kind":"rejected","status":403}})
    );
    let recovered = project(usage());
    assert_eq!(recovered[key].report["status"], "available");
    assert_eq!(recovered[key].report["windows"][0]["usedPct"], 12.5);
}

#[cfg(unix)]
#[tokio::test]
async fn omp_broker_profiles_keep_local_rows_and_resume_uses_the_session_files_store() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script = home.join("profile.sh");
    std::fs::write(
        &script,
        r#"
        set -eu
        profile=${OMP_PROFILE-default}
        case "$1" in
            --profile) profile=$2; shift 2 ;;
            --profile=*) profile=${1#--profile=}; shift ;;
        esac
        [ "$1" = usage ]; shift
        if [ "$1" = invalidate ]; then
            [ "$2" = --no-extensions ]
            [ "$3" = --provider ]
            [ "$4" = kiro ]
            [ "$#" = 4 ]
            printf '%s:%s\n' "$profile" "$4" >> "$HOME/invalidations"
            exit 0
        fi
        if [ "$1" = accounts ]; then
            printf '{"accounts":[{"provider":"kiro","identityKey":null}]}\n'
            exit 0
        fi
        case "$profile" in
            default) fraction=0.1 ;;
            work) fraction=0.2 ;;
            inherited) fraction=0.3 ;;
            *) exit 1 ;;
        esac
        printf '{"reports":[{"provider":"kiro","metadata":{"credentialId":-7},"limits":[{"id":"quota","label":"Quota","scope":{},"amount":{"usedFraction":%s,"unit":"percent"}}]}]}\n' "$fraction"
        "#,
    )
    .unwrap();
    let mut default = spec("omp", &script, []);
    default.command.drain(2..4);
    default.command.push("--resume".into());
    let mut work = spec("omp-work", &script, []);
    work.command[3] = "work".into();
    let mut context = fixture_context(home, vec![default, work]);
    context.env.extend(BTreeMap::from([
        ("PI_CONFIG_DIR".into(), "prefs".into()),
        (
            "OMP_AUTH_BROKER_URL".into(),
            "https://broker.example.test".into(),
        ),
        ("OMP_AUTH_BROKER_TOKEN".into(), "fixture-token".into()),
    ]));
    let resumed = home.join("prefs/profiles/work/agent/sessions/existing.jsonl");
    std::fs::create_dir_all(resumed.parent().unwrap()).unwrap();
    std::fs::write(&resumed, "").unwrap();
    let mut live_env = context.env.clone();
    live_env.insert("OMP_PROFILE".into(), "inherited".into());
    context.sessions.push(json!({
        "agentId":"agent","provider":"omp","providerFamily":"omp","model":"kiro/auto","sessionKey":"session",
        "command":context.provider_specs[0].command,"cwd":home,"env":live_env,"sessionFile":resumed
    }));
    let service = UsageService::new(home.into());
    let global = only_omp(&service, &context, false).await;
    assert!(global.unavailable_sources.is_empty());
    let global = global.entries.as_array().unwrap();
    assert_eq!(global.len(), 2);
    let by_quota = |used: f64| {
        global
            .iter()
            .find(|row| row["report"]["windows"][0]["usedPct"] == used)
            .unwrap()
    };
    let work = by_quota(20.0);
    assert_ne!(by_quota(10.0)["id"], work["id"]);

    let agent = service
        .list_reports(
            &json!({"agentId":"agent","forceRefresh":true}),
            &context,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(agent[0]["id"], work["id"]);
    assert_eq!(agent[0]["report"]["windows"][0]["usedPct"], 20.0);
    assert_eq!(
        std::fs::read_to_string(home.join("invalidations")).unwrap(),
        "work:kiro\n"
    );

    context.sessions[0]["sessionFile"] = json!(home.join("outside.jsonl"));
    let inherited = service
        .list_reports(
            &json!({"agentId":"agent"}),
            &context,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(inherited[0]["report"]["windows"][0]["usedPct"], 30.0);

    context.sessions[0]["command"] = json!(context.provider_specs[1].command);
    let explicit = service
        .list_reports(
            &json!({"agentId":"agent"}),
            &context,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(explicit[0]["id"], work["id"]);
    assert_eq!(explicit[0]["report"]["windows"][0]["usedPct"], 20.0);
}

#[cfg(unix)]
#[tokio::test]
async fn omp_partial_inventory_failure_keeps_quota_and_retries_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script = home.join("inventory.sh");
    std::fs::write(
        &script,
        r#"
        set -eu
        shift 3
        case "$1" in
            invalidate) exit 0 ;;
            accounts)
                [ ! -f no-inventory ] || exit 21
                /bin/cat accounts.json
                ;;
            *) /bin/cat usage.json ;;
        esac
        "#,
    )
    .unwrap();
    fixture_files(home, &usage());
    let context = fixture_context(home, vec![spec("omp", &script, [])]);
    let service = UsageService::new(home.into());
    let account = |reports: crate::usage::UsageReports, label: &str| {
        reports
            .entries
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["account"]["label"] == label)
            .unwrap()["report"]
            .clone()
    };
    let inventory_only = "octocat";
    let first = only_omp(&service, &context, false).await;
    assert_eq!(
        account(first, inventory_only)["problem"]["kind"],
        "no_quota"
    );
    std::fs::write(home.join("no-inventory"), "").unwrap();

    let partial = only_omp(&service, &context, true).await;
    assert_eq!(partial.unavailable_sources, vec!["omp"]);
    assert_eq!(account(partial, inventory_only)["status"], "error");
    let still_partial = only_omp(&service, &context, false).await;
    assert_eq!(
        account(still_partial, "native-account")["status"],
        "available"
    );

    std::fs::remove_file(home.join("no-inventory")).unwrap();
    let recovered = only_omp(&service, &context, false).await;
    assert!(recovered.unavailable_sources.is_empty());
    assert_eq!(
        account(recovered, inventory_only)["problem"]["kind"],
        "no_quota"
    );
}
