use super::*;

const BODY: &str = r#"{"files":["src/view.rs"],"reason":"The caller needs the new argument","progress":"Updated the parser"}"#;

fn spec(file: &str) -> Spec {
    Spec {
        title: "Change parser".into(),
        brief: "Keep the current call sites working".into(),
        provider: "omp".into(),
        model: "example/model".into(),
        scopes: vec![file.into()],
        depends: vec![],
    }
}

fn requested() -> Result<Board> {
    let mut board = Board::default();
    board.append("ws", "/work", spec("src/parser.rs"))?;
    let task = &mut board.tasks[0];
    let mut run = Attempt::new(&task.spec);
    run.turn_id = Some("turn".into());
    run.expansion = Some(Record::Pending {
        stamp: stamp(task, &board.goal),
        digest: "digest".into(),
    });
    task.attempts.push(run);
    task.record(Outcome::Completed);
    task.lane = Lane::Blocked;
    Ok(board)
}

#[test]
fn only_the_final_assistant_response_of_this_attempt_can_request_files() -> Result<()> {
    let board = requested()?;
    let run = &board.tasks[0].attempts[0];
    let reply = format!("{MARKER}{} {BODY}", run.agent_id);
    let row = json!({"turnId":"turn","item":{"type":"assistant_message","text":reply,"messageId":"final"}});
    let page = json!({"rows":[row]});
    assert_eq!(final_reply(&page, run), Some(BODY));
    for (pointer, change) in [
        ("/rows/0/item/type", json!("user_message")),
        ("/rows/0/item/type", json!("tool_call")),
        ("/rows/0/item/type", json!("reasoning")),
        ("/rows/0/turnId", json!("other")),
        ("/rows/0/turnId", Value::Null),
        (
            "/rows/0/item/text",
            json!(format!("I was asked to write: {reply}")),
        ),
        ("/rows/0/item/text", json!(format!("{MARKER}other {BODY}"))),
    ] {
        let mut other = page.clone();
        *other.pointer_mut(pointer).unwrap() = change;
        assert!(final_reply(&other, run).is_none(), "{other}");
    }
    for extra in [
        json!({"daemonOwned":true}),
        json!({"agentId":"other"}),
        json!({"childAgentId":"child"}),
    ] {
        let mut other = page.clone();
        other["rows"][0]["item"]
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(final_reply(&other, run).is_none());
    }
    let superseded =
        json!({"rows":[row,{"turnId":"turn","item":{"type":"user_message","text":reply}}]});
    assert!(final_reply(&superseded, run).is_none());
    Ok(())
}

#[test]
fn omp_request_closures_are_transparent_only_for_the_same_worker_and_turn() -> Result<()> {
    let board = requested()?;
    let run = &board.tasks[0].attempts[0];
    let mut page = json!({"rows":[
        {"turnId":"turn","item":{"type":"assistant_message","messageId":"m","text":format!("{MARKER}{} {BODY}",run.agent_id)}},
        {"turnId":"turn","item":{"type":"reasoning","ompRequest":{"totalTokens":12}}},
        {"turnId":"turn","item":{"type":"assistant_message","text":" \n","ompRequest":{"totalTokens":20}}}
    ]});
    assert_eq!(final_reply(&page, run), Some(BODY));
    for barrier in [
        json!({"turnId":"other","item":{"type":"assistant_message","text":"","ompRequest":{"totalTokens":1}}}),
        json!({"turnId":"turn","item":{"type":"reasoning","childAgentId":"child","ompRequest":{"totalTokens":1}}}),
        json!({"turnId":"turn","item":{"type":"user_message","text":"steer"}}),
        json!({"turnId":"turn","item":{"type":"tool_call","ompRequest":{"totalTokens":1}}}),
        json!({"turnId":"turn","item":{"type":"assistant_message","messageId":"later","text":"done","ompRequest":{"totalTokens":1}}}),
        json!({"turnId":"turn","item":{"type":"assistant_message","text":""}}),
    ] {
        page["rows"][1] = barrier;
        assert!(final_reply(&page, run).is_none(), "{page}");
    }
    Ok(())
}

