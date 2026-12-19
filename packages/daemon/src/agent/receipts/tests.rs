use super::*;
use crate::agent::actions::tests::receipted_cell;
use crate::agent::storage::atomic_json;
use crate::providers::api::{PromptAck, PromptDeliveryError};
use crate::state::AppState;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Default)]
struct Hooks {
    exists: AtomicBool,
    validations: AtomicUsize,
    reject_completed: AtomicBool,
}
#[async_trait]
impl CreationHooks for Hooks {
    async fn exists(&self, _: &str, _: &str) -> Result<bool> {
        Ok(self.exists.load(Ordering::SeqCst))
    }
    async fn validate_completed(&self, _: &Value) -> Result<()> {
        self.validations.fetch_add(1, Ordering::SeqCst);
        if self.reject_completed.load(Ordering::SeqCst) {
            bail!("Previously created agent no longer exists");
        }
        Ok(())
    }
}
fn input(kind: &str) -> CreationInput {
    CreationInput {
        kind: kind.to_owned(),
        key: "intent".to_owned(),
        request: json!({"prompt":"hello","config":{"cwd":"/project","provider":"custom"}}),
        workspace_id: Some("wks_0123456789abcdef".to_owned()),
        agent_id: Some("agent".to_owned()),
        has_agent: true,
        has_prompt: true,
    }
}
async fn run(
    store: &CreationReceipts,
    input: &CreationInput,
    hooks: &Hooks,
) -> Result<CreationGuard> {
    match store.begin(input, hooks).await? {
        CreationAdmission::Run(guard) => Ok(guard),
        _ => bail!("Expected creation runner"),
    }
}

async fn owned(receipts: &MessageReceipts, message_id: &str, request: &Value) -> Result<LiveGuard> {
    match receipts.admit("agent", message_id, request).await? {
        Admission::Run(owner) => Ok(owner),
        _ => bail!("Expected send owner"),
    }
}
async fn replayed(receipts: &MessageReceipts, message_id: &str, request: &Value) -> Result<Value> {
    match receipts.admit("agent", message_id, request).await? {
        Admission::Replay(receipt) => Ok(receipt),
        _ => bail!("Expected receipt replay"),
    }
}
fn send_key(message_id: &str) -> Result<String> {
    digest(&json!(["send", "agent", message_id]))
}

#[tokio::test]
async fn disconnected_send_finishes_once_and_replays_the_original_turn() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = AppState::new(
        root.path().join("home"),
        root.path().into(),
        std::env::current_exe()?,
    );
    let id = "00000000-0000-4000-8000-000000000051";
    let cell = receipted_cell(&app, id).await;
    let manager = &app.agents;
    let actor = json!({"kind":"owner"});
    let input = json!({
        "messageId":"lost-response",
        "text":"withhold synthetic user message until interrupted"
    });
    let mut events = manager.receipts()?.subscribe_events();
    let blocked = cell.mutation.lock().await;
    // Drop the RPC future after durable admission while its detached owner
    // still waits on the agent. The second connection sends the identical ID.
    tokio::select! {
        result = manager.send(&actor, id, input.clone()) => panic!("premature reply: {result:?}"),
        update = tokio::time::timeout(Duration::from_secs(3), events.recv()) => {
            assert_eq!(update??["payload"]["receipt"]["phase"], "preparing");
        }
    }
    drop(blocked);
    let duplicate =
        tokio::time::timeout(Duration::from_secs(3), manager.send(&actor, id, input)).await??;
    assert_eq!(duplicate["deduplicated"], true);
    assert_eq!(duplicate["receipt"]["phase"], "submitted");
    assert_eq!(
        duplicate["turnId"],
        cell.data.lock().await.snapshot["activeTurnId"]
    );
    // Now lose the reply *after* native steering. Select the committed event
    // even if the RPC reply is ready in the same scheduler tick.
    let steer = json!({"messageId":"lost-steer","text":"revise","activeTurnBehavior":"steer"});
    let mut events = manager.receipts()?.subscribe_events();
    let accepted = tokio::select! {
        biased;
        update = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame = events.recv().await?;
                let receipt = &frame["payload"]["receipt"];
                if receipt["phase"] == "accepted" {
                    break Ok::<_, anyhow::Error>(receipt.clone());
                }
            }
        }) => update??,
        result = manager.send(&actor, id, steer.clone()) => panic!("premature reply: {result:?}"),
    };
    assert_eq!(accepted["correlation"]["turnId"], duplicate["turnId"]);
    let repeated = manager.send(&actor, id, steer).await?;
    assert_eq!(repeated["deduplicated"], true);
    assert_eq!(repeated["receipt"], accepted);
    let rows = cell.timeline.lock().unwrap().all_rows()?;
    for message_id in ["lost-response", "lost-steer"] {
        assert_eq!(
            rows.iter()
                .filter(|row| row["item"]["clientMessageId"] == message_id)
                .count(),
            1
        );
    }
    let conflict = manager
        .send(
            &actor,
            id,
            json!({"messageId":"lost-response","text":"edited"}),
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.to_string(), KEY_CONFLICT);
    let restarted = MessageReceipts::new(app.home.clone());
    assert_eq!(
        restarted.get(id, "lost-response").await?,
        duplicate["receipt"]
    );
    assert_eq!(restarted.get(id, "lost-steer").await?, accepted);
    manager.control(&actor, id, "cancel", json!({})).await?;
    cell.cancel.cancel();
    cell.task.lock().await.take().unwrap().await?;
    Ok(())
}

