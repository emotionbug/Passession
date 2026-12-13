use super::*;

fn board(paths: &[&str]) -> Board {
    let mut board = Board::default();
    for &path in paths {
        board
            .append(
                "workspace",
                "/repo",
                Spec {
                    title: "Change".into(),
                    brief: String::new(),
                    provider: "omp".into(),
                    model: "p/model".into(),
                    scopes: if path.is_empty() {
                        Vec::new()
                    } else {
                        vec![path.into()]
                    },
                    depends: vec![],
                },
            )
            .unwrap();
    }
    board
}

fn plan(board: &Board, limits: &Limits, cap: usize) -> Schedule {
    let cards = board
        .tasks
        .iter()
        .map(|task| Card {
            task,
            omp: task.spec.provider == "omp",
            gate: barrier(task, &board.goal, true, false, false),
            estimate: Estimate::default(),
            conflicts: conflicts(task, board),
        })
        .collect::<Vec<_>>();
    schedule(&cards, limits, cap)
}

#[test]
fn nested_scopes_skip_busy_paths_but_do_not_block_disjoint_or_read_only_work() {
    let mut board = board(&["SRC", "main.rs", "", "src-old/main.rs", "tests"]);
    board.tasks[0].spec.provider = "codex".into();
    board.tasks[1].cwd = "/repo/src".into();
    board.tasks[4].spec.depends = vec![1, 2];
    let result = plan(&board, &Limits::default(), 3);
    assert_eq!(result.waves[0].ids, [1, 3, 4]);
    assert_eq!(result.waves[1].ids, [2]);
    assert_eq!(result.waves[2].ids, [5]);
    assert!(result.stalled.is_empty());
    let serial = plan(&board, &Limits::default(), 1);
    assert_eq!(serial.waves.len(), 5);
    assert_eq!(serial.waves[1].ids, [2]);
}

#[test]
fn unresolved_holds_and_pauses_propagate_but_reviews_unlock_only_their_dependents() {
    let mut board = board(&["a", "b", "c", "d", "e", "f", "g"]);
    board.tasks[0].spec.depends = vec![2];
    board.tasks[1].spec.depends = vec![5];
    board.tasks[2].wave = Some("w".into());
    board.tasks[2].paused = true;
    board.tasks[3].spec.depends = vec![7];
    board.tasks[4].held = true;
    board.tasks[5].lane = Lane::Blocked;
    board.tasks[6].lane = Lane::Review;
    board.validate().unwrap();
    let result = plan(&board, &Limits::default(), 6);
    assert_eq!(result.stalled, [1, 2, 3, 5, 6]);
    assert_eq!(result.waves.len(), 1);
    assert_eq!(result.waves[0].ids, [4]);
    assert_eq!(board.tasks[6].lane, Lane::Review);
}

#[test]
fn paused_directory_refuses_new_starts_but_does_not_stop_running_or_foreign_queues() {
    let mut board = board(&["a", "b", "c", "d"]);
    board.tasks[0].wave = Some("local".into());
    board.tasks[0].paused = true;
    board.tasks[2].lane = Lane::Running;
    board.tasks[3].wave = Some("other".into());
    let gate = |i: usize, local| barrier(&board.tasks[i], "", local, true, false);
    assert!(gate(0, true) == Some(Gate::Paused));
    assert!(gate(1, true) == Some(Gate::PausedQueue));
    assert!(gate(1, false) == Some(Gate::Directory));
    assert!(gate(2, true).is_none());
    assert!(gate(3, false).is_none());
}

#[test]
fn a_running_approval_takes_a_slot_and_preexisting_queues_win_ties() {
    let mut board = board(&["a", "b", "c", "d"]);
    board.tasks[1].wave = Some("queue".into());
    let running = &mut board.tasks[3];
    let mut run = Attempt::new(&running.spec);
    run.approvals = 1;
    run.outcome = Outcome::Working;
    running.lane = Lane::Running;
    running.attempts.push(run);
    let limits = Limits {
        project: 4,
        profile: 3,
        team: 3,
        external: 1,
    };
    let result = plan(&board, &limits, 6);
    assert_eq!((result.parallel, result.mixed, result.omp_slots), (4, 3, 2));
    assert_eq!(result.waves[0].ids, [4, 2]);
    assert_eq!(result.waves[1].ids, [1, 3]);
    let result = plan(&board, &limits, 1);
    assert_eq!(result.waves[0].ids, [4]);
    assert_eq!(result.waves[1].ids, [2]);
}

#[test]
fn mixed_batch_retains_omp_cap_until_drained_but_a_new_codex_batch_does_not() {
    let mut board = board(&["a", "b", "c", "d", "e"]);
    for task in &mut board.tasks[1..] {
        task.spec.provider = "codex".into();
    }
    for task in &mut board.tasks[3..] {
        task.spec.depends = vec![3];
    }
    let result = plan(
        &board,
        &Limits {
            project: 2,
            profile: 1,
            ..Limits::default()
        },
        5,
    );
    assert_eq!(result.waves[0].ids, [1]);
    assert_eq!(result.waves[1].ids, [2]);
    assert_eq!(result.waves[2].ids, [3]);
    assert_eq!(result.waves[3].ids, [4, 5]);
}

