use super::*;

fn cargo() -> Test {
    Test {
        suite: Suite::Cargo { workspace: true },
        collect: false,
        names: vec![],
    }
}

fn record(id: &str, tests: Vec<Test>, results: Vec<Report>) -> Run {
    Run {
        id: id.into(),
        scope: "local".into(),
        manifest: "v1".into(),
        proof: None,
        started_at: "2026-01-01".into(),
        status: "failed".into(),
        tests,
        results,
    }
}

#[tokio::test]
async fn default_checks_are_passive_and_never_incorporate_script_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").await?;
    fs::write(
        root.join("package.json"),
        r#"{"scripts":{"test":"touch started","test:lint":"lint","test:bad;exit":"exit"}}"#,
    )
    .await?;
    fs::write(root.join("pytest.ini"), "[pytest]\n").await?;
    let project = discovery::inspect(&root).await?;
    let commands = suggest(&root).await?;
    assert!(commands.contains(&"cargo test --workspace".to_string()));
    assert!(commands.contains(&"npm test".to_string()));
    assert!(commands.contains(&Suite::Pytest.command()));
    assert!(!root.join("started").exists());
    assert!(project.partial);
    assert!(
        project
            .suites
            .iter()
            .all(|s| !s.command().contains([';', '>', '&']))
    );
    assert!(
        project
            .suites
            .iter()
            .any(|s| s.command() == "npm run test:lint")
    );
    fs::write(
        root.join("package.json"),
        r#"{"scripts":{"test":"changed"}}"#,
    )
    .await?;
    let changed = discovery::inspect(&root).await?;
    let history = History::default();
    assert_ne!(
        history.revision("local", &project),
        history.revision("local", &changed)
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_manifests_and_case_paths_cannot_escape_the_project() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?.join("workspace");
    fs::create_dir(&root).await?;
    fs::write(tmp.path().join("Cargo.toml"), "[workspace]").await?;
    fs::write(tmp.path().join("test_external.py"), "").await?;
    fs::symlink(tmp.path().join("Cargo.toml"), root.join("Cargo.toml")).await?;
    fs::symlink(tmp.path(), root.join("tests")).await?;
    assert!(suggest(&root).await?.is_empty());
    let test = Test {
        suite: Suite::Pytest,
        collect: false,
        names: vec!["tests/test_external.py::test_example".into()],
    };
    assert!(test.validate(&root, &[Suite::Pytest]).await.is_err());
    Ok(())
}

#[test]
fn runner_output_cannot_select_paths_or_options_as_arguments() {
    for item in [
        "../evil.py::test_one",
        "--override.py::test_one",
        "/tmp/a.py::test",
        "a.py::test[x;env]",
        "a.py::test[x\n--collect-only]",
        "C:/x.py::test_one",
    ] {
        assert!(!Suite::Pytest.valid_case(item), "{item}");
    }
    assert!(Suite::Pytest.valid_case("tests/test_core.py::TestCore::test_ok[1-2]"));
    assert!(!cargo().suite.valid_case("tests::case$(touch_X)"));
    assert!(!cargo().suite.valid_case("--ignored"));
}

#[tokio::test]
async fn focused_commands_recheck_the_runner_and_accept_only_literal_paths() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let script = "test".to_owned();
    fs::write(root.join("package.json"), r#"{"scripts":{"test":"jest"}}"#).await?;
    fs::write(root.join("sum.test.ts"), "test('adds', () => {})").await?;
    let focus = Focus {
        file: "sum.test.ts".into(),
        filter: Filter::Npm {
            script,
            runner: "jest".into(),
        },
    };
    for path in [
        "--help",
        "../sum.test.ts",
        "@args.txt",
        "sum.test.ts --watch",
        "sum;ls.test.ts",
    ] {
        assert!(
            !Focus {
                file: path.into(),
                ..focus.clone()
            }
            .valid()
        );
    }
    let test = Test {
        suite: Suite::Focused(focus),
        collect: false,
        names: Vec::new(),
    };
    let suites = discovery::inspect(&root).await?.suites;
    test.validate(&root, &suites).await?;
    assert_eq!(test.command(), "npm test -- --runTestsByPath sum.test.ts");
    fs::write(
        root.join("package.json"),
        r#"{"scripts":{"test":"other-program"}}"#,
    )
    .await?;
    assert!(test.validate(&root, &suites).await.is_err());
    Ok(())
}

#[test]
fn retries_refuse_changed_manifests_even_when_suite_names_match() {
    let mut history = History::default();
    history.runs.push_back(record(
        "run",
        vec![cargo()],
        vec![Report {
            command: "cargo test --workspace".into(),
            exit_code: Some(1),
            status: "failed".into(),
            duration_ms: 1,
            output: String::new(),
            truncated: false,
            names: vec![],
            partial: false,
        }],
    ));
    let project = Project {
        suites: vec![cargo().suite],
        manifest: "v2".into(),
        partial: false,
    };
    assert!(
        history
            .select("local", &project, &json!({"kind":"failed","runId":"run"}))
            .is_err()
    );
}