#[tokio::test]
async fn native_steer_survives_a_failed_timeline_commit_and_lost_reply() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = AppState::new(
        root.path().join("home"),
        root.path().into(),
        std::env::current_exe()?,
    );
    let id = "00000000-0000-4000-8000-000000000052";
    let cell = receipted_cell(&app, id).await;
    let manager = &app.agents;
    let actor = json!({"kind":"owner"});
    let started = manager
        .send(
            &actor,
            id,
            json!({"messageId":"anchor","text":"withhold synthetic user message until interrupted"}),
        )
        .await?;
    rusqlite::Connection::open(manager.timeline_path(id)?)?.execute_batch(
        "CREATE TRIGGER reject_prompt BEFORE INSERT ON timeline_rows
         WHEN instr(NEW.row_json, 'timeline-failed') > 0
         BEGIN SELECT RAISE(ABORT, 'timeline commit fault'); END;",
    )?;
    let input = json!({"messageId":"timeline-failed","text":"revise","activeTurnBehavior":"steer"});
    let error = manager.send(&actor, id, input.clone()).await.unwrap_err();
    let receipt = &error.downcast_ref::<SendReceiptError>().unwrap().receipt;
    assert_eq!(receipt["phase"], "accepted");
    assert_eq!(receipt["correlation"]["turnId"], started["turnId"]);
    let restarted = MessageReceipts::new(app.home.clone());
    assert_eq!(restarted.get(id, "timeline-failed").await?, *receipt);
    // The trigger is still installed. Repeating the native call and appending
    // the canonical prompt again would fail instead of returning the receipt.
    let replayed = manager.send(&actor, id, input).await?;
    assert_eq!(replayed["deduplicated"], true);
    assert_eq!(replayed["receipt"], *receipt);
    manager.control(&actor, id, "cancel", json!({})).await?;
    cell.cancel.cancel();
    cell.task.lock().await.take().unwrap().await?;
    Ok(())
}

#[tokio::test]
async fn receipt_write_failure_only_permits_retry_before_effects() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = AppState::new(
        root.path().join("home"),
        root.path().into(),
        std::env::current_exe()?,
    );
    let id = "00000000-0000-4000-8000-000000000053";
    let cell = receipted_cell(&app, id).await;
    let manager = &app.agents;
    let receipts = manager.receipts()?;
    let actor = json!({"kind":"owner"});
    let input =
        json!({"messageId":"write","text":"withhold synthetic user message until interrupted"});
    receipts.fail_next_write("preparing");
    let error = manager.send(&actor, id, input.clone()).await.unwrap_err();
    assert!(error.is::<std::io::Error>());
    assert_eq!(receipts.get(id, "write").await?["phase"], "missing");

    receipts.fail_next_write("dispatching");
    let error = manager.send(&actor, id, input.clone()).await.unwrap_err();
    let unsent = &error.downcast_ref::<SendReceiptError>().unwrap().receipt;
    assert_eq!(unsent["phase"], "not_delivered");
    assert_eq!(unsent["canRetry"], true);
    assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], "live-turn");

    receipts.fail_next_write("submitted");
    let error = manager.send(&actor, id, input.clone()).await.unwrap_err();
    assert_eq!(error.to_string(), OUTCOME_UNKNOWN);
    assert!(error.is::<std::io::Error>());
    let active = cell.data.lock().await.snapshot["activeTurnId"].clone();
    assert!(active.is_string() && active != "live-turn");
    let disk = MessageReceipts::observe_persisted(&app.home, id, "write").await?;
    assert_eq!(disk["phase"], "dispatching");
    let restarted = MessageReceipts::new(app.home.clone());
    let unknown = restarted.get(id, "write").await?;
    assert_eq!(unknown["phase"], "outcome_unknown");
    assert_eq!(unknown["canRetry"], false);
    assert_eq!(
        manager
            .send(&actor, id, input)
            .await
            .unwrap_err()
            .to_string(),
        OUTCOME_UNKNOWN
    );
    assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], active);
    manager.control(&actor, id, "cancel", json!({})).await?;
    cell.cancel.cancel();
    cell.task.lock().await.take().unwrap().await?;
    Ok(())
}

