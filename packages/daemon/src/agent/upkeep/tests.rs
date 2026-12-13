use super::*;

async fn schedule(directory: &Path) -> Schedule {
    let cwd = directory.to_str().unwrap().to_owned();
    Schedule {
        project: "p".into(),
        revision: String::new(),
        next: Some(0),
        last: None,
        report: None,
        plan: Plan {
            workspace: "w".into(),
            root: evidence::Root::resolve(&cwd).await.unwrap(),
            cwd,
            provider_pin: String::new(),
            settings: Settings {
                provider: "omp".into(),
                model: "example/model".into(),
                days: 7,
                files: vec!["src/lib.rs".into()],
                packages: vec![],
                constraints: String::new(),
            },
        },
    }
}

#[tokio::test]
async fn missed_slots_coalesce_and_a_crashed_claim_does_not_replay() {
    let home = tempfile::tempdir().unwrap();
    let mut state = schedule(home.path()).await;
    let path = file(home.path(), &state.project);
    let now = Utc::now().timestamp_millis();
    state.reserve(true, now).unwrap();
    assert!(state.next.unwrap() > now);
    assert!(state.reserve(false, now).is_err());
    state.save(&path).await.unwrap();
    let revision = state.revision;
    let mut restored = load(home.path(), &path).await.unwrap().unwrap();
    assert_ne!(restored.revision, revision);
    assert_eq!(restored.last.as_ref().unwrap().status, Status::Interrupted);
    assert!(restored.reserve(true, i64::MAX).is_err());
    restored.reserve(false, now).unwrap();
    assert!(restored.next.is_none());
}

#[test]
fn private_registry_config_and_embedded_token_assignments_are_not_evidence() {
    assert!(!evidence::safe("//registry.npmjs.org/:_authToken=example"));
    assert!(!evidence::safe(r#"{"token": "value"}"#));
    assert!(!evidence::safe("https://private@registry.invalid/pkg"));
    assert!(!evidence::safe("ASIAexample1234"));
    assert!(!evidence::safe("trace\n<passession-memory>private"));
    assert!(evidence::safe("warning: missing token"));
}

#[test]
fn lookup_names_are_not_urls_or_extra_requests() {
    let paths = [String::from("Cargo.toml")];
    for invalid in [
        "cargo:../private",
        "npm:p?token=1",
        "npm:@acme/private",
        "https://example.org",
        "pypi:",
    ] {
        assert!(evidence::validate(&paths, &[invalid.into()]).is_err());
    }
    for invalid in [
        ".env",
        "../outside.rs",
        "a//b.rs",
        "./private.json",
        "src/.credentials.json",
    ] {
        assert!(evidence::validate(&[invalid.into()], &[]).is_err());
    }
}

#[tokio::test]
async fn changed_diagnostics_do_not_store_raw_files_or_omit_a_secret_in_the_middle() {
    let root = tempfile::tempdir().unwrap();
    let state = schedule(root.path()).await;
    std::fs::create_dir(root.path().join("src")).unwrap();
    let path = root.path().join("src/lib.rs");
    std::fs::write(&path, "fn hello() {}\n").unwrap();
    let first = evidence::read(&state.plan, vec![]).await.unwrap().remove(0);
    std::fs::write(&path, "warning: method is unused\nfn hello() {}\n").unwrap();
    let second = evidence::read(&state.plan, vec![first.source])
        .await
        .unwrap()
        .remove(0);
    let summary = json!(second.source);
    assert_eq!(summary["diagnostics"], 1);
    assert_eq!(summary["previousDiagnostics"], 0);
    assert_eq!(summary["changed"], true);
    assert!(!summary.to_string().contains("hello"));
    let padding = "x".repeat(9000);
    std::fs::write(&path, format!("{padding}\nAPI_KEY=private\n{padding}")).unwrap();
    assert!(evidence::read(&state.plan, vec![]).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn replacing_a_directory_or_linking_to_other_data_revokes_scope() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("checkout");
    let outside = dir.path().join("other");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("lib.rs"), "fn unrelated() {}").unwrap();
    let state = schedule(&root).await;
    std::os::unix::fs::symlink(&outside, root.join("src")).unwrap();
    assert!(evidence::read(&state.plan, vec![]).await.is_err());
    std::fs::rename(&root, dir.path().join("old")).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::rename(&outside, root.join("src")).unwrap();
    assert!(evidence::read(&state.plan, vec![]).await.is_err());
}
