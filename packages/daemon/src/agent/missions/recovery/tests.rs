use super::*;

fn add(board: &mut Board, file: &str, deps: &[u32]) -> Result<u32> {
    board.append(
        "w",
        "/repo",
        Spec {
            title: file.to_owned(),
            brief: String::new(),
            provider: "omp".into(),
            model: "test/model".into(),
            scopes: vec![file.to_owned()],
            depends: deps.to_vec(),
        },
    )
}

fn finish(board: &mut Board, id: u32, outcome: Outcome) -> Result<usize> {
    let i = board.index(id)?;
    let task = &mut board.tasks[i];
    let mut attempt = Attempt::new(&task.spec);
    attempt.turn_id = Some(Uuid::new_v4().to_string());
    task.attempts.push(attempt);
    task.tries += 1;
    task.record(outcome);
    Ok(i)
}

fn done(board: &mut Board, id: u32) -> Result<()> {
    let i = finish(board, id, Outcome::Completed)?;
    board.move_to(i, Lane::Done)
}

#[tokio::test]
async fn durable_diamond_reopens_only_descendants_and_waits_for_both_reviews() -> Result<()> {
    let mut board = Board::default();
    let common = add(&mut board, "base", &[])?;
    let root = add(&mut board, "root", &[common])?;
    let left = add(&mut board, "left", &[root])?;
    let right = add(&mut board, "right", &[root])?;
    let join = add(&mut board, "join", &[left, right])?;
    let sibling = add(&mut board, "sibling", &[common])?;
    let unrelated = add(&mut board, "new", &[])?;
    for id in [common, root, left, right, join, sibling] {
        done(&mut board, id)?;
    }
    board.tasks.reverse();
    let unchanged = serde_json::to_value(&board.tasks[board.index(sibling)?])?;
    let plan = Plan::build(&board, root, None)?;
    assert_eq!(plan.affected, BTreeSet::from([root, left, right, join]));
    assert_eq!(plan.run, [root]);
    assert_eq!(plan.reset, [join, right, left, root]);
    let worker = &board.tasks[board.index(root)?].attempts[0].agent_id;
    let sets = json!([{"agent":worker,"id":"captured","omitted":0,"files":[{"changed":true,"conflict":false}]}]);
    let checkpoint = plan.checkpoint(&mut board, root, &sets)?;
    let home = tempfile::tempdir()?;
    let path = file(home.path(), "project");
    save(&path, &mut board).await?;
    let mut board = load(&path).await?;
    let cp = &board.recovery[0];
    assert_eq!(cp.id, checkpoint);
    let before = cp.before.iter().find(|step| step.id == root).unwrap();
    assert_eq!(before.lane, Lane::Done);
    assert_eq!(before.capture.as_ref().unwrap().id, "captured");
    assert_eq!(before.capture.as_ref().unwrap().changed, 1);
    let i = finish(&mut board, root, Outcome::Completed)?;
    assert!(Plan::build(&board, root, Some(0))?.run.is_empty());
    board.move_to(i, Lane::Done)?;
    assert_eq!(Plan::build(&board, root, Some(0))?.run, [right, left]);
    done(&mut board, left)?;
    let i = finish(&mut board, right, Outcome::Completed)?;
    assert!(Plan::build(&board, root, Some(0))?.run.is_empty());
    board.move_to(i, Lane::Done)?;
    assert_eq!(Plan::build(&board, root, Some(0))?.run, [join]);
    assert_eq!(
        serde_json::to_value(&board.tasks[board.index(sibling)?])?,
        unchanged
    );
    assert_eq!(board.tasks[board.index(unrelated)?].lane, Lane::Backlog);
    Ok(())
}

#[test]
fn canceled_attempt_old_approval_and_edited_graph_never_release_children() -> Result<()> {
    let mut board = Board::default();
    let root = add(&mut board, "root", &[])?;
    let next = add(&mut board, "next", &[root])?;
    finish(&mut board, root, Outcome::Failed)?;
    let plan = Plan::build(&board, root, None)?;
    assert_eq!(plan.run, [root]);
    plan.checkpoint(&mut board, root, &Value::Null)?;
    let i = finish(&mut board, root, Outcome::Canceled)?;
    assert_eq!(Plan::build(&board, root, Some(0))?.run, [root]);
    board.move_to(i, Lane::Backlog)?;
    board.move_to(i, Lane::Review)?;
    board.move_to(i, Lane::Done)?;
    assert_eq!(
        Plan::build(&board, root, Some(0))?.reason,
        Some("oldResult")
    );
    let i = board.index(next)?;
    board.tasks[i].spec.brief = "new instructions".into();
    assert_eq!(Plan::build(&board, root, Some(0))?.reason, Some("stale"));
    board.tasks[i].spec.brief.clear();
    add(&mut board, "indirect", &[next])?;
    assert_eq!(Plan::build(&board, root, Some(0))?.reason, Some("stale"));
    Ok(())
}

#[test]
fn protect_other_directories_active_workers_and_unrelated_results() -> Result<()> {
    let mut board = Board::default();
    let root = add(&mut board, "src/a", &[])?;
    let child = add(&mut board, "src/b", &[root])?;
    done(&mut board, root)?;
    let i = board.index(child)?;
    board.tasks[i].workspace_id = "other".into();
    assert_eq!(Plan::build(&board, root, None)?.reason, Some("foreign"));
    board.tasks[i].workspace_id = "w".into();
    board.tasks[i].wave = Some("queued".into());
    assert_eq!(Plan::build(&board, root, None)?.reason, Some("active"));
    board.tasks[i].dequeue();
    board.tasks[i].held = true;
    let other = add(&mut board, "A", &[])?;
    let j = board.index(other)?;
    board.tasks[j].cwd = "/repo/src".into();
    done(&mut board, other)?;
    let plan = Plan::build(&board, root, None)?;
    assert!(plan.run.is_empty());
    assert_eq!(plan.shared, BTreeSet::from([other]));
    board.tasks[j].cwd = "/repo-copy/src".into();
    Plan::build(&board, root, None)?.checkpoint(&mut board, root, &Value::Null)?;
    done(&mut board, root)?;
    assert!(board.tasks[i].held);
    assert!(Plan::build(&board, root, Some(0))?.run.is_empty());
    board.tasks[i].held = false;
    assert_eq!(Plan::build(&board, root, Some(0))?.run, [child]);
    Ok(())
}

#[test]
fn preview_cannot_cross_connections_or_be_replayed_after_a_changed_input() {
    let owner = Uuid::new_v4().to_string();
    let token = Permit::issue(owner.clone(), "before".into());
    assert!(Permit::consume("other", &token, "before").is_err());
    assert!(Permit::consume(&owner, &token, "after").is_err());
    assert!(Permit::consume(&owner, &token, "before").is_err());
    let token = Permit::issue(owner.clone(), "current".into());
    Permit::consume(&owner, &token, "current").unwrap();
    assert!(Permit::consume(&owner, &token, "current").is_err());
}