#[tokio::test]
async fn late_native_ack_recovers_the_turn_after_a_failed_submission_write() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"continue"});
    let owner = owned(&receipts, "message", &request).await?;
    let gate = DispatchGate::new("agent", vec!["message".into()], true);
    receipts.begin(&gate).await?;
    gate.invoke();
    gate.correlate(json!({"turnId":"turn","delivery":"start"}));
    let (send, receive) = tokio::sync::oneshot::channel();
    gate.acknowledge_later(Box::pin(async move { receive.await.unwrap() }));
    let mut events = receipts.subscribe_events();
    let result = json!({"disposition":"turn_started","turnId":"turn"});
    receipts.fail_next_write("submitted");
    receipts.checkpoint(&gate, result.clone()).await;
    let error = receipts
        .settle_dispatch(&gate, &Ok(result))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), OUTCOME_UNKNOWN);
    drop(owner);
    drop(gate);
    let before = receipts.get("agent", "message").await?;
    assert_eq!(before["phase"], "dispatching");
    send.send(PromptAck::Accepted(json!({"nativeRequestId":"native"})))
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(1), events.recv()).await??;
    let accepted = &event["payload"]["receipt"];
    assert_eq!(accepted["phase"], "accepted");
    assert_eq!(accepted["correlation"]["turnId"], "turn");
    assert_eq!(
        accepted["correlation"]["acknowledgement"]["nativeRequestId"],
        "native"
    );
    let restarted = MessageReceipts::new(home.path().to_owned());
    let replayed = replay(replayed(&restarted, "message", &request).await?)?;
    assert_eq!(replayed["turnId"], "turn");
    assert_eq!(replayed["receipt"], *accepted);
    Ok(())
}

#[tokio::test]
async fn native_ack_before_local_settlement_wins_and_is_scoped_to_one_agent() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"continue"});
    for (agent, phase, ack) in [
        (
            "a",
            "accepted",
            PromptAck::Accepted(json!({"nativeRequestId":"r"})),
        ),
        ("b", "rejected", PromptAck::Rejected("refused".into())),
        (
            "c",
            "not_delivered",
            PromptAck::NotDelivered("not written".into()),
        ),
        (
            "d",
            "outcome_unknown",
            PromptAck::Unknown("lost reply".into()),
        ),
    ] {
        let Admission::Run(owner) = receipts.admit(agent, "same", &request).await? else {
            panic!("message IDs are scoped to the agent");
        };
        let gate = DispatchGate::new(agent, vec!["same".into()], true);
        receipts.begin(&gate).await?;
        gate.invoke();
        gate.correlate(json!({"turnId":agent,"delivery":"start"}));
        gate.acknowledge_later(Box::pin(async move { ack }));
        let mut updates = receipts.subscribe_events();
        let result = json!({"disposition":"turn_started","turnId":agent});
        receipts.checkpoint(&gate, result.clone()).await;
        let pending = tokio::time::timeout(Duration::from_secs(1), updates.recv()).await??;
        assert_eq!(pending["payload"]["receipt"]["phase"], "submitted");
        let update = tokio::time::timeout(Duration::from_secs(1), updates.recv()).await??;
        let terminal = &update["payload"]["receipt"];
        assert_eq!(terminal["phase"], phase);
        assert_eq!(terminal["correlation"]["turnId"], agent);
        if phase == "accepted" {
            // No final settlement: the daemon died as soon as the ACK landed.
            assert_eq!(
                terminal["correlation"]["acknowledgement"]["nativeRequestId"],
                "r"
            );
        } else {
            let error = receipts
                .settle_dispatch(&gate, &Ok(result))
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<SendReceiptError>().unwrap().receipt,
                *terminal
            );
        }
        drop(gate);
        drop(owner);
        let restarted = MessageReceipts::new(home.path().to_owned());
        assert_eq!(restarted.get(agent, "same").await?, *terminal);
        let conflict = restarted
            .admit(agent, "same", &json!({"prompt":"other"}))
            .await
            .err()
            .unwrap();
        assert_eq!(conflict.to_string(), KEY_CONFLICT);
        match restarted.admit(agent, "same", &request).await? {
            Admission::Run(_owner) if phase == "not_delivered" => {
                let retry = restarted.get(agent, "same").await?;
                assert!(retry["result"].is_null() && retry["correlation"].is_null());
            }
            Admission::Replay(receipt) if phase != "not_delivered" => {
                assert_eq!(receipt, *terminal)
            }
            _ => panic!("incorrect retry policy for {phase}"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn external_receipt_observer_preserves_live_owner_and_sees_late_ack() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"continue"});
    let owner = owned(&receipts, "resume", &request).await?;
    assert!(receipts.begin_dispatch("agent", "resume").await?);
    let before = receipts.get("agent", "resume").await?;
    let observed = MessageReceipts::observe_persisted(home.path(), "agent", "resume").await?;
    assert_eq!(observed["phase"], "dispatching");
    assert_eq!(observed["revision"], before["revision"]);
    assert_eq!(receipts.get("agent", "resume").await?, before);
    receipts
        .settle(
            "agent",
            "resume",
            Settlement::Accepted {
                result: Some(json!({"disposition":"steered"})),
                correlation: json!({"nativeMessageId":"native-resume"}),
            },
        )
        .await?;
    drop(owner);
    let accepted = MessageReceipts::observe_persisted(home.path(), "agent", "resume").await?;
    assert_eq!(accepted["phase"], "accepted");
    assert_eq!(accepted["correlation"]["nativeMessageId"], "native-resume");
    assert_eq!(
        replayed(&receipts, "resume", &request).await?["phase"],
        "accepted"
    );
    assert_eq!(
        MessageReceipts::observe_persisted(home.path(), "agent", "absent").await?["phase"],
        "missing"
    );
    Ok(())
}