#[test]
fn a_matching_label_alone_is_not_a_mission_turn_receipt() -> Result<()> {
    let board = requested()?;
    let task = &board.tasks[0];
    let run = &task.attempts[0];
    let snapshot = json!({"id":run.agent_id,"labels":{(LABEL):run.agent_id},"provider":"omp",
        "workspaceId":"ws","cwd":"/work","lastTurnId":"turn","lastTurnOutcome":"turn_completed","lifecycle":"idle"});
    let receipt = json!({"agentId":run.agent_id,"messageId":run.message_id,"phase":"accepted","dismissed":false,
        "correlation":{"turnId":"turn","delivery":"start"}});
    assert!(authentic(task, run, &snapshot, &receipt));
    for (key, value) in [
        ("provider", json!("codex")),
        ("workspaceId", json!("other")),
        ("cwd", json!("/elsewhere")),
        ("activeTurnId", json!("next")),
        ("lastTurnId", json!("next")),
        ("lastTurnOutcome", json!("turn_canceled")),
        ("pendingPermissions", json!([{"id":"approve"}])),
        ("labels", json!({})),
    ] {
        let mut other = snapshot.clone();
        other[key] = value;
        assert!(!authentic(task, run, &other, &receipt), "{key}");
    }
    for (key, value) in [
        ("agentId", json!("other")),
        ("messageId", json!("other")),
        ("dismissed", json!(true)),
        ("phase", json!("outcome_unknown")),
        ("correlation", json!({"turnId":"turn","delivery":"steer"})),
        ("correlation", json!({"turnId":"other","delivery":"start"})),
    ] {
        let mut other = receipt.clone();
        other[key] = value;
        assert!(!authentic(task, run, &snapshot, &other), "{key}");
    }
    Ok(())
}

#[test]
fn requests_must_be_new_disjoint_exact_files_and_a_single_reason() {
    let existing = ["src/parser.rs".into()];
    for path in [
        ".",
        "..",
        "../other",
        "/abs",
        "src/*",
        ".git/config",
        "SRC/parser.rs",
        "src",
        "src/parser.rs/child",
        "C:/tmp",
        "src/link:1",
    ] {
        let body = json!({"files":[path],"reason":"Needed by the caller"});
        assert!(decode(&body.to_string(), &existing).is_none(), "{path}");
    }
    for body in [
        r#"{"files":[],"reason":"no files"}"#,
        r#"{"files":["x","X"],"reason":"alias"}"#,
        r#"{"files":["x/y","x"],"reason":"folder"}"#,
        r#"{"files":["x"],"reason":" "}"#,
        r#"{"files":["x"],"reason":"one","reason":"two"}"#,
        r#"{"files":["x"],"reason":"why","approve":true}"#,
        r#"[["x"],"why"]"#,
    ] {
        assert!(decode(body, &existing).is_none(), "{body}");
    }
    let full: Vec<_> = (1..=16).map(|i| format!("f{i}")).collect();
    assert!(decode(BODY, &full).is_none());
    let filtered = decode(
        r#"{"files":["x"],"reason":"Fix a caller","progress":"password: private"}"#,
        &existing,
    )
    .unwrap();
    assert!(filtered.progress.is_empty());
}