#[test]
fn approvals_are_owner_revision_bound_and_consumed_once() -> Result<()> {
    let owner = Uuid::new_v4().to_string();
    let review = Preview::issue(owner.clone(), "v1".into(), vec![cargo()]);
    let token = required(&review, "token")?;
    assert!(Preview::consume("another", "v1", token).is_err());
    assert!(Preview::consume(&owner, "v2", token).is_err());
    assert!(Preview::consume(&owner, "v1", token).is_err());
    let review = Preview::issue(owner.clone(), "v1".into(), vec![cargo()]);
    let token = required(&review, "token")?;
    assert_eq!(
        Preview::consume(&owner, "v1", token)?[0].command(),
        "cargo test --workspace"
    );
    assert!(Preview::consume(&owner, "v1", token).is_err());
    Ok(())
}

#[tokio::test]
async fn empty_and_precancelled_suites_do_not_pass_or_start_processes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cancel = CancellationToken::new();
    assert_eq!(run_suite(tmp.path(), &[], &cancel).await?["passed"], false);
    assert!(
        run_suite(
            tmp.path(),
            &["echo x > started".into(), " ".into()],
            &cancel
        )
        .await
        .is_err()
    );
    cancel.cancel();
    let response = run_suite(tmp.path(), &["echo x > started".into()], &cancel).await?;
    assert_eq!(response["passed"], false);
    assert_eq!(response["results"][0]["status"], "cancelled");
    assert!(response["results"][0]["exitCode"].is_null());
    assert!(!tmp.path().join("started").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reports_real_exit_and_drains_both_pipes_after_trace_limit() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let commands = ["printf 'token=abc123\\n'; printf '%080000d' 0; printf 'last\\n'; printf 'err\\n' >&2; exit 9".into(), "printf 'ok'".into()];
    let response = run_suite(tmp.path(), &commands, &CancellationToken::new()).await?;
    let first = &response["results"][0];
    assert_eq!(first["exitCode"], 9);
    assert_eq!(first["truncated"], true);
    let text = required(first, "output")?;
    assert!(text.contains("last") && text.contains("err") && !text.contains("abc123"));
    assert!(text.len() <= 12 * 1024);
    assert_eq!(response["results"][1]["exitCode"], 0);
    assert_eq!(response["passed"], false);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_waits_for_the_owned_group_and_never_starts_the_next_command() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let commands = [
        "sleep 30 & echo $! > child; wait".into(),
        "touch unexpected".into(),
    ];
    let token = CancellationToken::new();
    let cancel = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(pid) = fs::read_to_string(tmp.path().join("child")).await
                    && let Ok(pid) = pid.trim().parse::<i32>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .inspect(|_| token.cancel())
    };
    let (run, pid) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run_suite(tmp.path(), &commands, &token), cancel)
    })
    .await?;
    let response = run?;
    assert_eq!(response["results"][0]["status"], "cancelled");
    assert!(!tmp.path().join("unexpected").exists());
    let pid = nix::unistd::Pid::from_raw(pid?);
    tokio::time::timeout(Duration::from_secs(2), async {
        while nix::sys::signal::kill(pid, None).is_ok() {
            #[cfg(target_os = "linux")]
            if let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")).await
                && status.contains("State:\tZ")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn history_is_scoped_and_interrupted_runs_are_not_replayed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("runs.json");
    let mut history = History::default();
    for i in 0..MAX_HISTORY + 2 {
        history
            .runs
            .push_front(record(&i.to_string(), vec![cargo()], vec![]));
    }
    let run = history.runs.front_mut().unwrap();
    run.status = "running".into();
    let id = run.id.clone();
    history.save(&path).await?;
    let saved = History::load(&path).await?;
    assert_eq!(saved.find("local", &id)?.status, "interrupted");
    assert!(saved.find("other", &id).is_err());
    assert!(saved.find("local", "0").is_err());
    Ok(())
}

#[test]
fn retry_narrows_to_failed_names_and_excludes_successes() -> Result<()> {
    let result = |state: &str, names: Vec<String>| Report {
        command: String::new(),
        exit_code: None,
        status: state.into(),
        duration_ms: 0,
        output: String::new(),
        truncated: false,
        names,
        partial: false,
    };
    let run = record(
        "first",
        vec![cargo(), cargo()],
        vec![
            result("passed", vec![]),
            result("failed", vec!["module::bad".into()]),
        ],
    );
    let retry = run.retry()?;
    assert_eq!(
        retry.iter().map(Test::command).collect::<Vec<_>>(),
        ["cargo test --workspace -- --exact module::bad"]
    );
    Ok(())
}