#[tokio::test]
async fn completed_and_rejected_sends_replay_without_dispatch() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"hello","activeTurnBehavior":"interrupt"});
    let owner = owned(&receipts, "message", &request).await?;
    assert!(receipts.begin_dispatch("agent", "message").await?);
    let result = json!({"disposition":"turn_started","turnId":"turn-1"});
    receipts
        .settle(
            "agent",
            "message",
            Settlement::Submitted {
                result: result.clone(),
                correlation: json!({"turnId":"turn-1"}),
                ack_pending: false,
            },
        )
        .await?;
    drop(owner);
    let restarted = MessageReceipts::new(home.path().to_owned());
    let receipt = replayed(&restarted, "message", &request).await?;
    assert_eq!(receipt["phase"], "submitted");
    assert_eq!(receipt["correlation"]["acknowledgementPending"], false);
    assert!(restarted.begin_dispatch("agent", "message").await.is_err());
    let late_failure = restarted
        .settle(
            "agent",
            "message",
            Settlement::NotDelivered("obsolete owner".into()),
        )
        .await?;
    assert_eq!(late_failure, receipt);
    let replay_result = replay(receipt)?;
    assert_eq!(replay_result["turnId"], "turn-1");
    assert_eq!(replay_result["deduplicated"], true);
    let conflict = restarted
        .admit("agent", "message", &json!({"prompt":"changed"}))
        .await
        .err()
        .unwrap();
    assert_eq!(conflict.to_string(), "agent_request_key_conflict");
    assert_eq!(
        conflict.downcast_ref::<SendReceiptError>().unwrap().receipt["phase"],
        "submitted"
    );

    let owner = owned(&receipts, "rejected", &request).await?;
    assert!(receipts.begin_dispatch("agent", "rejected").await?);
    let refused = PromptDeliveryError::rejected("Provider did not accept steering");
    receipts
        .settle("agent", "rejected", Settlement::failure(&refused, true))
        .await?;
    drop(owner);
    let receipt = replayed(&restarted, "rejected", &request).await?;
    assert_eq!(receipt["phase"], "rejected");
    assert_eq!(receipt["mayHaveExecuted"], false);
    assert_eq!(receipt["canRetry"], false);
    assert_eq!(
        replay(receipt).unwrap_err().to_string(),
        "Provider did not accept steering"
    );
    Ok(())
}

#[tokio::test]
async fn live_duplicate_waits_while_queries_and_dismissal_do_not() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"hello"});
    let owner = owned(&receipts, "message", &request).await?;
    let Admission::Wait(mut settled) = receipts.admit("agent", "message", &request).await? else {
        panic!("a live duplicate must join its owner");
    };
    // The owner holds no receipt lock while it prepares or dispatches.
    let receipt =
        tokio::time::timeout(Duration::from_secs(1), receipts.get("agent", "message")).await??;
    assert_eq!(receipt["phase"], "preparing");
    assert_eq!(receipt["mayHaveExecuted"], false);
    assert!(receipts.begin_dispatch("agent", "message").await?);
    let dismissed =
        tokio::time::timeout(Duration::from_secs(1), receipts.dismiss("agent", "message"))
            .await??;
    assert_eq!(dismissed["phase"], "dispatching");
    assert_eq!(dismissed["dismissed"], true);
    assert_eq!(dismissed["mayHaveExecuted"], true);
    receipts
        .settle(
            "agent",
            "message",
            Settlement::Accepted {
                result: Some(json!({"disposition":"steered"})),
                correlation: json!({}),
            },
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(1), settled.wait_for(|done| *done)).await??;
    drop(owner);
    let receipt = replayed(&receipts, "message", &request).await?;
    assert_eq!(receipt["phase"], "accepted");
    assert_eq!(receipt["dismissed"], true);
    assert_eq!(replay(receipt).unwrap_err().to_string(), DISMISSED);
    Ok(())
}