#[test]
fn parallel_wall_time_and_usage_have_independent_coverage_and_ignore_failed_attempts() {
    let mut board = board(&["a", "b", "c", "d"]);
    board.tasks[1].spec.model = "p/b".into();
    board.tasks[2].spec.model = "p/c".into();
    board.tasks[3].spec.depends = vec![1];
    for (index, ms, input, cost, success) in [
        (0, 1000, 100., Some(0.1), true),
        (1, 2500, 40., None, true),
        (0, 7000, 500., Some(3.), false),
    ] {
        let task = &mut board.tasks[index];
        let mut run = Attempt::new(&task.spec);
        run.started_at = 50;
        run.finished_at = Some(50 + ms);
        run.input_tokens = Some(input);
        run.cost = cost;
        run.outcome = if success {
            Outcome::Completed
        } else {
            Outcome::Failed
        };
        task.attempts.push(run);
    }
    let history = History::collect(&board, &[], &[], "workspace", &HashSet::from(["omp"]));
    let cards = board
        .tasks
        .iter()
        .map(|task| Card {
            task,
            omp: true,
            gate: None,
            conflicts: vec![],
            estimate: history.estimate(task, true, 10_000),
        })
        .collect::<Vec<_>>();
    let parallel = schedule(&cards, &Limits::default(), 3);
    let total = json!(parallel.estimate);
    assert_eq!(total["ms"], json!({"value":3500.,"count":3}));
    assert_eq!(total["input"], json!({"value":240.,"count":3}));
    assert_eq!(total["usd"], json!({"value":0.2,"count":2}));
    assert!(total["output"]["value"].is_null());
    assert_eq!(
        parallel.estimate.forecast(parallel.count),
        json!({"seconds":null,"usd":null,"tokens":null})
    );
    let known = schedule(&cards[..2], &Limits::default(), 2);
    assert_eq!(
        known.estimate.forecast(known.count),
        json!({"seconds":3,"usd":null,"tokens":null})
    );
    assert!(json!(cards[2].estimate)["usd"]["value"].is_null());
    assert_eq!(
        json!(schedule(&cards, &Limits::default(), 1).estimate)["ms"]["value"],
        4500.
    );
}

#[test]
fn late_mission_poll_requires_the_exact_worker_and_turn_and_is_counted_once() {
    let mut board = board(&["a", "b"]);
    let task = &mut board.tasks[0];
    task.lane = Lane::Done;
    let mut run = Attempt::new(&task.spec);
    run.started_at = 10;
    run.finished_at = Some(1010);
    run.agent_id = "worker".into();
    run.turn_id = Some("matched".into());
    run.outcome = Outcome::Completed;
    task.attempts.push(run);
    let mut rows = [
        json!({"id":"worker","workspaceId":"workspace","cwd":"/repo","provider":"omp",
        "labels":{(LABEL):"worker"},"inspectorSamples":{"turns":[
            {"id":"matched","outcome":"turn_completed","model":"p/model","usage":{"inputTokens":30,"outputTokens":10},"costUsd":0.25},
            {"id":"later","outcome":"turn_completed","model":"p/model","usage":{"inputTokens":310,"outputTokens":110},"costUsd":2.5}
        ]}}),
    ];
    let forecast = |rows: &[Value]| {
        History::collect(&board, &[], rows, "workspace", &HashSet::from(["omp"]))
            .estimate(&board.tasks[1], true, 1500)
            .forecast(1)
    };
    assert_eq!(forecast(&rows), json!({"seconds":1,"usd":0.25,"tokens":40}));
    rows[0]["inspectorSamples"]["turns"][0]["mixedModels"] = json!(true);
    assert_eq!(
        forecast(&rows),
        json!({"seconds":null,"usd":null,"tokens":null})
    );
    rows[0]["cwd"] = json!("/elsewhere");
    assert_eq!(
        forecast(&rows),
        json!({"seconds":1,"usd":null,"tokens":null})
    );
}

#[test]
fn omp_deltas_do_not_charge_a_baseline_gap_reset_mixed_turn_or_another_provider() {
    let mut board = board(&["a"]);
    let rows = [
        json!({"id":"one","workspaceId":"workspace","provider":"omp","inspectorSamples":{"turns":[
            {"outcome":"turn_completed","model":"p/model","usage":{"inputTokens":100,"outputTokens":30},"costUsd":0.25},
            {"outcome":"turn_completed","model":"p/model","usage":{"inputTokens":140,"outputTokens":50},"costUsd":0.75,"startMs":10,"endMs":210},
            {"outcome":"turn_completed","model":"p/model","usage":{"inputTokens":3,"outputTokens":1},"costUsd":0.1},
            {"outcome":"turn_completed","model":"p/model"},
            {"outcome":"turn_completed","model":"p/model","usage":{"inputTokens":303,"outputTokens":91},"costUsd":0.5},
            {"outcome":"turn_completed","model":"p/model","mixedModels":true,"usage":{"inputTokens":333,"outputTokens":99},"costUsd":1.5}
        ]}}),
        json!({"id":"two","workspaceId":"workspace","provider":"other","inspectorSamples":{"turns":[
            {"outcome":"turn_completed","model":"p/model","usage":{"inputTokens":600,"outputTokens":78},"costUsd":42.0}
        ]}}),
    ];
    let task = &mut board.tasks[0];
    let mut run = Attempt::new(&task.spec);
    run.started_at = 100;
    run.input_tokens = Some(30.);
    run.output_tokens = Some(25.);
    run.cost = Some(0.1);
    task.lane = Lane::Running;
    task.attempts.push(run);
    let history = History::collect(&board, &[], &rows, "workspace", &HashSet::from(["omp"]));
    let remaining = json!(history.estimate(&board.tasks[0], true, 150));
    assert_eq!(remaining["input"], json!({"count":1,"value":10.}));
    assert_eq!(remaining["usd"], json!({"count":1,"value":0.4}));
    assert_eq!(remaining["ms"]["value"], 150.);
    assert!(remaining["output"]["value"].is_null());
}