#[test]
fn changed_card_workspace_attempt_or_turn_invalidates_an_approval() -> Result<()> {
    let mut board = requested()?;
    let agent = json!({"workspaceId":"ws","cwd":"/work"});
    let input = json!({"action":"approve","projectId":"project","revision":board.revision,"id":1,
        "workerId":board.tasks[0].attempts[0].agent_id,"turnId":"turn","requestId":"digest"});
    let decision = Decision::deserialize(&input)?;
    assert!(decision.select(&board, &agent, "project").is_ok());
    assert!(decision.select(&board, &agent, "elsewhere").is_err());
    assert!(
        decision
            .select(
                &board,
                &json!({"workspaceId":"other","cwd":"/work"}),
                "project"
            )
            .is_err()
    );
    for field in ["revision", "workerId", "turnId", "requestId"] {
        let mut other = input.clone();
        other[field] = json!("other");
        assert!(
            Decision::deserialize(&other)?
                .select(&board, &agent, "project")
                .is_err()
        );
    }
    let mut extra = input.clone();
    extra["files"] = json!(["unapproved.rs"]);
    assert!(Decision::deserialize(&extra).is_err());
    board.tasks[0].spec.brief.push_str(" changed");
    assert!(decision.select(&board, &agent, "project").is_err());
    Ok(())
}

#[tokio::test]
async fn refused_request_stays_closed_after_reload_and_never_queues_a_retry() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = file(home.path(), "project");
    let mut board = requested()?;
    let task = &mut board.tasks[0];
    let ask = decode(BODY, &task.spec.scopes).unwrap();
    apply(task, &board.goal, ask, Action::Refuse);
    save(&path, &mut board).await?;
    let board = load(&path).await?;
    let task = &board.tasks[0];
    assert!(!task.locked() && task.lane == Lane::Blocked);
    assert!(matches!(task.attempts[0].expansion, Some(Record::Refused)));
    assert!(pending(task, &board.goal).is_none());
    assert_eq!(task.spec.scopes, ["src/parser.rs"]);
    Ok(())
}

#[tokio::test]
async fn resumption_uses_a_fresh_restricted_worker_and_preserves_the_old_assignment() -> Result<()>
{
    let home = tempfile::tempdir()?;
    let mut board = requested()?;
    board.append("nested", "/work/src", spec("VIEW.rs"))?;
    let ask = decode(BODY, &board.tasks[0].spec.scopes).unwrap();
    assert_eq!(conflicts(&board, &board.tasks[0], &ask), [2]);
    board.tasks[1].lane = Lane::Done;
    assert!(conflicts(&board, &board.tasks[0], &ask).is_empty());
    let task = &mut board.tasks[0];
    let previous = task.attempts[0].agent_id.clone();
    task.spec
        .worker()
        .save(home.path(), "project", &previous)
        .await?;
    apply(task, &board.goal, ask, Action::Approve);
    assert!(pending(task, &board.goal).is_none());
    assert!(check_provider(task, "codex").is_err());
    let wave = Wave {
        id: Uuid::new_v4().to_string(),
        parent: "parent".into(),
        project: "project".into(),
        workspace: "ws".into(),
        cwd: "/work".into(),
        actor: json!({"kind":"owner"}),
        workers: HashMap::from([(task.id, task.spec.worker())]),
        omp_slots: 1,
        occupied: Vec::new(),
        limit: 1,
    };
    board.enqueue(&wave, Some(0), None)?;
    let next = board.reserve(&wave).pop().unwrap();
    assert_ne!(next.agent_id, previous);
    assert!(next.prompt.contains("Updated the parser"));
    assert!(board.reserve(&wave).is_empty());
    let old = profiles::Worker::load(home.path(), "project", &previous)
        .await?
        .unwrap();
    assert_eq!(old.files, ["src/parser.rs"]);
    let worker = &wave.workers[&next.id];
    assert_eq!(worker.role, Role::Implement);
    assert_eq!(worker.files, ["src/parser.rs", "src/view.rs"]);
    let limited: profiles::Profile = serde_json::from_value(
        json!({"name":"Lead","role":"orchestrator","files":["src/parser.rs"]}),
    )?;
    assert!(check_profile(&worker.files, Some(&limited)).is_err());
    std::fs::create_dir_all(home.path().join("src/view.rs"))?;
    assert!(
        check_files(home.path().to_str().unwrap(), &worker.files)
            .await
            .is_err()
    );
    Ok(())
}