#[tokio::test]
async fn dismissal_is_sticky_through_late_acknowledgement_and_unknown_ids() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"hello"});
    // Before the boundary, dismissal proves the prompt never dispatches.
    let owner = owned(&receipts, "early", &request).await?;
    receipts.dismiss("agent", "early").await?;
    let gate = DispatchGate::new("agent", vec!["early".to_owned()], true);
    let error = receipts.begin(&gate).await.unwrap_err();
    receipts
        .settle(
            "agent",
            "early",
            Settlement::failure(&error, gate.invoked()),
        )
        .await?;
    drop(owner);
    let early = receipts.get("agent", "early").await?;
    assert_eq!(early["phase"], "not_delivered");
    assert_eq!(early["error"], DISMISSED);
    assert_eq!(early["mayHaveExecuted"], false);
    assert_eq!(early["canRetry"], false);
    assert_eq!(
        replay(replayed(&receipts, "early", &request).await?)
            .unwrap_err()
            .to_string(),
        DISMISSED
    );

    // After submission, a late native ACK improves evidence but cannot revive it.
    let owner = owned(&receipts, "late", &request).await?;
    assert!(receipts.begin_dispatch("agent", "late").await?);
    receipts
        .settle(
            "agent",
            "late",
            Settlement::Submitted {
                result: json!({"disposition":"turn_started","turnId":"t"}),
                correlation: json!({"turnId":"t"}),
                ack_pending: true,
            },
        )
        .await?;
    let follower = receipts.claim("agent", "late")?;
    drop(owner);
    let pending = receipts.dismiss("agent", "late").await?;
    assert_eq!(pending["phase"], "submitted");
    assert_eq!(pending["correlation"]["acknowledgementPending"], true);
    receipts
        .settle(
            "agent",
            "late",
            crate::providers::api::PromptAck::Accepted(json!({"nativeRequestId":"req_7"})).into(),
        )
        .await?;
    drop(follower);
    let late = replayed(&receipts, "late", &request).await?;
    assert_eq!(late["phase"], "accepted");
    assert_eq!(late["dismissed"], true);
    assert_eq!(
        late["correlation"]["acknowledgement"]["nativeRequestId"],
        "req_7"
    );
    assert_eq!(replay(late).unwrap_err().to_string(), DISMISSED);

    // A request the host never saw can be tombstoned before a retry arrives.
    let tombstone = receipts.dismiss("agent", "never-seen").await?;
    assert_eq!(tombstone["phase"], "missing");
    assert_eq!(tombstone["dismissed"], true);
    assert_eq!(tombstone["revision"], 1);
    assert_eq!(
        replay(replayed(&receipts, "never-seen", &request).await?)
            .unwrap_err()
            .to_string(),
        DISMISSED
    );
    // The same request under a new message ID is a distinct, valid send.
    owned(&receipts, "new-id", &request).await?;
    Ok(())
}

#[tokio::test]
async fn orphaned_phases_reconcile_conservatively_after_restart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"hello"});
    let preparing = owned(&receipts, "preparing", &request).await?;
    let dispatching = owned(&receipts, "dispatching", &request).await?;
    let gate = DispatchGate::new("agent", vec!["dispatching".into()], true);
    receipts.begin(&gate).await?;
    gate.invoke();
    let acknowledging = owned(&receipts, "acknowledging", &request).await?;
    assert!(receipts.begin_dispatch("agent", "acknowledging").await?);
    receipts
        .settle(
            "agent",
            "acknowledging",
            Settlement::Submitted {
                result: json!({"disposition":"turn_started"}),
                correlation: json!({}),
                ack_pending: true,
            },
        )
        .await?;
    drop((preparing, dispatching, gate, acknowledging, receipts));
    let restarted = MessageReceipts::new(home.path().to_owned());
    let preparing = restarted.get("agent", "preparing").await?;
    assert_eq!(preparing["phase"], "not_delivered");
    assert_eq!(preparing["canRetry"], true);
    owned(&restarted, "preparing", &request).await?;
    for id in ["dispatching", "acknowledging"] {
        let unknown = restarted.get("agent", id).await?;
        assert_eq!(unknown["phase"], "outcome_unknown", "{id}");
        assert_eq!(unknown["mayHaveExecuted"], true, "{id}");
        assert_eq!(unknown["canRetry"], false, "{id}");
        assert_eq!(
            replay(replayed(&restarted, id, &request).await?)
                .unwrap_err()
                .to_string(),
            OUTCOME_UNKNOWN
        );
    }
    Ok(())
}

