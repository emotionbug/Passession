use super::*;
use paseo_protocol::wire::{Direction, validate_session};

fn workflow() -> Workflow {
    Workflow {
        id: Uuid::new_v4().to_string(),
        workspace_id: "linked".into(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        revision: 1,
        definition: WorkflowDefinition {
            name: "Inspect and test".into(),
            steps: vec![
                WorkflowStep {
                    prompt: "Inspect the change".into(),
                    model: Some("openai/gpt-5".into()),
                    require_approval: false,
                    ..Default::default()
                },
                WorkflowStep {
                    provider: "codex".into(),
                    prompt: "Verify the change".into(),
                    ..Default::default()
                },
            ],
        },
        run: None,
    }
}

#[test]
fn gated_retry_preserves_completed_steps_and_original_template() -> Result<()> {
    let mut record = workflow();
    apply_action(&mut record, Action::Start)?;
    let run = record.run.as_mut().unwrap();
    let first = claim_step(run)?;
    assert!(settle(
        run,
        &first.agent_id,
        Ok(Settlement::Completed(Some("notes".into())))
    ));
    assert_eq!(run.phase, Phase::AwaitingApproval);
    assert!(claim_step(run).is_err());
    assert!(apply_action(&mut record, Action::Start).is_err());
    apply_action(&mut record, Action::Approve)?;
    assert!(apply_action(&mut record, Action::Approve).is_err());
    let run = record.run.as_mut().unwrap();
    let second = claim_step(run)?;
    assert!(settle(
        run,
        &second.agent_id,
        Err(anyhow!("provider unavailable"))
    ));
    assert_eq!(run.error.as_deref(), Some("provider unavailable"));
    record.definition.steps[1].provider = "claude".into();
    apply_action(&mut record, Action::Retry)?;
    assert_eq!(record.run.as_ref().unwrap().phase, Phase::AwaitingApproval);
    apply_action(&mut record, Action::Approve)?;
    let run = record.run.as_mut().unwrap();
    assert_eq!(run.completed[0].agent_id, first.agent_id);
    assert_eq!(run.completed[0].output.as_deref(), Some("notes"));
    assert_eq!(run.steps[run.completed.len()].provider, "codex");
    let retry = claim_step(run)?;
    assert_ne!(retry.agent_id, second.agent_id);
    assert!(!settle(
        run,
        &second.agent_id,
        Ok(Settlement::Completed(None))
    ));
    assert!(settle(
        run,
        &retry.agent_id,
        Ok(Settlement::Completed(None))
    ));
    assert_eq!(run.phase, Phase::Succeeded);
    assert!(apply_action(&mut record, Action::Retry).is_err());
    Ok(())
}

#[test]
fn stopping_during_completion_never_resends_successful_step() -> Result<()> {
    let mut record = workflow();
    apply_action(&mut record, Action::Start)?;
    let first = claim_step(record.run.as_mut().unwrap())?;
    apply_action(&mut record, Action::Stop)?;
    let run = record.run.as_mut().unwrap();
    assert_eq!(run.phase, Phase::Stopping);
    assert!(settle(
        run,
        &first.agent_id,
        Ok(Settlement::Completed(Some("done".into())))
    ));
    assert_eq!(run.phase, Phase::Stopped);
    apply_action(&mut record, Action::Retry)?;
    let run = record.run.as_ref().unwrap();
    assert_eq!(run.phase, Phase::AwaitingApproval);
    assert_eq!(run.completed[0].agent_id, first.agent_id);
    Ok(())
}

#[test]
fn refused_stop_fences_all_start_and_retry_attempts() -> Result<()> {
    let mut record = workflow();
    apply_action(&mut record, Action::Start)?;
    let first = claim_step(record.run.as_mut().unwrap())?;
    apply_action(&mut record, Action::Stop)?;
    assert!(settle(
        record.run.as_mut().unwrap(),
        &first.agent_id,
        Err(anyhow!("interrupt refused"))
    ));
    assert_eq!(record.run.as_ref().unwrap().phase, Phase::StopFailed);
    assert!(apply_action(&mut record, Action::Start).is_err());
    assert!(apply_action(&mut record, Action::Retry).is_err());
    apply_action(&mut record, Action::Stop)?;
    assert!(settle(
        record.run.as_mut().unwrap(),
        &first.agent_id,
        Ok(Settlement::Canceled)
    ));
    assert_eq!(record.run.unwrap().phase, Phase::Stopped);
    Ok(())
}

#[tokio::test]
async fn interrupted_claim_survives_restart_and_rejects_stale_approval() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("workflows");
    let mut record = workflow();
    apply_action(&mut record, Action::Start)?;
    let attempt = claim_step(record.run.as_mut().unwrap())?;
    let store = Store::open(path.clone()).await?;
    let record = store
        .commit(&mut *store.records.lock().await, record)
        .await?;
    drop(store);
    let reopened = Store::open(path.clone()).await?;
    let app = AppState::new(
        dir.path().join("home"),
        dir.path().into(),
        std::env::current_exe()?,
    );
    work(&reopened, &app, &record.id, &CancellationToken::new()).await?;
    drop(reopened);
    let recovered = Store::open(path).await?;
    let result = recovered.list(&json!({"workspaceId":"linked"})).await?;
    let recovered_record: Workflow = serde_json::from_value(result["workflows"][0].clone())?;
    assert!(verify_revision(&recovered_record, "linked", record.revision).is_err());
    assert!(verify_revision(&recovered_record, "different", recovered_record.revision).is_err());
    let mut run = recovered_record.run.unwrap();
    assert_eq!(run.phase, Phase::Interrupted);
    assert_eq!(run.current.as_ref().unwrap().agent_id, attempt.agent_id);
    assert!(claim_step(&mut run).is_err());
    assert_eq!(
        recovered.list(&json!({"workspaceId":"different"})).await?["workflows"],
        json!([])
    );
    Ok(())
}

#[test]
fn wire_rejects_malformed_approval_flags_and_unknown_actions() -> Result<()> {
    let record = workflow();
    let mut save = json!({
        "type":SAVE, "requestId":"save", "workspaceId":record.workspace_id,
        "workflowId":record.id, "revision":0, "definition":record.definition,
    });
    validate_session(&save, Direction::Inbound)?;
    save["definition"]["steps"][0]["requireApproval"] = json!("false");
    assert!(validate_session(&save, Direction::Inbound).is_err());
    let mut control = json!({
        "type":CONTROL, "requestId":"start", "workspaceId":record.workspace_id,
        "workflowId":record.id, "revision":1, "action":"start",
    });
    validate_session(&control, Direction::Inbound)?;
    control["action"] = json!("push");
    assert!(validate_session(&control, Direction::Inbound).is_err());
    Ok(())
}