#[tokio::test]
async fn restart_refuses_to_replay_or_rewrite_a_misfiled_receipt() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"same text","activeTurnBehavior":"steer"});
    let owner = owned(&receipts, "one", &request).await?;
    assert!(receipts.begin_dispatch("agent", "one").await?);
    receipts
        .settle(
            "agent",
            "one",
            Settlement::Accepted {
                result: Some(json!({"disposition":"steered"})),
                correlation: json!({"turnId":"turn"}),
            },
        )
        .await?;
    drop(owner);
    let directory = home.path().join("agent-requests");
    let source = directory.join(format!("{}.json", send_key("one")?));
    let other = directory.join(format!("{}.json", send_key("two")?));
    let bytes = tokio::fs::read(source).await?;
    tokio::fs::write(&other, &bytes).await?;
    let restarted = MessageReceipts::new(home.path().to_owned());
    assert!(restarted.get("agent", "two").await.is_err());
    assert!(restarted.admit("agent", "two", &request).await.is_err());
    assert!(restarted.dismiss("agent", "two").await.is_err());
    assert_eq!(tokio::fs::read(other).await?, bytes);
    assert_eq!(
        replayed(&restarted, "one", &request).await?["phase"],
        "accepted"
    );
    Ok(())
}

#[tokio::test]
async fn malformed_send_receipts_never_authorize_a_retry_or_get_rewritten() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = MessageReceipts::new(home.path().to_owned());
    let request = json!({"prompt":"hello"});
    let owner = owned(&receipts, "damaged", &request).await?;
    assert!(receipts.begin_dispatch("agent", "damaged").await?);
    drop(owner);
    let path = home
        .path()
        .join("agent-requests")
        .join(format!("{}.json", send_key("damaged")?));
    let valid: Value = serde_json::from_slice(&tokio::fs::read(&path).await?)?;
    for patch in [
        json!({"version":99}),
        json!({"phase":"pending"}),
        json!({"phase":"not_delivered","error":null}),
        json!({"fingerprint":null}),
        json!({"fingerprint":"truncated"}),
        json!({"revision":0}),
        json!({"ackPending":true}),
        json!({"phase":"submitted","ackPending":null}),
        json!({"result":"success"}),
        json!({"phase":"accepted","error":"native rejection"}),
        json!({"phase":"accepted","result":{"messageId":"other"}}),
        json!({"phase":"submitted","result":{"turnId":"a"},"correlation":{"turnId":"b"}}),
        json!({"correlation":[]}),
    ] {
        let mut malformed = valid.clone();
        malformed
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let bytes = serde_json::to_vec(&malformed)?;
        tokio::fs::write(&path, &bytes).await?;
        let restarted = MessageReceipts::new(home.path().to_owned());
        assert!(restarted.get("agent", "damaged").await.is_err(), "{patch}");
        assert!(restarted.admit("agent", "damaged", &request).await.is_err());
        assert!(restarted.dismiss("agent", "damaged").await.is_err());
        assert!(
            MessageReceipts::observe_persisted(home.path(), "agent", "damaged")
                .await
                .is_err()
        );
        assert_eq!(tokio::fs::read(&path).await?, bytes);
    }
    Ok(())
}

#[tokio::test]
async fn stored_receipts_replay_and_versionless_records_are_errors() -> Result<()> {
    let home = tempfile::tempdir()?;
    let directory = home.path().join("agent-requests");
    tokio::fs::create_dir_all(&directory).await?;
    let request = json!({"prompt":"hello"});
    let fingerprint = digest(&request)?;
    for (id, phase, dismissed) in [
        ("submitted", "submitted", false),
        ("dismissed", "outcome_unknown", true),
    ] {
        tokio::fs::write(
            directory.join(format!("{}.json", send_key(id)?)),
            serde_json::to_vec(&json!({
                "version":2,"fingerprint":fingerprint,"agentId":"agent","messageId":id,
                "phase":phase,"revision":2,"dismissed":dismissed,
                "result":null,"error":null,"updatedAt":null,"correlation":null,"ackPending":false
            }))?,
        )
        .await?;
    }
    let receipts = MessageReceipts::new(home.path().to_owned());
    let submitted = replay(replayed(&receipts, "submitted", &request).await?)?;
    assert_eq!(submitted["deduplicated"], true);
    assert_eq!(submitted["receipt"]["revision"], 2);
    assert_eq!(
        replay(replayed(&receipts, "dismissed", &request).await?)
            .unwrap_err()
            .to_string(),
        DISMISSED
    );

    let versionless = directory.join(format!("{}.json", send_key("versionless")?));
    let bytes = serde_json::to_vec(
        &json!({"fingerprint":fingerprint,"agentId":"agent","state":"completed"}),
    )?;
    tokio::fs::write(&versionless, &bytes).await?;
    assert!(receipts.get("agent", "versionless").await.is_err());
    assert_eq!(tokio::fs::read(&versionless).await?, bytes);
    Ok(())
}
#[tokio::test]
async fn duplicate_joins_and_conflict_is_rejected_before_runner_finishes() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = CreationReceipts::new(home.path().to_owned());
    let hooks = Hooks::default();
    let input = input("workspace");
    let mut runner = run(&receipts, &input, &hooks).await?;
    runner.begin_stage("workspace").await?;
    runner
        .workspace_ready(json!({"id":"wks_0123456789abcdef"}), None)
        .await?;
    let CreationAdmission::Running(mut duplicate) = receipts.begin(&input, &hooks).await? else {
        panic!("duplicate must join");
    };
    assert_eq!(
        duplicate.snapshot.as_ref().unwrap()["phase"],
        "workspace_ready"
    );
    let mut conflict = input.clone();
    conflict.request["prompt"] = json!("different");
    assert_eq!(
        receipts
            .begin(&conflict, &hooks)
            .await
            .err()
            .unwrap()
            .to_string(),
        "workspace_request_key_conflict"
    );
    runner.begin_stage("agent").await?;
    runner.agent_ready(json!({"id":"agent"}), true).await?;
    runner.prompt_started(json!({"id":"agent"})).await?;
    runner.complete(None).await?;
    assert_eq!(duplicate.completion().await?["phase"], "completed");
    drop(runner);
    let CreationAdmission::Replay(replayed) = CreationReceipts::new(home.path().to_owned())
        .begin(&input, &hooks)
        .await?
    else {
        panic!("must replay");
    };
    assert_eq!(replayed["phase"], "completed");
    assert_eq!(hooks.validations.load(Ordering::SeqCst), 1);
    Ok(())
}
#[tokio::test]
async fn unrelated_creation_and_recovery_do_not_queue_behind_a_pending_claim() -> Result<()> {
    use tokio::sync::Notify;

    #[derive(Default)]
    struct PendingClaim {
        entered: Notify,
        release: Notify,
    }
    #[async_trait]
    impl CreationHooks for PendingClaim {
        async fn exists(&self, _: &str, id: &str) -> Result<bool> {
            if id == "blocked" {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(false)
        }
        async fn validate_completed(&self, _: &Value) -> Result<()> {
            bail!("No completed creations expected");
        }
    }

    let home = tempfile::tempdir()?;
    let store = CreationReceipts::new(home.path().to_owned());
    let hooks = PendingClaim::default();
    let mut blocked = input("agent");
    blocked.key = "blocked".into();
    blocked.agent_id = Some("blocked".into());
    let pending = store.begin(&blocked, &hooks);
    tokio::pin!(pending);
    tokio::select! {
        _ = hooks.entered.notified() => {}
        _ = &mut pending => bail!("First claim completed before release"),
    }

    let independent = input("workspace");
    tokio::time::timeout(Duration::from_secs(2), async {
        let CreationAdmission::Run(mut guard) = store.begin(&independent, &hooks).await? else {
            bail!("Unrelated creation did not run");
        };
        guard.begin_stage("workspace").await?;
        let observer = store
            .subscribe("workspace", &independent.key, &hooks)
            .await?;
        assert_eq!(observer.snapshot.as_ref(), Some(guard.snapshot()));
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    hooks.release.notify_one();
    let CreationAdmission::Run(runner) = pending.await? else {
        bail!("First claim lost ownership");
    };
    let mut competing = blocked.clone();
    competing.key = "contender".into();
    let error = store.begin(&competing, &hooks).await.err().unwrap();
    assert_eq!(error.to_string(), "agent_id_conflict");
    assert_eq!(runner.snapshot()["agentId"], "blocked");
    Ok(())
}

#[tokio::test]
async fn claims_reject_different_intents_and_survive_restart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = CreationReceipts::new(home.path().to_owned());
    let hooks = Hooks::default();
    let first = input("workspace");
    let runner = run(&receipts, &first, &hooks).await?;
    let mut other = first.clone();
    other.key = "other".to_owned();
    assert_eq!(
        receipts
            .begin(&other, &hooks)
            .await
            .err()
            .unwrap()
            .to_string(),
        "workspace_id_conflict"
    );
    drop(runner);
    let mut restarted = run(
        &CreationReceipts::new(home.path().to_owned()),
        &first,
        &hooks,
    )
    .await?;
    assert_eq!(
        restarted.snapshot()["workspaceId"],
        first.workspace_id.unwrap()
    );
    restarted.complete(None).await?;
    Ok(())
}
#[tokio::test]
async fn retryable_agent_failure_preserves_workspace_and_generated_ids() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = CreationReceipts::new(home.path().to_owned());
    let hooks = Hooks::default();
    let mut input = input("workspace");
    input.agent_id = None;
    input.workspace_id = None;
    let mut runner = run(&receipts, &input, &hooks).await?;
    let agent_id = runner.snapshot()["agentId"].clone();
    let workspace_id = runner.snapshot()["workspaceId"].clone();
    assert_eq!(workspace_id.as_str().unwrap().len(), 20);
    runner.begin_stage("workspace").await?;
    runner
        .workspace_ready(json!({"id":workspace_id}), None)
        .await?;
    runner.begin_stage("agent").await?;
    runner.fail("provider unavailable", None, &hooks).await?;
    assert_eq!(runner.snapshot()["outcomeUnknown"], false);
    drop(runner);
    let retry = run(
        &CreationReceipts::new(home.path().to_owned()),
        &input,
        &hooks,
    )
    .await?;
    assert_eq!(retry.snapshot()["phase"], "workspace_ready");
    assert_eq!(retry.snapshot()["agentId"], agent_id);
    assert_eq!(retry.snapshot()["workspaceId"], workspace_id);
    assert!(retry.snapshot().get("failedStage").is_none());
    assert!(retry.snapshot().get("outcomeUnknown").is_none());
    Ok(())
}
#[tokio::test]
async fn interrupted_prompt_and_partial_workspace_remain_unknown() -> Result<()> {
    for stage in ["workspace", "prompt"] {
        let home = tempfile::tempdir()?;
        let receipts = CreationReceipts::new(home.path().to_owned());
        let hooks = Hooks::default();
        let input = input("workspace");
        let mut runner = run(&receipts, &input, &hooks).await?;
        runner.begin_stage(stage).await?;
        drop(runner);
        let recovered = CreationReceipts::new(home.path().to_owned());
        let subscription = recovered.subscribe(&input.kind, &input.key, &hooks).await?;
        let snapshot = subscription.snapshot.unwrap();
        assert_eq!(snapshot["phase"], "failed");
        assert_eq!(snapshot["failedStage"], stage);
        assert_eq!(snapshot["outcomeUnknown"], true);
        let CreationAdmission::Replay(replayed) = recovered.begin(&input, &hooks).await? else {
            panic!("ambiguous work must not run");
        };
        assert_eq!(replayed, snapshot);
    }
    Ok(())
}
#[tokio::test]
async fn ready_agent_without_prompt_can_complete_after_restart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = CreationReceipts::new(home.path().to_owned());
    let hooks = Hooks::default();
    let mut input = input("agent");
    input.has_prompt = false;
    let mut runner = run(&receipts, &input, &hooks).await?;
    runner.begin_stage("agent").await?;
    runner.agent_ready(json!({"id":"agent"}), false).await?;
    drop(runner);
    let mut recovered = run(
        &CreationReceipts::new(home.path().to_owned()),
        &input,
        &hooks,
    )
    .await?;
    assert_eq!(recovered.snapshot()["agent"]["id"], "agent");
    recovered.complete(None).await?;
    hooks.reject_completed.store(true, Ordering::SeqCst);
    drop(recovered);
    assert_eq!(
        receipts
            .begin(&input, &hooks)
            .await
            .err()
            .unwrap()
            .to_string(),
        "Previously created agent no longer exists"
    );
    assert!(
        receipts
            .subscribe(&input.kind, &input.key, &hooks)
            .await
            .is_err()
    );
    Ok(())
}
#[tokio::test]
async fn corrupt_receipts_are_errors_not_missing_receipts() -> Result<()> {
    let home = tempfile::tempdir()?;
    let input = input("agent");
    let path = home
        .path()
        .join("creations")
        .join(format!("{}.json", identity_for(&input.kind, &input.key)?));
    atomic_json(&path, &json!({"snapshot":{}})).await?;
    assert!(
        CreationReceipts::new(home.path().to_owned())
            .begin(&input, &Hooks::default())
            .await
            .is_err()
    );
    Ok(())
}
#[cfg(unix)]
#[tokio::test]
async fn receipts_and_claims_are_private() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir()?;
    let receipts = CreationReceipts::new(home.path().to_owned());
    let input = input("workspace");
    let _runner = run(&receipts, &input, &Hooks::default()).await?;
    let mut entries = tokio::fs::read_dir(home.path().join("creations")).await?;
    while let Some(entry) = entries.next_entry().await? {
        assert_eq!(entry.metadata().await?.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}

#[tokio::test]
async fn failed_milestone_commit_does_not_publish_or_mutate_snapshot() -> Result<()> {
    let home = tempfile::tempdir()?;
    let receipts = CreationReceipts::new(home.path().to_owned());
    let input = input("agent");
    let mut runner = run(&receipts, &input, &Hooks::default()).await?;
    let mut events = receipts.subscribe_events();
    let before = runner.snapshot().clone();
    let receipt_path = home
        .path()
        .join("creations")
        .join(format!("{}.json", identity_for(&input.kind, &input.key)?));
    tokio::fs::remove_file(&receipt_path).await?;
    tokio::fs::create_dir(&receipt_path).await?;
    assert!(
        runner
            .agent_ready(json!({"id":"agent"}), false)
            .await
            .is_err()
    );
    assert_eq!(runner.snapshot(), &before);
    assert!(matches!(
        events.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    Ok(())
}
