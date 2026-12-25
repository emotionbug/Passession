use super::receipts::{
    Admission, DispatchGate, OUTCOME_UNKNOWN, QueuedAdmission, SendReceiptError, replay,
};
use super::*;
use crate::providers::api::PromptDeliveryError;

mod interruption;
pub(super) use interruption::ManagedWork;
use interruption::{Descendants, ManagedStop, stop_turn};

impl AgentManager {
    pub async fn send(&self, actor: &Value, id: &str, mut input: Value) -> Result<Value> {
        self.authorize(actor, id).await?;
        let _resident = self.keep_runtime(id).await;
        if actor["kind"] != "agent" && text(&input, "sourceAgentId").is_none() {
            return self.send_immediate(actor, id, input).await;
        }
        let caller = if actor["kind"] == "agent" {
            required(actor, "agentId")?
        } else {
            required(&input, "sourceAgentId")?
        }
        .to_owned();
        let caller_snapshot =
            if actor["kind"] == "agent" || input.get("sourceAgentServerId").is_none() {
                self.agent_snapshot(&caller).await?
            } else {
                None
            };
        // Capture advisory status before admission. Once accepted, the queued
        // response must not wait on recipient delivery or its runtime locks.
        let recipient = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Agent '{id}' not found"))?;
        let status = recipient["status"].clone();
        let delegated = actor["kind"] == "agent"
            && recipient["labels"]["paseo.parent-agent-id"] == caller
            && (recipient["labels"]["paseo.parent-server-id"].is_null()
                || recipient["labels"]["paseo.parent-server-id"]
                    == self.app()?.transport.identity()["serverId"]);
        let delegation = if delegated {
            Some(self.notifications.delegation_id(&caller).await)
        } else {
            None
        };
        let prompt = build_prompt(&input)?;
        self.retain_prompt_uploads(id, &prompt).await?;
        let message_id = text(&input, "messageId")
            .or_else(|| text(&input, "clientMessageId"))
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut source = json!({"kind":"agent-message","agentId":caller});
        if actor["kind"] != "agent"
            && let Some(server) = input.get("sourceAgentServerId")
        {
            source["serverId"] = server.clone();
        }
        if let Some(title) = caller_snapshot
            .as_ref()
            .and_then(|s| s.get("title"))
            .filter(|v| !v.is_null())
        {
            source["title"] = title.clone();
        }
        input["prompt"] = prompt.clone();
        input["source"] = source.clone();
        input["messageId"] = json!(message_id);
        if input.get("activeTurnBehavior").is_none() {
            input["activeTurnBehavior"] = json!("steer");
        }
        // A retry after Stop must match its original receipt. The local fence
        // rotates on interruption and belongs to delivery, not request identity.
        let request = receipt_request(&input, &prompt, Some(&source));
        if let Some(delegation) = delegation {
            input["delegatingAgentId"] = json!(caller);
            input["delegationId"] = Value::String(delegation);
        }
        let notification =
            (actor["kind"] == "agent" && input["notifyOnFinish"] != false).then(|| {
                json!({
                    "callerAgentId":caller, "childAgentId":id,
                    "requireParentOwnership":delegated, "delegationId":input["delegationId"],
                })
            });
        let mut queue = input.clone();
        queue["recipientId"] = json!(id);
        queue["clearPendingPermissions"] = json!(true);
        queue["receipted"] = json!(true);
        let app = self.app.clone();
        let recipient = id.to_owned();
        let output_id = message_id.clone();
        let (admitted, admission) = oneshot::channel();
        tokio::spawn(async move {
            let id = recipient;
            let mut registration = None;
            let result = async {
                let state = app
                    .upgrade()
                    .ok_or_else(|| anyhow!("Agent manager is shutting down"))?;
                let manager = state.agents.clone();
                drop(state);
                let admission = manager
                    .receipts()?
                    .enqueue(
                        &id,
                        &message_id,
                        &request,
                        || manager.message_delivery.try_reserve(),
                        |permit| async {
                            let _work = manager.update_admission.enter()?;
                            // Only the receipt owner may install a watch. A retry
                            // must not resurrect a withdrawn finish notification.
                            if let Some(notification) = notification {
                                registration =
                                    Some(manager.notifications.register(notification, true).await?);
                            }
                            manager
                                .message_delivery
                                .enqueue_reserved(queue, permit)
                                .await
                        },
                    )
                    .await?;
                Ok::<_, anyhow::Error>((manager, admission))
            }
            .await;
            let result = match result {
                Ok((manager, admission)) => {
                    // Persistence and enqueue are complete. No dispatch, notification
                    // cleanup or recipient state read may delay this acknowledgement.
                    match admission {
                        QueuedAdmission::Owner(guard, receipt) => {
                            let _ = admitted.send(Ok(()));
                            let result = receipt.dispatched(CancellationToken::new()).await;
                            // Dispatch settles its receipts; this reconciles only what an
                            // early queue or dispatch failure left in flight.
                            if let Err(error) =
                                manager.receipts()?.finish(guard, &id, &message_id).await
                            {
                                tracing::error!(agent_id=%id,%error,"Queued message receipt completion failed");
                            }
                            result.map(|_| ())
                        }
                        QueuedAdmission::Duplicate(_receipt) => {
                            let _ = admitted.send(Ok(()));
                            Ok(())
                        }
                        QueuedAdmission::Replay(receipt) => {
                            let phase = receipt["phase"].as_str().unwrap_or("");
                            if receipt["dismissed"] != true
                                && matches!(
                                    phase,
                                    "submitted"
                                        | "accepted"
                                        | "preparing"
                                        | "queued"
                                        | "dispatching"
                                )
                            {
                                let _ = admitted.send(Ok(()));
                                Ok(())
                            } else {
                                let error = replay(receipt)
                                    .err()
                                    .unwrap_or_else(|| anyhow!(OUTCOME_UNKNOWN));
                                let message = error.to_string();
                                let _ = admitted.send(Err(error));
                                Err(anyhow!(message))
                            }
                        }
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let _ = admitted.send(Err(error));
                    Err(anyhow!(message))
                }
            };
            if let Some(registration) = registration {
                let resolved = if result.is_ok() {
                    registration.accept().await
                } else {
                    registration.reject().await
                };
                if let Err(error) = resolved {
                    tracing::error!(agent_id=%id,%error,"Queued message notification decision failed");
                }
            }
            if let Err(error) = result {
                tracing::error!(agent_id=%id,%error,"Queued agent message dispatch failed");
            }
            Ok::<_, anyhow::Error>(())
        });
        admission.await.map_err(|_| {
            anyhow!("agent_request_outcome_unknown: Agent message admission closed")
        })??;
        // Admission already succeeded; a failed read only omits the receipt.
        let receipt = match self.receipts() {
            Ok(receipts) => receipts.get(id, &output_id).await.unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        Ok(
            json!({"deliveryStatus":"queued","status":status,"messageId":output_id,"receipt":receipt}),
        )
    }
    pub async fn send_immediate(&self, actor: &Value, id: &str, input: Value) -> Result<Value> {
        let manager = self.app()?.agents.clone();
        // Serialize direct input before asynchronous receipt preparation and
        // task scheduling can reverse consecutive interjections.
        let order = self.prompt_order.lock(id).await;
        let actor = actor.clone();
        let id = id.to_owned();
        // Keep native admission owned after the requesting connection disappears.
        tokio::spawn(async move {
            let _order = order;
            manager.send_immediate_gated(&actor, &id, input).await
        })
        .await
        .context("Agent send operation terminated")?
    }

    async fn retain_prompt_uploads(&self, id: &str, prompt: &Value) -> Result<()> {
        let app = self.app()?;
        let uploads = app.files.upload_references(prompt);
        if uploads.is_empty() {
            return Ok(());
        }
        // Deletion owns the same lane and closes the provider before reclamation.
        // Bind before notifications or adapters turn attachments into native text.
        let lane = self.lane(id).await;
        let _lane = lane.lock().await;
        if !self.upload_owner_exists(id).await? {
            bail!("Agent '{id}' not found");
        }
        app.files.retain_uploads(id, uploads).await
    }

    async fn send_immediate_gated(
        &self,
        actor: &Value,
        id: &str,
        mut input: Value,
    ) -> Result<Value> {
        self.authorize(actor, id).await?;
        let _resident = self.keep_runtime(id).await;
        let prompt = build_prompt(&input)?;
        self.retain_prompt_uploads(id, &prompt).await?;
        let source = if actor["kind"] == "agent" {
            let caller = required(actor, "agentId")?;
            let snapshot = self.agent_snapshot(caller).await?;
            let mut source = json!({"kind":"agent-message","agentId":caller});
            if let Some(title) = snapshot
                .as_ref()
                .and_then(|v| v.get("title"))
                .filter(|v| v.is_string())
            {
                source["title"] = title.clone();
            }
            Some(source)
        } else if actor["kind"] == "system" {
            input.get("source").cloned()
        } else {
            None
        };
        let operator = actor["kind"] == "owner"
            && input.get("source").is_none()
            && text(&input, "sourceAgentId").is_none();
        let message_id = text(&input, "messageId")
            .or_else(|| text(&input, "clientMessageId"))
            .map(str::to_owned);
        let snapshot = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Agent '{id}' not found"))?;
        // Normalize before hashing the receipt: a retry with an explicit
        // interrupt must not replay an ordinary non-destructive OMP send.
        if operator
            && input.get("activeTurnBehavior").is_none()
            && self
                .app()?
                .providers
                .entry(required(&snapshot, "provider")?)
                .is_ok_and(|entry| entry.spec.family == "omp")
        {
            input["activeTurnBehavior"] = json!("steer");
        }
        let request = receipt_request(&input, &prompt, source.as_ref());
        let mut run_input = input;
        let (prompt, client_id) =
            notifications::prepare_agent_message(prompt, source.as_ref(), message_id.as_deref())?;
        run_input["prompt"] = prompt;
        run_input["directMemoryOwner"] = Value::Bool(actor["directMemoryOwner"] == true);
        if let Some(client_id) = client_id {
            run_input["clientMessageId"] = json!(client_id);
        }
        if let Some(message_id) = message_id
            .as_deref()
            .filter(|_| snapshot["internal"] != true)
        {
            let receipts = self.receipts()?;
            let owner = loop {
                match receipts.admit(id, message_id, &request).await? {
                    Admission::Run(owner) => break owner,
                    Admission::Replay(receipt) => return replay(receipt),
                    Admission::Wait(mut settled) => {
                        // The live owner settles or ends; either way admit again.
                        let _ = settled.wait_for(|done| *done).await;
                    }
                }
            };
            let gate = DispatchGate::new(id, vec![message_id.to_owned()], true);
            let result = async {
                let cell = self.prepare_send(id, &run_input).await?;
                self.dispatch_prompt_gated(id, &cell, &run_input, operator, Some(&gate))
                    .await
            }
            .await;
            let receipt = receipts.settle_dispatch(&gate, &result).await;
            drop(owner);
            let receipt = receipt?;
            return match result {
                Ok(mut value) => {
                    value["receipt"] = receipt;
                    Ok(value)
                }
                Err(error) => {
                    let message = error.to_string();
                    Err(error.context(SendReceiptError { message, receipt }))
                }
            };
        }
        let cell = self.prepare_send(id, &run_input).await?;
        self.dispatch_prompt_gated(id, &cell, &run_input, operator, None)
            .await
    }
    pub(super) async fn prepare_send(&self, id: &str, input: &Value) -> Result<Arc<AgentCell>> {
        let snapshot = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Agent '{id}' not found"))?;
        validate_send_identity(&snapshot, input)?;
        if snapshot["archivedAt"].is_string() {
            self.unarchive(id, &json!({})).await?;
        }
        let cell = self.ensure_loaded(id).await?;
        let needs_title = {
            let data = cell.data.lock().await;
            data.snapshot["title"].is_null()
                && data.snapshot["lastUserMessageAt"].is_null()
                && !data
                    .session
                    .as_ref()
                    .is_some_and(|session| session.is_side_question_command(&input["prompt"]))
        };
        if needs_title {
            let prompt = match notifications::single_agent_message_text(&input["prompt"]) {
                Some(prompt) => prompt,
                None => crate::providers::prompt::submitted_text(&input["prompt"])?,
            };
            if let Some(title) = creation::title(None, &prompt) {
                self.update_snapshot(&cell, |snapshot| {
                    snapshot["title"] = json!(title);
                    Ok(())
                })
                .await?;
            }
        }
        Ok(cell)
    }
    /// With a gate, durable receipt phases bracket the provider prompt APIs.
    async fn dispatch_prompt_gated(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        input: &Value,
        operator: bool,
        gate: Option<&DispatchGate>,
    ) -> Result<Value> {
        let dispatch = async |cell: &Arc<AgentCell>| {
            let mutation = cell.mutation.lock().await;
            let mut children = None;
            let result = self
                .dispatch_prompt_unlocked_gated(
                    id,
                    cell,
                    input,
                    operator.then_some(&mut children),
                    gate,
                )
                .await;
            drop(mutation);
            // Cancellation of a child cannot undo native prompt admission.
            // Report it separately so retrying a receipt never resends the prompt.
            if let Some(children) = children
                && let Err(error) = children.stop(self).await
            {
                tracing::error!(agent_id=id, %error, "Stopping delegated work failed");
                let provider = cell.data.lock().await.snapshot["provider"].clone();
                let event = json!({"type":"timeline","provider":provider,"item":{
                    "type":"notification","level":"warning",
                    "message":format!("Could not stop delegated work: {error:#}")
                }});
                if let Err(error) = cell.sink.emit(event).await {
                    tracing::error!(agent_id=id, %error, "Failed to report delegated work still running");
                }
            }
            result
        };
        let result = dispatch(cell).await;
        if result.as_ref().is_err_and(|error| {
            error
                .downcast_ref::<crate::plugins::StaleProviderSessionError>()
                .is_some()
        }) {
            self.reload(id, json!({}), false).await?;
            return dispatch(&self.cell(id).await?).await;
        }
        result
    }
    async fn dispatch_prompt_unlocked(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        input: &Value,
    ) -> Result<Value> {
        self.dispatch_prompt_unlocked_gated(id, cell, input, None, None)
            .await
    }
    pub(super) async fn dispatch_prompt_unlocked_gated(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        input: &Value,
        user_action: Option<&mut Option<Descendants>>,
        gate: Option<&DispatchGate>,
    ) -> Result<Value> {
        let operator = user_action.is_some();
        let work = self.update_admission.enter()?;
        let session = cell
            .data
            .lock()
            .await
            .session
            .clone()
            .ok_or_else(|| anyhow!("Agent has no managed session"))?;
        let prompt = &input["prompt"];
        // Agent messages retain their source envelope, so native slash parsers
        // see a message rather than a command. Other automated paths cannot send
        // bare provider commands either.
        if !operator {
            let is_slash = |text: &str| {
                text.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
                    .starts_with('/')
            };
            let slash = if let Some(text) = prompt.as_str() {
                is_slash(text)
            } else {
                is_slash(&crate::providers::prompt::text(prompt)?)
            };
            if slash {
                return Err(PromptDeliveryError::not_delivered(
                    "Provider slash commands require direct operator input",
                ));
            }
        }
        let mut options = input.get("runOptions").cloned().unwrap_or(json!({}));
        for key in ["clientMessageId", "outputSchema", "spokenInput"] {
            if let Some(value) = input.get(key) {
                options[key] = value.clone();
            }
        }
        let client_id = text(&options, "clientMessageId").map(str::to_owned);
        self.drain_events(cell).await?;
        let before = cell.data.lock().await.snapshot.clone();
        validate_send_identity(&before, input)?;
        // Locally assigned team workers keep an ordinary user prompt,
        // rather than a message envelope from a provider agent.
        let owner = if let Some(parent) = text(input, "delegatingAgentId") {
            Some(parent)
        } else if input["initialPrompt"] == true
            && input["delegationId"].is_string()
            && before["labels"]["paseo.parent-server-id"].is_null()
        {
            Some(required(&before["labels"], "paseo.parent-agent-id")?)
        } else {
            None
        };
        if let Some(owner) = owner {
            let local = self.app()?.transport.identity();
            if interruption::parent(&before, text(&local, "serverId")) != Some(owner)
                || !self
                    .notifications
                    .track_local(owner, id, required(input, "delegationId")?)
                    .await
            {
                return Err(PromptDeliveryError::not_delivered(
                    "Delegated work was interrupted",
                ));
            }
        }
        if input["requireIdle"] == true && is_busy(&before) {
            bail!("Agent {id} already has an active run");
        }
        let direct_input =
            operator && input["toolMessage"] != true && input.get("expectedPersistence").is_none();
        let busy = is_busy(&before);
        let command = operator
            .then(|| session.clone().prepare_out_of_band(prompt))
            .flatten();
        let running_command = if operator && busy && command.is_none() {
            session.clone().prepare_running_command(prompt)
        } else {
            None
        };
        let ordered = running_command.is_some();
        let command = command.or(running_command);
        let auxiliary =
            operator && ((busy && command.is_some()) || session.is_side_question_command(prompt));
        let memory = if direct_input
            && command.is_none()
            && !auxiliary
            && input["directMemoryOwner"] == true
        {
            memory::prompt::for_turn(self, &before, prompt).await
        } else {
            None
        };
        // The durable boundary follows the per-agent mutation lock, so waiting
        // behind other work stays dismissible without any provider effect.
        if let Some(gate) = gate {
            self.receipts()?.begin(gate).await?;
        }
        if let Some(run) = text(input, "decisionRun") {
            self.decisions.admit(run, id).await?;
        }
        if !auxiliary {
            // Only admitted messages can invalidate the verification. Its own
            // repair message has a one-use exemption revoked by Stop.
            self.verification.prompt(
                &before,
                id,
                client_id.as_deref(),
                text(input, "verificationRun"),
            )?;
            if let Some(mode) = text(input, "sessionMode") {
                self.change_mode(cell, session.as_ref(), mode).await?;
            }
        }
        if let Some(run) = command {
            self.drain_events(cell).await?;
            let command = crate::providers::prompt::operator_text(prompt)
                .ok_or_else(|| anyhow::anyhow!("Missing operator command"))?;
            self.apply_event(
                id,
                cell,
                json!({"type":"timeline","provider":session.provider(),"item":{
                    "type":"notification","level":"info","message":command,"clientMessageId":client_id,
                    "metadata":{"outOfBand":true}
                }}),
                false,
            )
            .await?;
            let sink = cell.sink.clone();
            let cancel = cell.cancel.clone();
            let provider = session.provider().to_owned();
            if let Some(gate) = gate {
                gate.invoke();
            }
            let finish = async move {
                let _work = work;
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    result = run => result,
                };
                if let Err(error) = result {
                    let mut event = json!({"type":"timeline","provider":provider,"item":{
                        "type":"notification","level":"error",
                        "message":format!("Out-of-band command failed: {error:#}"),"metadata":{"outOfBand":true}
                    }});
                    if let Some(id) = client_id {
                        event["item"]["metadata"]["clientMessageId"] = Value::String(id);
                    }
                    if let Err(report_error) = sink.emit(event).await {
                        tracing::error!(error=%error,report_error=%report_error,"Failed to report out-of-band command failure");
                    }
                }
            };
            if ordered || session.out_of_band_requires_order(prompt) {
                finish.await;
                self.drain_events(cell).await?;
            } else {
                tokio::spawn(finish);
            }
            return Ok(json!({"disposition":"out_of_band"}));
        }
        // OMP owns a live queue and workers that can outlast the foreground.
        // Sending into that queue is not a takeover, even between turns.
        let steer = input["activeTurnBehavior"] == "steer";
        let preserve = steer
            && self
                .app()?
                .providers
                .entry(session.provider())
                .is_ok_and(|entry| entry.spec.family == "omp");
        let takeover = direct_input && !preserve;
        let interjection = takeover
            && (busy
                || input["activeTurnBehavior"] == "interrupt"
                || before["lastTurnId"].is_string());
        // Identify old work before the provider sees the new instructions,
        // but leave the delegation and its deliveries intact on a failed steer.
        let captured = if interjection {
            Some(Descendants::snapshot(self, id).await?)
        } else {
            None
        };
        let withdraw = async {
            if takeover {
                self.verification.stop_parent(id);
                self.decisions.stop_parent(id).await;
            }
            if let (Some(slot), Some(mut tree)) = (user_action, captured) {
                tree.withdraw(self, id).await;
                *slot = Some(tree);
            }
        };
        if busy && steer {
            let expected = text(&before, "activeTurnId").map(str::to_owned);
            let mut steer_options = options.clone();
            steer_options["expectedTurnId"] = json!(expected);
            steer_options["clearPendingPermissions"] =
                json!(interjection || input["clearPendingPermissions"] == true);
            self.begin_event_stage(cell).await?;
            if let Some(gate) = gate {
                gate.invoke();
            }
            let steered = tokio::select! {
                biased;
                _ = cell.cancel.cancelled() => Err(anyhow!("Agent event consumer closed")),
                _ = cell.owner_ended.cancelled() => Err(anyhow!("Agent session owner ended")),
                result = session.steer_active_turn(memory::prompt::attach(prompt, memory.as_deref()), steer_options) => result,
            };
            if let Err(error) = steered {
                self.release_event_stage(cell).await?;
                return Err(error);
            }
            let steered = steered?;
            if steered["status"] == "accepted" || steered["status"] == "steered" {
                if let Some(gate) = gate {
                    gate.correlate(json!({"turnId":expected,"delivery":"steer"}));
                    self.receipts()?
                        .checkpoint(gate, json!({"disposition":"steered"}))
                        .await;
                }
                cell.data
                    .lock()
                    .await
                    .work
                    .steered(input, takeover, expected.as_deref());
                withdraw.await;
                // A provider that records the steer once the agent reads it shows it queued until
                // then: recorded now, it would land inside the reply still streaming.
                let submitted = if steered["recordsOnDelivery"] == true {
                    self.queue_submitted(cell, prompt, client_id.as_deref())
                        .await
                } else {
                    self.record_submitted(
                        id,
                        cell,
                        prompt,
                        client_id.as_deref(),
                        expected.as_deref(),
                        false,
                    )
                    .await
                };
                let released = self.release_event_stage(cell).await;
                submitted?;
                released?;
                return Ok(json!({"disposition":"steered"}));
            }
            self.release_event_stage(cell).await?;
            if !matches!(
                text(&steered, "status"),
                Some("unavailable" | "inactive" | "not_running")
            ) {
                return Err(PromptDeliveryError::rejected(format!(
                    "Provider did not accept steering: {steered}"
                )));
            }
            // The provider reported the steer as not delivered.
            if let Some(gate) = gate {
                gate.revoke_invocation();
            }
        }
        let busy = {
            let mut data = cell.data.lock().await;
            if stop_turn(&data.snapshot) != stop_turn(&before) {
                return Err(PromptDeliveryError::not_delivered(
                    "Active turn changed before interruption",
                ));
            }
            let busy = is_busy(&data.snapshot);
            if busy && preserve {
                return Err(PromptDeliveryError::not_delivered(
                    "OMP could not accept steering. The current run was left intact.",
                ));
            }
            // Hold the agent busy while the interrupted turn settles, so
            // clients never observe an idle frame between the two turns.
            data.pending_replacement = busy;
            busy
        };
        if busy {
            let replaced = async {
                self.update_snapshot(cell, |snapshot| {
                    if stop_turn(snapshot) != stop_turn(&before) {
                        return Err(PromptDeliveryError::not_delivered(
                            "Active turn changed before interruption",
                        ));
                    }
                    snapshot["lifecycle"] = json!("running");
                    Ok(())
                })
                .await?;
                self.interrupt_work(id, cell, interjection).await
            }
            .await;
            if let Err(error) = replaced {
                let settled = {
                    let mut data = cell.data.lock().await;
                    let settled = run_settled(&data) && is_busy(&data.snapshot);
                    data.pending_replacement = false;
                    settled
                };
                if settled {
                    // The provider can acknowledge the foreground abort but
                    // then fail native child cleanup. Still stop managed work.
                    withdraw.await;
                    self.update_snapshot(cell, |snapshot| {
                        if snapshot["activeTurnId"].is_null() {
                            snapshot["lifecycle"] = json!("idle");
                        }
                        Ok(())
                    })
                    .await?;
                }
                return Err(error);
            }
        } else if interjection {
            self.interrupt_work(id, cell, true).await?;
        }
        withdraw.await;
        if let Err(error) = self.begin_event_stage(cell).await {
            cell.data.lock().await.pending_replacement = false;
            return Err(error);
        }
        let changed = {
            let data = cell.data.lock().await;
            data.snapshot["activeTurnId"].is_string()
                || stop_turn(&data.snapshot) != stop_turn(&before)
        };
        if changed {
            cell.data.lock().await.pending_replacement = false;
            self.release_event_stage(cell).await?;
            return Err(PromptDeliveryError::not_delivered(
                "Active turn changed before the replacement could start",
            ));
        }
        let pending_id = uuid::Uuid::new_v4().to_string();
        let preparing = self
            .update_snapshot(cell, |snapshot| {
                snapshot["lifecycle"] = json!("running");
                snapshot["activeForegroundTurnId"] = json!(pending_id);
                object(snapshot).remove("lastError");
                Ok(())
            })
            .await;
        if let Err(error) = preparing {
            cell.data.lock().await.pending_replacement = false;
            let _ = self.release_event_stage(cell).await;
            return Err(error);
        }
        if let Some(gate) = gate {
            gate.invoke();
        }
        let accepted = tokio::select! {
            biased;
            _ = cell.cancel.cancelled() => Err(anyhow!("Agent event consumer closed")),
            _ = cell.owner_ended.cancelled() => Err(anyhow!("Agent session owner ended")),
            result = session.start_turn(memory::prompt::attach(prompt, memory.as_deref()), options) => result,
        };
        if let (Some(gate), Ok(accepted)) = (gate, &accepted)
            && let Some(turn_id) = accepted["turnId"].as_str()
        {
            gate.correlate(json!({"turnId":turn_id,"delivery":"start"}));
            if let Some(acknowledgement) = session.native_acknowledgement(turn_id) {
                gate.acknowledge_later(acknowledgement);
            }
            self.receipts()?
                .checkpoint(gate, json!({"disposition":"turn_started","turnId":turn_id}))
                .await;
        }
        cell.data.lock().await.pending_replacement = false;
        match accepted {
            Ok(accepted) => {
                let admitted = async {
                    let turn_id = required(&accepted, "turnId")?.to_owned();
                    cell.data.lock().await.work.started(input, direct_input, &turn_id);
                    self.update_snapshot(cell, |snapshot| {
                        snapshot["lifecycle"] = json!("running");
                        snapshot["activeForegroundTurnId"] = json!(turn_id);
                        snapshot["activeTurnId"] = json!(turn_id);
                        snapshot["activeTurn"] = json!({"turnId":turn_id,"startedAt":now()});
                        Ok(())
                    })
                    .await?;
                    // streamAgent publishes the accepted turn start before the canonical prompt;
                    // the provider's duplicate start for this turn is suppressed on ingestion.
                    self.publish_stream(
                        id,
                        cell,
                        json!({"type":"turn_started","provider":session.provider(),"turnId":turn_id}),
                        None,
                    )
                    .await?;
                    self.record_submitted(
                        id,
                        cell,
                        prompt,
                        client_id.as_deref(),
                        Some(&turn_id),
                        false,
                    )
                    .await?;
                    Ok::<_, anyhow::Error>(turn_id)
                }
                .await;
                let released = self.release_event_stage(cell).await;
                let turn_id = admitted?;
                released?;
                Ok(json!({"disposition":"turn_started","turnId":turn_id}))
            }
            Err(error) => {
                if error
                    .downcast_ref::<crate::plugins::StaleProviderSessionError>()
                    .is_some()
                {
                    // startPendingForegroundTurn: a stale session is reopened and retried by the
                    // caller, so the failed start is neither recorded nor surfaced as attention.
                    self.release_event_stage(cell).await?;
                    self.write_snapshot(cell, true, false, |snapshot| {
                        snapshot["lifecycle"] = json!("idle");
                        snapshot["activeForegroundTurnId"] = Value::Null;
                        snapshot["activeTurnId"] = Value::Null;
                        snapshot["activeTurn"] = Value::Null;
                        Ok(())
                    })
                    .await?;
                    return Err(error);
                }
                // A terminal rejection belongs after the submitted prompt even though no
                // provider turn exists.
                let submitted = self
                    .record_submitted(id, cell, prompt, client_id.as_deref(), None, true)
                    .await;
                let released = self.release_event_stage(cell).await;
                submitted?;
                released?;
                self.apply_event(
                    id,
                    cell,
                    json!({"type":"turn_failed","provider":session.provider(),"error":error.to_string()}),
                    false,
                )
                .await?;
                Err(error)
            }
        }
    }
    /// Lists a steer the provider records when the agent reads it (`queuedMessages`). Its
    /// record, the provider's queue report or the end of the run takes it off the list.
    pub(super) async fn queue_submitted(
        &self,
        cell: &Arc<AgentCell>,
        prompt: &Value,
        client_id: Option<&str>,
    ) -> Result<()> {
        let Some(client_id) = client_id else {
            return Ok(());
        };
        let lookup = client_id.to_owned();
        if cell
            .read_timeline(move |timeline| timeline.submitted_user_message(&lookup))
            .await?
            .is_some()
        {
            return Ok(());
        }
        let message = json!({"text":crate::providers::prompt::submitted_text(prompt)?,"clientMessageId":client_id});
        self.update_snapshot(cell, |snapshot| {
            let mut queued = snapshot["queuedMessages"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !queued.iter().any(|m| m["clientMessageId"] == client_id) {
                queued.push(message);
            }
            snapshot["queuedMessages"] = Value::Array(queued);
            Ok(())
        })
        .await?;
        Ok(())
    }
    /// agent-manager.ts recordSubmittedPrompt: human attempts stay in history on
    /// rejection; delivery notices require acceptance.
    pub(super) async fn record_submitted(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        prompt: &Value,
        client_id: Option<&str>,
        turn: Option<&str>,
        rejected: bool,
    ) -> Result<()> {
        let Some(client_id) = client_id else {
            return Ok(());
        };
        let lookup = client_id.to_owned();
        if cell
            .read_timeline(move |timeline| timeline.submitted_user_message(&lookup))
            .await?
            .is_some()
        {
            return Ok(());
        }
        let mut submitted = json!({"type":"user_message","text":crate::providers::prompt::submitted_text(prompt)?,"clientMessageId":client_id,"messageId":client_id});
        let history: Vec<_> = prompt
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| crate::providers::prompt::is_chat_history(block))
            .cloned()
            .collect();
        let items = if history.is_empty() {
            notifications::project_agent_messages(&submitted)
        } else {
            submitted["attachments"] = Value::Array(history);
            vec![submitted]
        };
        let provider = cell.data.lock().await.snapshot["provider"].clone();
        for item in items {
            let user_message = item["type"] == "user_message";
            if rejected && !user_message {
                continue;
            }
            let mut event = json!({"type":"timeline","provider":provider,"turnId":turn});
            let mut row = self.append_to_cell(id, cell, item, &event).await?;
            event["item"] = row["item"].take();
            self.update_snapshot(cell, |snapshot| {
                if user_message {
                    snapshot["lastUserMessageAt"] = json!(now());
                }
                Ok(())
            })
            .await?;
            self.publish_stream(id, cell, event, Some(row)).await?;
        }
        Ok(())
    }
    pub(super) async fn update_snapshot<F>(&self, cell: &Arc<AgentCell>, update: F) -> Result<Value>
    where
        F: FnOnce(&mut Value) -> Result<()>,
    {
        self.write_snapshot(cell, true, true, update).await
    }
    /// Commits a live snapshot. `touch` mirrors touchUpdatedAt; `check_attention` mirrors
    /// emitState's checkAndSetAttention edge detection.
    pub(super) async fn write_snapshot<F>(
        &self,
        cell: &Arc<AgentCell>,
        touch: bool,
        check_attention: bool,
        update: F,
    ) -> Result<Value>
    where
        F: FnOnce(&mut Value) -> Result<()>,
    {
        let (snapshot, attention) = {
            let _commit = cell.commit.lock().await;
            let (mut snapshot, owner_ended) = {
                let data = cell.data.lock().await;
                if let Some(error) = &data.event_error {
                    bail!("Agent event persistence failed: {error}");
                }
                (data.snapshot.clone(), data.owner_ended)
            };
            let previous = snapshot["lifecycle"].as_str().map(str::to_owned);
            update(&mut snapshot)?;
            if owner_ended && is_busy(&snapshot) {
                bail!("Agent session owner ended");
            }
            if touch {
                snapshot["updatedAt"] = json!(next_updated_at(&snapshot["updatedAt"]));
            }
            snapshot["status"] = snapshot["lifecycle"].clone();
            let attention = if check_attention {
                runtime::transition_attention(previous.as_deref(), &mut snapshot)
            } else {
                None
            };
            let ready = cell.data.lock().await.ready;
            if ready {
                self.persist_snapshot(&mut snapshot, touch).await?;
            }
            cell.replace_snapshot(&mut *cell.data.lock().await, &snapshot);
            self.publish_state(&snapshot);
            (snapshot, attention.filter(|_| ready))
        };
        if let Some(reason) = attention {
            let id = required(&snapshot, "id")?.to_owned();
            self.publish_stream(
                &id,
                cell,
                json!({"type":"attention_required","provider":snapshot["provider"],"reason":reason,"timestamp":snapshot["attentionTimestamp"]}),
                None,
            )
            .await?;
        }
        Ok(snapshot)
    }
    async fn change_mode(
        &self,
        cell: &Arc<AgentCell>,
        session: &dyn AgentSession,
        mode: &str,
    ) -> Result<(Value, Option<Value>)> {
        let notice = session.set_mode(mode).await?;
        self.drain_events(cell).await?;
        let observed = session
            .current_mode()
            .await?
            .unwrap_or_else(|| mode.to_owned());
        let info = session.runtime_info().await?;
        let snapshot = self
            .update_snapshot(cell, |snapshot| {
                snapshot["currentModeId"] = json!(observed);
                snapshot["config"]["modeId"] = json!(observed);
                if let Some(features) = info.get("features").filter(|v| v.is_array()) {
                    snapshot["features"] = features.clone();
                }
                snapshot["runtimeInfo"] = info;
                if let Some(handle) = session.describe_persistence() {
                    snapshot["persistence"] = with_cwd(handle, &snapshot["cwd"]);
                }
                Ok(())
            })
            .await?;
        Ok((snapshot, notice))
    }
    pub(super) async fn change_model(
        &self,
        cell: &Arc<AgentCell>,
        session: &dyn AgentSession,
        model: Option<&str>,
    ) -> Result<Value> {
        let model = model.filter(|value| !value.trim().is_empty());
        session.set_model(model).await?;
        self.drain_events(cell).await?;
        self.update_snapshot(cell, |snapshot| {
            if let Some(model) = model {
                snapshot["config"]["model"] = json!(model);
            } else {
                object(&mut snapshot["config"]).remove("model");
            }
            if snapshot["runtimeInfo"].is_object() {
                snapshot["runtimeInfo"]["model"] = json!(model);
            }
            update_session_features(snapshot, &session.features());
            if let Some(handle) = session.describe_persistence() {
                snapshot["persistence"] = with_cwd(handle, &snapshot["cwd"]);
            }
            Ok(())
        })
        .await
    }
    async fn change_thinking(
        &self,
        cell: &Arc<AgentCell>,
        session: &dyn AgentSession,
        thinking: Option<&str>,
    ) -> Result<(Value, Option<Value>)> {
        let thinking = thinking.filter(|value| !value.trim().is_empty());
        let notice = session.set_thinking_option(thinking).await?;
        self.drain_events(cell).await?;
        let info = session.runtime_info().await?;
        let effective = info
            .get("thinkingOptionId")
            .cloned()
            .unwrap_or(json!(thinking));
        let snapshot = self
            .update_snapshot(cell, |snapshot| {
                if effective.is_null() {
                    object(&mut snapshot["config"]).remove("thinkingOptionId");
                } else {
                    snapshot["config"]["thinkingOptionId"] = effective.clone();
                }
                if snapshot["runtimeInfo"].is_object() {
                    snapshot["runtimeInfo"]["thinkingOptionId"] = effective;
                }
                Ok(())
            })
            .await?;
        Ok((snapshot, notice))
    }
    async fn change_feature(
        &self,
        cell: &Arc<AgentCell>,
        session: &dyn AgentSession,
        feature: &str,
        value: Value,
    ) -> Result<Value> {
        session.set_feature(feature, value.clone()).await?;
        self.drain_events(cell).await?;
        self.update_snapshot(cell, |snapshot| {
            if feature != "omp_plan_mode" {
                snapshot["config"]["featureValues"][feature] = value;
            }
            update_session_features(snapshot, &session.features());
            Ok(())
        })
        .await
    }
    pub(super) async fn stop_provider_task(
        &self,
        actor: &Value,
        id: &str,
        token: uuid::Uuid,
    ) -> Result<()> {
        let guard = self.lane(id).await.lock_owned().await;
        self.authorize(actor, id).await?;
        let cell = self.cell(id).await?;
        let session = {
            let data = cell.data.lock().await;
            if !data.ready
                || data.owner_ended
                || data.snapshot["internal"] == true
                || !data.snapshot["archivedAt"].is_null()
            {
                bail!("Agent has no live task runtime");
            }
            data.session
                .clone()
                .ok_or_else(|| anyhow!("Agent has no live task runtime"))?
        };
        // Once admitted, losing the response socket must not leave the provider
        // halfway through the control exchange or retain a spent action offer.
        tokio::spawn(async move {
            let _guard = guard;
            session.stop_provider_task(token).await
        })
        .await?
    }

    pub(super) async fn interrupt_cell(&self, id: &str, cell: &Arc<AgentCell>) -> Result<Value> {
        self.interrupt_work(id, cell, false).await
    }

    async fn interrupt_work(
        &self,
        id: &str,
        cell: &Arc<AgentCell>,
        user_work: bool,
    ) -> Result<Value> {
        let (snapshot, session, foreground) = {
            let data = cell.data.lock().await;
            (
                data.snapshot.clone(),
                data.session.clone(),
                !run_settled(&data),
            )
        };
        if !foreground && !user_work {
            return Ok(json!({"status":"not_running"}));
        }
        let session = session.context("Agent has no session")?;
        let interrupt = if user_work {
            session.interrupt_user_work(foreground)
        } else {
            session.interrupt()
        };
        let timeout = Duration::from_secs(if user_work { 12 } else { 2 });
        let interruption = tokio::time::timeout(timeout, interrupt)
            .await
            .unwrap_or_else(|_| Err(anyhow!("Provider interruption timed out")));
        self.drain_events(cell).await?;
        let settled = {
            let data = cell.data.lock().await;
            run_settled(&data)
                || data.snapshot["activeTurnId"] != snapshot["activeTurnId"]
                || data.snapshot["activeForegroundTurnId"] != snapshot["activeForegroundTurnId"]
        };
        if let Err(error) = interruption {
            if settled && !user_work {
                return Ok(json!({"status":"settled"}));
            }
            let message = format!(
                "Cannot cancel agent {id}: its active run cancellation was not acknowledged: {error}"
            );
            return Err(error.context(message));
        }
        if !foreground {
            return Ok(json!({"status":"not_running"}));
        }
        if !settled {
            self.apply_event(id,cell,json!({"type":"turn_canceled","provider":snapshot["provider"],"reason":"interrupted","turnId":snapshot["activeTurnId"]}),false).await?;
        }
        // A late foreground request may have arrived after turn settlement.
        // Do not answer requests that still belong to a separate live run.
        let pending = {
            let data = cell.data.lock().await;
            if data.snapshot["activeTurnId"].is_string() {
                bail!("Active turn changed during interruption of {id}");
            }
            let mut pending = Vec::new();
            if let Some(requests) = data.snapshot["pendingPermissions"].as_array()
                && !requests.is_empty()
            {
                let independent = session.independent_permission_ids();
                for request in requests {
                    if let Some(id) = text(request, "id")
                        && !independent.iter().any(|other| other == id)
                    {
                        pending.push(id.to_owned());
                    }
                }
            }
            pending
        };
        for request_id in pending {
            self.apply_event(id,cell,json!({"type":"permission_resolved","provider":snapshot["provider"],"requestId":request_id,"resolution":{"behavior":"deny","message":"Interrupted"}}),false).await?;
        }
        Ok(json!({"status":"settled"}))
    }
    pub async fn wait(
        &self,
        actor: &Value,
        id: &str,
        options: Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let (snapshot, permission) = self.wait_for_state(actor, id, options, cancel).await?;
        Ok(
            json!({"status":snapshot["status"],"permission":permission,"lastMessage":self.last_assistant_message(id).await?}),
        )
    }
    pub(super) async fn wait_for_state(
        &self,
        actor: &Value,
        id: &str,
        options: Value,
        cancel: CancellationToken,
    ) -> Result<(Value, Value)> {
        self.authorize(actor, id).await?;
        let preparation = self.keep_runtime(id).await;
        // Start waits retain deliberate provider preparation; finish waits only
        // observe existing work, including closed agents after recovery.
        let start_only = options["phase"] == "start";
        if start_only
            && self
                .agent_snapshot(id)
                .await?
                .is_some_and(|snapshot| !snapshot["archivedAt"].is_string())
        {
            self.ensure_loaded(id).await?;
        }
        drop(preparation);
        self.message_delivery
            .wait_for_dispatch(id, cancel.clone())
            .await?;
        let mut events = self.subscribe_events();
        let timeout = options["timeoutMs"].as_u64().map(Duration::from_millis);
        let started = tokio::time::Instant::now();
        loop {
            if cancel.is_cancelled() {
                bail!("wait_for_agent aborted");
            }
            let snapshot = self
                .agent_snapshot(id)
                .await?
                .ok_or_else(|| anyhow!("Agent {id} not found"))?;
            let permission = snapshot["pendingPermissions"]
                .as_array()
                .and_then(|v| v.first())
                .cloned()
                .unwrap_or(Value::Null);
            if (!start_only
                && (!is_busy(&snapshot)
                    || (options["phase"] != "workflow-finish" && !permission.is_null())))
                || (start_only
                    && (snapshot["activeTurn"].is_object() || snapshot["status"] == "error"))
            {
                return Ok((snapshot, permission));
            }
            let remaining = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
            tokio::select! {_=cancel.cancelled()=>bail!("wait_for_agent aborted"),_=async{match remaining{Some(duration)=>tokio::time::sleep(duration).await,None=>std::future::pending::<()>().await}}=>bail!("wait_for_agent timed out"),event=events.recv()=>match event{Ok(_)=>{},Err(broadcast::error::RecvError::Lagged(_))=>{},Err(_)=>bail!("Agent observation closed")}}
        }
    }
    pub async fn schedule_run(&self, id: &str, prompt: Value) -> Result<Value> {
        self.scheduled_turn(id, prompt, None).await
    }

    pub(crate) async fn workflow_turn(
        &self,
        id: &str,
        prompt: Value,
        stop: &CancellationToken,
    ) -> Result<Value> {
        self.scheduled_turn(id, prompt, Some(stop)).await
    }

    async fn scheduled_turn(
        &self,
        id: &str,
        prompt: Value,
        stop: Option<&CancellationToken>,
    ) -> Result<Value> {
        let _resident = self.keep_runtime(id).await;
        let source = if stop.is_some() {
            "workflow"
        } else {
            "schedule"
        };
        let actor = json!({"kind":"system","source":source});
        self.retain_prompt_uploads(id, &prompt).await?;
        let cell = self.prepare_send(id, &json!({"prompt":prompt})).await?;
        if stop.is_some_and(CancellationToken::is_cancelled) {
            return Ok(json!({"canceled":true}));
        }
        let started = self
            .dispatch_prompt_gated(
                id,
                &cell,
                &json!({"prompt":prompt,"requireIdle":true,"activeTurnBehavior":"interrupt",
                    "workflowStep":stop.is_some()}),
                false,
                None,
            )
            .await?;
        let cancel = self.app()?.cancel.child_token();
        let mut result = if let Some(stop) = stop {
            // A successful steer transfers ownership without changing the
            // provider turn ID. Never pass its output to another workflow step.
            let Some(taken_over) = cell.data.lock().await.work.workflow.clone() else {
                return Ok(json!({"canceled":true}));
            };
            tokio::select! {
                biased;
                _ = taken_over.cancelled() => return Ok(json!({"canceled":true})),
                result = self.wait(&actor, id, json!({"phase":"workflow-finish"}), cancel) => result?,
                _ = stop.cancelled() => {
                    self.control(&actor, id, "cancel", json!({"expectedTurnId":started["turnId"]})).await?;
                    return Ok(json!({"canceled":true}));
                }
            }
        } else {
            self.wait(&actor, id, json!({}), cancel).await?
        };
        if stop.is_none() {
            result["finalText"] = result["lastMessage"].clone();
            result["timeline"] = json!(self.timeline_items(id).await?);
        }
        let data = cell.data.lock().await;
        if stop.is_some()
            && (data.work.workflow.is_none() || data.snapshot["lastTurnId"] != started["turnId"])
        {
            return Ok(json!({"canceled":true}));
        }
        let outcome = &data.snapshot["lastTurnOutcome"];
        result["canceled"] = json!(outcome == "turn_canceled");
        if stop.is_some() {
            result["lastTurnOutcome"] = outcome.clone();
        }
        Ok(result)
    }
    pub async fn pending_permissions(&self) -> Result<Vec<Value>> {
        let cells = self
            .agents
            .read()
            .await
            .iter()
            .map(|(id, cell)| (id.clone(), cell.clone()))
            .collect::<Vec<_>>();
        let mut out = Vec::new();
        for (id, cell) in cells {
            let data = cell.data.lock().await;
            if !data.ready || data.session.is_none() {
                continue;
            }
            if let Some(requests) = data.snapshot["pendingPermissions"].as_array() {
                for request in requests {
                    out.push(
                        json!({"agentId":id,"status":data.snapshot["status"],"request":request}),
                    );
                }
            }
        }
        Ok(out)
    }
    async fn resume_handle(
        &self,
        actor: &Value,
        requested_id: &str,
        input: &Value,
    ) -> Result<Value> {
        let handle = &input["handle"];
        let provider = required(handle, "provider")?;
        let native_id = required(handle, "sessionId")?;
        let key = format!("resume\0{provider}\0{native_id}");
        let lane = self.lane(&key).await;
        let _lane = lane.lock().await;
        let records = self
            .storage()?
            .list_by_provider_session(provider, native_id)
            .await?;
        let original = if !requested_id.is_empty() {
            self.agent_snapshot(requested_id).await?
        } else {
            records.into_iter().next()
        };
        let id = original
            .as_ref()
            .and_then(|record| text(record, "id"))
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if original.is_some() {
            self.authorize(actor, &id).await?;
            self.unarchive(&id, &json!({})).await?;
        } else {
            let mut config = handle.get("metadata").cloned().unwrap_or(json!({}));
            merge(&mut config, &input["overrides"]);
            config["provider"] = json!(provider);
            required(&config, "cwd")?;
            let timestamp = now();
            let mut record = json!({"id":id,"provider":provider,"cwd":config["cwd"],"config":config,"persistence":handle,"createdAt":timestamp,"updatedAt":timestamp,"lastStatus":"closed","labels":{},"title":null,"archivedAt":null});
            if let Some(workspace) = input.get("workspaceId") {
                record["workspaceId"] = workspace.clone();
            }
            if actor["kind"] == "daemon" {
                record["owner"] = actor.clone();
            }
            self.storage()?.upsert(record).await?;
        }
        let result = async {
            let snapshot = self
                .resume(
                    &id,
                    input.get("overrides").cloned().unwrap_or(json!({})),
                    false,
                )
                .await?;
            let cell = self.cell(&id).await?;
            self.hydrate_history(&id, &cell, false).await?;
            Ok::<_, anyhow::Error>(
                json!({"snapshot":snapshot,"timelineSize":self.timeline_size(&id).await?}),
            )
        }
        .await;
        if result.is_err() {
            if let Ok(cell) = self.cell(&id).await {
                self.discard_failed_registration(&id, &cell).await;
            }
            if let Some(original) = original {
                self.storage()?.upsert(original).await?;
            } else {
                self.storage()?.remove(&id).await?;
                self.publications.remove(&id);
            }
        }
        result
    }
    pub async fn control(
        &self,
        actor: &Value,
        id: &str,
        action: &str,
        input: Value,
    ) -> Result<Value> {
        let _resident = self.keep_runtime(id).await;
        if action == "commands" {
            return Ok(json!(
                self.commands(
                    (!id.is_empty()).then_some(id),
                    input.get("draftConfig").unwrap_or(&input)
                )
                .await?
            ));
        }
        let _admission = if matches!(action, "cancel" | "close") {
            None
        } else {
            Some(self.update_admission.enter()?)
        };
        if action == "resume" && input["handle"].is_object() {
            return self.resume_handle(actor, id, &input).await;
        }
        if action == "delete" && self.agent_snapshot(id).await?.is_none() {
            return Ok(json!({"deleted":false}));
        }
        self.authorize(actor, id).await?;
        if matches!(action, "cancel" | "interrupt") {
            let managed = (actor["kind"] == "system" && actor["source"] == "workflow")
                .then_some(ManagedStop::Workflow);
            return self.stop_user_work(id, &input, managed).await;
        }
        if matches!(action, "reload" | "refresh" | "resume") {
            if let Ok(cell) = self.cell(id).await {
                self.interrupt_cell(id, &cell).await?;
            }
            let overrides = input.get("overrides").cloned().unwrap_or(json!({}));
            let snapshot = if action == "resume" {
                self.resume(id, overrides, input["rehydrateFromDisk"] == true)
                    .await?
            } else {
                self.reload(
                    id,
                    overrides,
                    input["rehydrateFromDisk"] == true || action == "refresh",
                )
                .await?
            };
            return Ok(json!({"snapshot":snapshot,"timelineSize":self.timeline_size(id).await?}));
        }
        if action == "archive" {
            return Box::pin(self.archive(actor, id)).await;
        }
        if action == "unarchive" {
            return self.unarchive(id, &input).await;
        }
        if action == "delete" || action == "close" {
            let lane = self.lane(id).await;
            let _lane = lane.lock().await;
            if action == "delete" {
                // Fence storage first so the close's final persist cannot recreate the record.
                self.storage()?.begin_delete(id).await?;
            }
            if let Ok(cell) = self.cell(id).await
                && let Err(error) = self.close_cell(id, &cell).await
            {
                if action != "delete" {
                    return Err(error);
                }
                tracing::warn!(agent_id = id, %error, "Failed to close agent {id} during delete");
            }
            if action == "delete" {
                self.storage()?.remove(id).await?;
                self.publications.remove(id);
                let app = self.app()?;
                for path in [
                    self.timeline_path(id)?,
                    app.home
                        .join("agent-timelines")
                        .join(format!("{id}.sqlite3-wal")),
                    app.home
                        .join("agent-timelines")
                        .join(format!("{id}.sqlite3-shm")),
                    app.home.join("agent-timelines").join(format!("{id}.json")),
                    app.home.join("agent-subagents").join(format!("{id}.json")),
                ] {
                    match tokio::fs::remove_file(path).await {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                let store = self.subagent_store.clone();
                let parent = id.to_owned();
                tokio::task::spawn_blocking(move || {
                    store
                        .lock()
                        .map_err(|_| anyhow!("Subagent lock poisoned"))?
                        .delete_parent(&parent);
                    Ok::<_, anyhow::Error>(())
                })
                .await??;
                match tokio::fs::remove_dir_all(app.home.join("agent-subagents").join(id)).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                app.files.upload_owner_deleted();
                let _ = self
                    .events
                    .send(Arc::new(json!({"type":"agent_deleted","agentId":id})));
                app.automation.complete_for_agent(id).await?;
            }
            return Ok(json!({"closed":true,"deleted":action=="delete"}));
        }
        if matches!(
            action,
            "update" | "set_labels" | "clear_attention" | "mark_unread" | "detach"
        ) {
            let lane = self.lane(id).await;
            let _lane = lane.lock().await;
            // updateAgentCommand: an empty name is ignored and empty labels are absent.
            let title = text(&input, "name")
                .or_else(|| text(&input, "title"))
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned);
            let labels = input
                .get("labels")
                .and_then(Value::as_object)
                .filter(|labels| !labels.is_empty())
                .cloned();
            let reviewed = text(&input, "acknowledgeBackgroundJob").filter(|_| action == "update");
            if action == "update" && title.is_none() && labels.is_none() && reviewed.is_none() {
                bail!(NOTHING_TO_UPDATE);
            }
            let live = self.cell(id).await.ok();
            let stored = match &live {
                Some(_) => None,
                None => Some(
                    self.storage()?
                        .get(id)
                        .await?
                        .ok_or_else(|| anyhow!("Agent not found: {id}"))?,
                ),
            };
            let current = match &live {
                Some(cell) => cell.data.lock().await.snapshot.clone(),
                None => self
                    .agent_snapshot(id)
                    .await?
                    .ok_or_else(|| anyhow!("Agent not found: {id}"))?,
            };
            let has_parent = current["labels"]["paseo.parent-agent-id"]
                .as_str()
                .is_some_and(|parent| !parent.trim().is_empty());
            // clearAgentAttention only acts on unread agents, and detaching an agent without
            // a parent changes nothing.
            if (action == "clear_attention" && current["requiresAttention"] != true)
                || (action == "detach" && !has_parent)
            {
                return Ok(current);
            }
            if action == "mark_unread" {
                // markAgentUnread: only a finished, read agent without pending input.
                let finished = match &stored {
                    Some(record) => {
                        matches!(text(record, "lastStatus"), Some("idle" | "closed"))
                            && record["internal"] != true
                            && !record["archivedAt"].is_string()
                    }
                    None => {
                        current["lifecycle"] == "idle"
                            && current["pendingPermissions"]
                                .as_array()
                                .is_none_or(Vec::is_empty)
                    }
                };
                if !finished || current["requiresAttention"] == true {
                    bail!("Agent is no longer finished and read: {id}");
                }
            }
            // Live attention changes keep the activity stamp; stored-record writes
            // (workspace clear, markAgentUnread on a stored agent) stamp it.
            let touch = if reviewed.is_some() {
                title.is_some() || labels.is_some()
            } else {
                !matches!(action, "clear_attention" | "mark_unread") || stored.is_some()
            };
            let update = |snapshot: &mut Value| -> Result<()> {
                if let Some(job) = reviewed {
                    super::job_history::acknowledge(snapshot, job)?;
                }
                if matches!(action, "update" | "set_labels") {
                    if let Some(title) = &title {
                        snapshot["title"] = json!(title);
                        snapshot["config"]["title"] = json!(title);
                    }
                    if let Some(labels) = &labels {
                        for (key, value) in labels {
                            if value.is_null() {
                                object(&mut snapshot["labels"]).remove(key);
                            } else {
                                object(&mut snapshot["labels"]).insert(key.clone(), value.clone());
                            }
                        }
                    }
                } else if action == "detach" {
                    let labels = object(&mut snapshot["labels"]);
                    labels.retain(|key, _| {
                        key != "paseo.parent-agent-id" && !key.starts_with("paseo.open-agent-tab.")
                    });
                } else {
                    let unread = action == "mark_unread";
                    let timestamp = if unread { json!(now()) } else { Value::Null };
                    snapshot["requiresAttention"] = json!(unread);
                    snapshot["attentionReason"] = if unread {
                        json!("finished")
                    } else {
                        Value::Null
                    };
                    snapshot["attentionTimestamp"] = timestamp;
                    snapshot["attention"] = json!({"requiresAttention":unread,"attentionReason":snapshot["attentionReason"],"attentionTimestamp":snapshot["attentionTimestamp"]});
                }
                Ok(())
            };
            if let Some(cell) = &live {
                return self.write_snapshot(cell, touch, false, update).await;
            }
            let mut snapshot = current;
            update(&mut snapshot)?;
            if touch {
                snapshot["updatedAt"] = json!(next_updated_at(&snapshot["updatedAt"]));
                if action == "mark_unread" {
                    snapshot["attentionTimestamp"] = snapshot["updatedAt"].clone();
                    snapshot["attention"]["attentionTimestamp"] = snapshot["updatedAt"].clone();
                }
            }
            self.persist_snapshot(&mut snapshot, touch).await?;
            self.publish_state(&snapshot);
            return Ok(snapshot);
        }
        let configuration = input.get("config").unwrap_or(&input);
        let model_change = match action {
            "set_model" => input.get("model").or_else(|| input.get("modelId")),
            "config_apply" => configuration
                .get("modelId")
                .or_else(|| configuration.get("model")),
            _ => None,
        };
        let (cell, applied_at_start) = self
            .load_for_control(id, model_change.and_then(Value::as_str))
            .await?;
        let _mutation = cell.mutation.lock().await;
        let applied_at_start = applied_at_start
            && cell.data.lock().await.snapshot["config"]["model"].as_str()
                == model_change.and_then(Value::as_str).map(str::trim);
        let session = cell
            .data
            .lock()
            .await
            .session
            .clone()
            .ok_or_else(|| anyhow!("Agent has no session"))?;
        match action {
            "pending_permissions" => {
                Ok(cell.data.lock().await.snapshot["pendingPermissions"].clone())
            }
            "respond_permission" | "permission" => {
                let request_id = required(&input, "requestId")?;
                let response = input
                    .get("response")
                    .cloned()
                    .ok_or_else(|| anyhow!("Missing permission response"))?;
                let pending = cell.data.lock().await.snapshot["pendingPermissions"]
                    .as_array()
                    .is_some_and(|p| p.iter().any(|p| text(p, "id") == Some(request_id)));
                if !pending {
                    bail!("Permission request '{request_id}' not found");
                }
                let result = session
                    .respond_to_permission(request_id, response.clone())
                    .await?;
                self.drain_events(&cell).await?;
                // A response can switch the provider's mode, such as Claude leaving plan
                // mode on approval or allowing all edits for the session.
                if let Some(mode) = session.current_mode().await?
                    && cell.data.lock().await.snapshot["currentModeId"] != json!(mode)
                {
                    let info = session.runtime_info().await?;
                    self.update_snapshot(&cell, |snapshot| {
                        snapshot["currentModeId"] = json!(mode);
                        snapshot["config"]["modeId"] = json!(mode);
                        snapshot["runtimeInfo"] = info;
                        Ok(())
                    })
                    .await?;
                }
                let pending = cell.data.lock().await.snapshot["pendingPermissions"]
                    .as_array()
                    .is_some_and(|requests| {
                        requests
                            .iter()
                            .any(|request| text(request, "id") == Some(request_id))
                    });
                if pending {
                    let provider = session.provider().to_owned();
                    self.apply_event(id,&cell,json!({"type":"permission_resolved","provider":provider,"requestId":request_id,"resolution":response}),false).await?;
                }
                if let Some(prompt) = result
                    .as_ref()
                    .and_then(|result| result.get("followUpPrompt"))
                {
                    // The held mutation lock already fences runtime close.
                    let app = self.app()?;
                    let uploads = app.files.upload_references(prompt);
                    if !uploads.is_empty() {
                        app.files.retain_uploads(id, uploads).await?;
                    }
                    self.dispatch_prompt_unlocked(id, &cell, &json!({"prompt":prompt}))
                        .await?;
                }
                Ok(result.unwrap_or(Value::Null))
            }
            "set_mode" => {
                let (snapshot, notice) = self
                    .change_mode(&cell, session.as_ref(), required(&input, "modeId")?)
                    .await?;
                Ok(json!({"agent":snapshot,"notice":notice}))
            }
            "set_model" => {
                let snapshot = if applied_at_start {
                    cell.data.lock().await.snapshot.clone()
                } else {
                    self.change_model(
                        &cell,
                        session.as_ref(),
                        model_change.and_then(Value::as_str),
                    )
                    .await?
                };
                Ok(json!({"agent":snapshot}))
            }
            "set_thinking" => {
                let (snapshot, notice) = self
                    .change_thinking(&cell, session.as_ref(), text(&input, "thinkingOptionId"))
                    .await?;
                Ok(json!({"agent":snapshot,"notice":notice}))
            }
            "set_feature" => {
                let snapshot = self
                    .change_feature(
                        &cell,
                        session.as_ref(),
                        required(&input, "featureId")?,
                        input
                            .get("value")
                            .cloned()
                            .ok_or_else(|| anyhow!("Missing feature value"))?,
                    )
                    .await?;
                Ok(json!({"agent":snapshot}))
            }
            "config_apply" => {
                let mut notice = None;
                if !applied_at_start && let Some(model) = model_change {
                    self.change_model(&cell, session.as_ref(), model.as_str())
                        .await?;
                }
                if let Some(mode) = text(configuration, "modeId") {
                    notice = self.change_mode(&cell, session.as_ref(), mode).await?.1;
                }
                if let Some(thinking) = configuration.get("thinkingOptionId") {
                    let current = self
                        .change_thinking(&cell, session.as_ref(), thinking.as_str())
                        .await?
                        .1;
                    if notice.is_none() {
                        notice = current;
                    }
                }
                if let Some(features) = configuration
                    .get("featureValues")
                    .and_then(Value::as_object)
                {
                    for (feature, value) in features {
                        self.change_feature(&cell, session.as_ref(), feature, value.clone())
                            .await?;
                    }
                }
                Ok(json!({"notice":notice}))
            }
            "rewind" => {
                let mode = text(&input, "mode")
                    .or_else(|| text(&input, "target"))
                    .unwrap_or("conversation");
                let target = match mode {
                    "conversation" => RewindTarget::Conversation,
                    "files" => RewindTarget::Files,
                    "both" => RewindTarget::Both,
                    _ => bail!("Invalid rewind target"),
                };
                let requested = required(&input, "messageId")?;
                // agent-manager.ts rewind: a daemon-submitted prompt rewinds through its
                // provider id; any other id is the provider's own message id.
                let wanted = requested.to_owned();
                let submitted = cell
                    .read_timeline(move |timeline| {
                        timeline.find_row(&["user_message"], |row| {
                            text(&row["item"], "messageId") == Some(wanted.as_str())
                                && text(&row["item"], "clientMessageId") == Some(wanted.as_str())
                        })
                    })
                    .await?;
                let provider_id = match &submitted {
                    Some(row) => text(row, "providerMessageId")
                        .ok_or_else(|| {
                            anyhow!(
                                "Cannot rewind before the provider acknowledges the submitted prompt"
                            )
                        })?
                        .to_owned(),
                    None => requested.to_owned(),
                };
                // Refusing a session capability must not cancel its current turn.
                let capability = match target {
                    RewindTarget::Conversation => "supportsRewindConversation",
                    RewindTarget::Files => "supportsRewindFiles",
                    RewindTarget::Both => "supportsRewindBoth",
                };
                if session.capabilities()[capability] != true {
                    bail!("Agent {id} does not support {mode} rewind for this session");
                }
                self.interrupt_cell(id, &cell).await?;
                session.rewind(target, &provider_id).await?;
                if mode != "files" {
                    self.hydrate_history_for(
                        id,
                        &cell,
                        true,
                        text(&input, "_initiatingSourceId"),
                        true,
                    )
                    .await?;
                }
                Ok(json!({"agent":cell.data.lock().await.snapshot}))
            }
            other => bail!("Unknown agent action '{other}'"),
        }
    }
    pub(super) async fn unarchive(&self, id: &str, updates: &Value) -> Result<Value> {
        let lane = self.lane(id).await;
        let _lane = lane.lock().await;
        let mut snapshot = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Agent not found"))?;
        if !snapshot["archivedAt"].is_string() {
            return Ok(json!({"unarchived":false}));
        }
        if updates
            .get("workspaceId")
            .is_some_and(|workspace| workspace != &snapshot["workspaceId"])
        {
            memory::bind_legacy_session(self, &snapshot).await?;
        }
        if let Some(handle) = snapshot.get("persistence").filter(|v| v.is_object()) {
            let factory = self
                .app()?
                .providers
                .get(required(&snapshot, "provider")?)?;
            if factory.supports_native_archive() {
                factory.unarchive_native_session(handle).await?;
            }
        }
        snapshot["archivedAt"] = Value::Null;
        snapshot["updatedAt"] = json!(next_updated_at(&snapshot["updatedAt"]));
        if let Some(workspace) = updates.get("workspaceId") {
            snapshot["workspaceId"] = workspace.clone();
        }
        if let Some(labels) = updates.get("labels").and_then(Value::as_object) {
            for (key, value) in labels {
                if value.is_null() {
                    object(&mut snapshot["labels"]).remove(key);
                } else {
                    snapshot["labels"][key] = value.clone();
                }
            }
        }
        self.persist_snapshot(&mut snapshot, true).await?;
        if let Ok(cell) = self.cell(id).await {
            cell.replace_snapshot(&mut *cell.data.lock().await, &snapshot);
            if snapshot["_historyOnly"] == true {
                self.close_cell(id, &cell).await?;
            }
        }
        self.publish_state(&snapshot);
        Ok(json!({"unarchived":true}))
    }
    async fn archive(&self, actor: &Value, id: &str) -> Result<Value> {
        let lane = self.lane(id).await;
        let _lane = lane.lock().await;
        let mut snapshot = self
            .agent_snapshot(id)
            .await?
            .ok_or_else(|| anyhow!("Agent not found"))?;
        let newly_archived = !snapshot["archivedAt"].is_string();
        let archived_at = text(&snapshot, "archivedAt")
            .map(str::to_owned)
            .unwrap_or_else(now);
        snapshot["archivedAt"] = json!(archived_at);
        snapshot["requiresAttention"] = json!(false);
        snapshot["attentionReason"] = Value::Null;
        snapshot["attentionTimestamp"] = Value::Null;
        snapshot["attention"] = json!({"requiresAttention":false});
        if let Ok(cell) = self.cell(id).await {
            self.update_snapshot(&cell, |s| {
                s["archivedAt"] = json!(archived_at);
                s["requiresAttention"] = json!(false);
                s["attentionReason"] = Value::Null;
                s["attentionTimestamp"] = Value::Null;
                s["attention"] = json!({"requiresAttention":false});
                Ok(())
            })
            .await?;
            self.close_cell(id, &cell).await?;
        } else {
            // buildArchivedAgentRecord: a stored-only archive keeps its activity stamp and
            // never records an in-flight status.
            if matches!(
                text(&snapshot, "lifecycle"),
                Some("running" | "initializing")
            ) {
                snapshot["lifecycle"] = json!("idle");
                snapshot["status"] = json!("idle");
            }
            self.persist_snapshot(&mut snapshot, false).await?;
            self.publish_state(&snapshot);
        }
        if let Some(handle) = snapshot.get("persistence").filter(|v| v.is_object())
            && let Ok(factory) = self.app()?.providers.get(required(&snapshot, "provider")?)
            && factory.supports_native_archive()
            && let Err(error) = factory.archive_native_session(handle).await
        {
            tracing::warn!(agent_id=id,%error,"Failed to archive native session");
        }
        self.app()?.automation.complete_for_agent(id).await?;
        if newly_archived && snapshot["internal"] != true {
            let _ = self
                .app()?
                .plugins
                .emit(
                    "agent.archived",
                    json!({"agent":runtime::hook_agent(&snapshot),"archivedAt":archived_at}),
                )
                .await;
        }
        for child in self.list_snapshots().await? {
            if child["archivedAt"].is_string() || child["labels"]["paseo.parent-agent-id"] != id {
                continue;
            }
            let child_id = required(&child, "id")?;
            let detach = child["workspaceId"].is_string()
                && snapshot["workspaceId"].is_string()
                && child["workspaceId"] != snapshot["workspaceId"]
                || child["labels"].as_object().is_some_and(|labels| {
                    labels.iter().any(|(key, value)| {
                        key.starts_with("paseo.open-agent-tab.") && value == "true"
                    })
                });
            let result = if detach {
                Box::pin(self.control(
                    &json!({"kind":"system","source":"archive-cascade"}),
                    child_id,
                    "detach",
                    json!({}),
                ))
                .await
            } else {
                Box::pin(self.archive(actor, child_id)).await
            };
            if let Err(error) = result {
                tracing::warn!(parent_id = id, agent_id = child_id, detach, %error, "Agent archive cascade failed for child");
            }
        }
        Ok(json!({"archivedAt":archived_at}))
    }
}
/// lifecycle-command.ts updateAgentCommand rejection.
pub(super) const NOTHING_TO_UPDATE: &str = "Nothing to update (provide name and/or labels)";

// Providers can retire or reset controls without a separate feature event.
// Persist only previously configured controls; leave unrelated settings alone.
fn update_session_features(snapshot: &mut Value, features: &[Value]) {
    if snapshot["features"].as_array().map(Vec::as_slice) != Some(features) {
        let previous = std::mem::replace(&mut snapshot["features"], json!(features));
        if let Some(values) = snapshot["config"]
            .get_mut("featureValues")
            .and_then(Value::as_object_mut)
        {
            for old in previous.as_array().into_iter().flatten() {
                let Some(id) = old["id"].as_str() else {
                    continue;
                };
                let Some(value) = values.get_mut(id) else {
                    continue;
                };
                if let Some(current) = features.iter().find(|f| f["id"] == id) {
                    if let Some(next) = current.get("value")
                        && next != value
                    {
                        value.clone_from(next);
                    }
                } else {
                    values.remove(id);
                }
            }
        }
    }
    if snapshot["runtimeInfo"]["features"].is_array()
        && snapshot["runtimeInfo"]["features"] != snapshot["features"]
    {
        snapshot["runtimeInfo"]["features"] = snapshot["features"].clone();
    }
}

/// A cancel settles once the run is no longer busy; a pending replacement keeps the
/// agent busy, so its interrupted turn settles when no turn remains active.
fn run_settled(data: &AgentData) -> bool {
    !is_busy(&data.snapshot)
        || (data.pending_replacement
            && data.snapshot["activeTurnId"].is_null()
            && data.snapshot["activeForegroundTurnId"].is_null())
}
fn build_prompt(input: &Value) -> Result<Value> {
    if let Some(prompt) = input.get("prompt") {
        if prompt.is_string() || prompt.is_array() {
            return Ok(prompt.clone());
        }
        bail!("Prompt must be text or content blocks");
    }
    Ok(crate::providers::prompt::build(
        text(input, "text").unwrap_or(""),
        input["images"].as_array().map(Vec::as_slice).unwrap_or(&[]),
        input["attachments"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    ))
}
fn receipt_request(input: &Value, prompt: &Value, source: Option<&Value>) -> Value {
    let mut request = json!({"prompt":prompt,"activeTurnBehavior":text(input,"activeTurnBehavior").unwrap_or(if source.is_some(){"steer"}else{"interrupt"})});
    if let Some(source) = source {
        if let Some(id) = source.get("agentId") {
            request["sourceAgentId"] = id.clone();
        }
        if let Some(server) = source.get("serverId") {
            request["sourceAgentServerId"] = server.clone();
        }
        if let Some(delegation) = input.get("delegationId") {
            request["delegationId"] = delegation.clone();
        }
    }
    if let Some(mode) = input.get("sessionMode") {
        request["sessionMode"] = mode.clone();
    }
    if input["unarchive"] == false {
        request["unarchive"] = json!(false);
    }
    if let Some(expected) = input.get("expectedPersistence") {
        request["expectedPersistence"] = expected.clone();
    }
    request
}

fn validate_send_identity(snapshot: &Value, input: &Value) -> Result<()> {
    if let Some(parent) = input.get("expectedManagedParent")
        && (snapshot["labels"]["paseo.parent-agent-id"] != *parent
            || !snapshot["labels"]["paseo.parent-server-id"].is_null()
            || !snapshot["lastTurnId"].is_null()
            || snapshot["currentModeId"] != input["expectedWorkerMode"]
            || snapshot["runtimeInfo"]["model"] != input["expectedRuntimeModel"])
    {
        return Err(PromptDeliveryError::not_delivered(
            "Managed assignment changed or was already used",
        ));
    }
    if input["unarchive"] == false && snapshot["archivedAt"].is_string() {
        return Err(PromptDeliveryError::not_delivered("Agent is archived"));
    }
    if let Some(expected) = input.get("expectedPersistence") {
        let actual = json!({"provider":snapshot["provider"],"sessionId":snapshot["persistence"]["sessionId"],
            "nativeHandle":snapshot["persistence"]["nativeHandle"]});
        if expected != &actual {
            return Err(PromptDeliveryError::not_delivered(
                "Original provider session identity changed",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    async fn managed_cell(app: &Arc<AppState>, id: &str, parent: Option<&str>) -> Arc<AgentCell> {
        let cell = runtime::tests::staged_cell(app, id).await;
        app.agents.release_event_stage(&cell).await.unwrap();
        if let Some(parent) = parent {
            cell.data.lock().await.snapshot["labels"] = json!({"paseo.parent-agent-id":parent});
        }
        cell
    }

    #[test]
    fn model_change_retires_unavailable_controls_without_losing_other_settings() {
        let mut snapshot = json!({
            "config":{"featureValues":{"fast_mode":true,"tier":"burst","other":true}},
            "runtimeInfo":{"features":[]},
            "features":[{"id":"fast_mode","value":true},{"id":"tier","value":"burst"}]
        });
        let updated = [
            json!({"id":"tier","value":"normal"}),
            json!({"id":"plan","value":false}),
        ];
        update_session_features(&mut snapshot, &updated);
        assert_eq!(snapshot["features"], json!(updated));
        assert_eq!(snapshot["runtimeInfo"]["features"], json!(updated));
        assert_eq!(
            snapshot["config"]["featureValues"],
            json!({"tier":"normal","other":true})
        );
    }

    #[tokio::test]
    async fn stop_queued_behind_a_steer_settles_before_the_next_prompt() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let parent = managed_cell(&app, "parent", None).await;
        let prompt = json!({"prompt":"withhold synthetic user message until interrupted"});
        let started = manager.send(&owner, "parent", prompt.clone()).await?;
        let blocked = parent.mutation.lock().await;
        let steer = manager.send(
            &owner,
            "parent",
            json!({"prompt":"revise","activeTurnBehavior":"steer"}),
        );
        let stop = manager.control(&owner, "parent", "cancel", json!({}));
        let next = manager.send(&owner, "parent", prompt);
        tokio::pin!(steer, stop, next);
        assert!(futures_util::poll!(steer.as_mut()).is_pending());
        assert!(futures_util::poll!(stop.as_mut()).is_pending());
        assert!(futures_util::poll!(next.as_mut()).is_pending());
        drop(blocked);
        assert_eq!(steer.await?["disposition"], "steered");
        assert_eq!(stop.await?["status"], "settled");
        assert_eq!(
            parent.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        let new_run = next.await?;
        assert_ne!(started["turnId"], new_run["turnId"]);
        assert_eq!(
            parent.data.lock().await.snapshot["activeTurnId"],
            new_run["turnId"]
        );
        manager
            .control(&owner, "parent", "cancel", json!({}))
            .await?;
        parent.cancel.cancel();
        parent.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_steer_preserves_delegation_until_a_prompt_is_accepted() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let parent = runtime::tests::staged_cell_with_config(
            &app,
            "parent",
            json!({"featureValues":{"mockSteerAmbiguousFailures":1}}),
        )
        .await;
        manager.release_event_stage(&parent).await?;
        manager
            .send(
                &owner,
                "parent",
                json!({"prompt":"withhold synthetic user message until interrupted"}),
            )
            .await?;
        let child = managed_cell(&app, "child", Some("parent")).await;
        let delegation = manager.notifications.delegation_id("parent").await;
        let input = json!({"prompt":"revise","activeTurnBehavior":"steer"});
        let error = manager
            .send(&owner, "parent", input.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("steer transport failure"));
        assert!(
            manager
                .notifications
                .track_local("parent", "child", &delegation)
                .await
        );
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        assert_eq!(
            manager.send(&owner, "parent", input).await?["disposition"],
            "steered"
        );
        assert!(
            !manager
                .notifications
                .track_local("parent", "child", &delegation)
                .await
        );
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        for cell in [parent, child] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn accepted_steer_warns_about_a_live_child_but_explicit_stop_reports_failure()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let parent = managed_cell(&app, "parent", None).await;
        manager
            .send(
                &owner,
                "parent",
                json!({"prompt":"withhold synthetic user message until interrupted"}),
            )
            .await?;
        let child = runtime::tests::staged_cell_with_config(
            &app,
            "child",
            json!({"featureValues":{"mockInterruptError":"Provider refused interruption"}}),
        )
        .await;
        manager.release_event_stage(&child).await?;
        child.data.lock().await.snapshot["labels"] = json!({"paseo.parent-agent-id":"parent"});
        let grandchild = managed_cell(&app, "grandchild", Some("child")).await;
        let result = manager
            .send(
                &owner,
                "parent",
                json!({"prompt":"revise","activeTurnBehavior":"steer"}),
            )
            .await?;
        assert_eq!(result["disposition"], "steered");
        manager.drain_events(&parent).await?;
        assert!(parent.timeline.lock().unwrap().rows().iter().any(|row| {
            row["item"]["level"] == "warning"
                && text(&row["item"], "message")
                    .is_some_and(|msg| msg.contains("Provider refused interruption"))
        }));
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        assert_eq!(
            grandchild.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        let error = manager
            .control(&owner, "parent", "cancel", json!({}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Provider refused interruption"));
        for cell in [parent, child, grandchild] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_steer_keeps_foreground_but_stops_only_owned_descendants()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let parent = managed_cell(&app, "parent", None).await;
        let prompt = json!({"prompt":"withhold synthetic user message until interrupted"});
        let started = manager.send(&owner, "parent", prompt).await?;
        let child = managed_cell(&app, "child", Some("parent")).await;
        let grandchild = managed_cell(&app, "grandchild", Some("child")).await;
        let foreign = managed_cell(&app, "foreign", Some("parent")).await;
        foreign.data.lock().await.snapshot["labels"]["paseo.parent-server-id"] =
            json!("another-host");
        let detached = managed_cell(&app, "detached", None).await;
        let notice = manager
            .send_immediate(
                &json!({"kind":"system"}),
                "parent",
                json!({"prompt":"another task finished","activeTurnBehavior":"steer",
                "source":{"kind":"agent-notification","agentId":"other","event":"finished"}}),
            )
            .await?;
        assert_eq!(notice["disposition"], "steered");
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        let steered = manager
            .send(
                &owner,
                "parent",
                json!({
                    "prompt":"use my new instructions","activeTurnBehavior":"steer"
                }),
            )
            .await?;
        assert_eq!(steered["disposition"], "steered");
        assert_eq!(
            parent.data.lock().await.snapshot["activeTurnId"],
            started["turnId"]
        );
        for cell in [&child, &grandchild] {
            assert_eq!(
                cell.data.lock().await.snapshot["lastTurnOutcome"],
                "turn_canceled"
            );
        }
        for cell in [&detached, &foreign] {
            assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], "live-turn");
        }
        let replacement_child = managed_cell(&app, "replacement-child", Some("parent")).await;
        let replaced = manager.send(&owner, "parent", json!({
            "prompt":"withhold synthetic user message until interrupted","activeTurnBehavior":"interrupt"
        })).await?;
        assert_ne!(replaced["turnId"], started["turnId"]);
        assert_eq!(
            replacement_child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        parent
            .sink
            .emit(json!({"type":"permission_requested","provider":"mock",
            "turnId":started["turnId"],"request":{"id":"late"}}))
            .await?;
        parent
            .sink
            .emit(
                json!({"type":"timeline","provider":"mock","turnId":started["turnId"],
            "item":{"type":"assistant_message","text":"late output"}}),
            )
            .await?;
        parent
            .sink
            .emit(json!({"type":"turn_completed","provider":"mock","turnId":started["turnId"]}))
            .await?;
        manager.drain_events(&parent).await?;
        let snapshot = parent.data.lock().await.snapshot.clone();
        assert_eq!(snapshot["activeTurnId"], replaced["turnId"]);
        assert_eq!(snapshot["pendingPermissions"], json!([]));
        assert!(
            !parent
                .timeline
                .lock()
                .unwrap()
                .rows()
                .iter()
                .any(|row| row["item"]["text"] == "late output")
        );
        manager
            .control(&owner, "parent", "cancel", json!({}))
            .await?;
        for cell in [
            parent,
            child,
            grandchild,
            foreign,
            detached,
            replacement_child,
        ] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_idle_stop_withdraws_queued_finish_not_other_messages()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        app.config
            .initialize_with_overrides(&json!({"listen":"127.0.0.1:0"}))
            .await?;
        app.transport.prepare().await?;
        let manager = &app.agents;
        let parent = managed_cell(&app, "parent", None).await;
        let child = managed_cell(&app, "child", Some("parent")).await;
        manager
            .apply_event(
                "parent",
                &parent,
                json!({
                    "type":"turn_completed","turnId":"live-turn","provider":"mock"
                }),
                false,
            )
            .await?;
        let registration = manager
            .register_finish_subscription(
                json!({
                    "callerAgentId":"parent", "childAgentId":"child", "requireParentOwnership":true
                }),
                true,
            )
            .await?;
        let queue = &manager.message_delivery;
        let late = queue
            .enqueue(json!({
                "recipientId":"parent","prompt":"stale child result",
                "source":{"kind":"agent-notification","agentId":"child","event":"finished"}
            }))
            .await?;
        manager
            .control(&json!({"kind":"owner"}), "parent", "cancel", json!({}))
            .await?;
        registration.accept().await?;
        assert!(!manager.notifications.watches_local_child("child").await);
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        assert_eq!(parent.data.lock().await.snapshot["lifecycle"], "idle");
        let unrelated = queue
            .enqueue(json!({
                "recipientId":"parent","prompt":"withhold synthetic user message until interrupted",
                "source":{"kind":"agent-message","agentId":"other"}
            }))
            .await?;
        queue.shutdown().await?;
        assert!(late.dispatched(CancellationToken::new()).await.is_err());
        unrelated.dispatched(CancellationToken::new()).await?;
        assert_eq!(parent.data.lock().await.snapshot["lifecycle"], "running");
        assert!(
            !parent
                .timeline
                .lock()
                .unwrap()
                .rows()
                .iter()
                .any(|row| { row["item"]["agentMessage"]["sender"]["id"] == "child" })
        );
        manager.notifications.shutdown().await?;
        for cell in [parent, child] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_refused_replacement_preserves_the_delegation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let parent = runtime::tests::staged_cell_with_config(
            &app,
            "parent",
            json!({"featureValues":{"mockInterruptError":"Still running"}}),
        )
        .await;
        manager.release_event_stage(&parent).await?;
        let child = managed_cell(&app, "child", Some("parent")).await;
        let delegation = manager.notifications.delegation_id("parent").await;
        let error = manager
            .send(
                &json!({"kind":"owner"}),
                "parent",
                json!({"prompt":"replace","activeTurnBehavior":"interrupt"}),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Still running"));
        assert_eq!(
            manager.notifications.delegation_id("parent").await,
            delegation
        );
        for cell in [parent, child] {
            assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], "live-turn");
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_catches_late_starts_without_finish_watches() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let system = json!({"kind":"system"});
        let mut tree = Descendants::snapshot(manager, "parent").await?;
        let child = managed_cell(&app, "child", Some("parent")).await;
        let grandchild = managed_cell(&app, "grandchild", Some("child")).await;
        let other = managed_cell(&app, "other", Some("parent")).await;
        let delegation = manager.notifications.delegation_id("parent").await;
        let prompt = |owner: &str, delegation: &str| {
            json!({
                "prompt":"withhold synthetic user message until interrupted",
                "initialPrompt":true, "delegatingAgentId":owner, "delegationId":delegation
            })
        };
        manager
            .send_immediate(&system, "child", prompt("parent", &delegation))
            .await?;
        let nested = manager.notifications.delegation_id("child").await;
        manager
            .send_immediate(&system, "grandchild", prompt("child", &nested))
            .await?;
        tree.withdraw(manager, "parent").await;
        let error = manager
            .send_immediate(&system, "other", prompt("parent", &delegation))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Delegated work was interrupted"));
        let next = manager.notifications.delegation_id("parent").await;
        other.data.lock().await.snapshot["labels"]["paseo.parent-server-id"] = json!("foreign");
        let error = manager
            .send_immediate(&system, "other", prompt("parent", &next))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Delegated work was interrupted"));
        assert_eq!(
            other.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        other.data.lock().await.snapshot["labels"]["paseo.parent-server-id"] = Value::Null;
        let started = manager
            .send_immediate(&system, "other", prompt("parent", &next))
            .await?;
        tree.stop(manager).await?;
        for cell in [&child, &grandchild] {
            assert_eq!(
                cell.data.lock().await.snapshot["lastTurnOutcome"],
                "turn_canceled"
            );
        }
        assert_eq!(
            other.data.lock().await.snapshot["activeTurnId"],
            started["turnId"]
        );
        for cell in [child, grandchild, other] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_stop_during_team_launch_rejects_a_late_prompt() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let parent = managed_cell(&app, "parent", None).await;
        let delegation = manager.notifications.delegation_id("parent").await;
        manager
            .control(&owner, "parent", "cancel", json!({}))
            .await?;
        let child = managed_cell(&app, "child", Some("parent")).await;
        let result = manager
            .send(
                &owner,
                "child",
                json!({
                    "prompt":"late assignment","initialPrompt":true,"delegationId":delegation
                }),
            )
            .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Delegated work was interrupted")
        );
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        for cell in [parent, child] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_default_send_retires_idle_parents_workers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let parent = managed_cell(&app, "parent", None).await;
        let child = managed_cell(&app, "child", Some("parent")).await;
        manager
            .apply_event(
                "parent",
                &parent,
                json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}),
                false,
            )
            .await?;
        manager
            .send(
                &owner,
                "parent",
                json!({"prompt":"withhold synthetic user message until interrupted"}),
            )
            .await?;
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        for cell in [parent, child] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_automatic_stop_cannot_cancel_an_operator_steer() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let child = managed_cell(&app, "child", Some("parent")).await;
        let started = manager
            .send(
                &owner,
                "child",
                json!({"prompt":"withhold synthetic user message until interrupted","initialPrompt":true}),
            )
            .await?;
        let result = manager
            .send(
                &owner,
                "child",
                json!({"prompt":"take over","activeTurnBehavior":"steer"}),
            )
            .await?;
        assert_eq!(result["disposition"], "steered");
        let turn = required(&started, "turnId")?;
        assert!(
            !manager
                .stop_managed_turn(&owner, "child", "parent", &json!({"expectedTurnId":turn}))
                .await?
        );
        assert_eq!(child.data.lock().await.snapshot["activeTurnId"], turn);
        manager
            .control(&owner, "child", "cancel", json!({}))
            .await?;
        child.cancel.cancel();
        child.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_workflow_does_not_reuse_or_abort_a_takeover() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let worker = managed_cell(&app, "step", None).await;
        manager
            .apply_event(
                "step",
                &worker,
                json!({"type":"turn_completed","turnId":"live-turn","provider":"mock"}),
                false,
            )
            .await?;
        let mut events = manager.subscribe_events();
        let stop = CancellationToken::new();
        let step = manager.workflow_turn(
            "step",
            json!("withhold synthetic user message until interrupted"),
            &stop,
        );
        let take_over = async {
            while let Ok(event) = events.recv().await {
                if event["agentId"] == "step" && event["event"]["type"] == "turn_started" {
                    break;
                }
            }
            let reply = manager
                .send(
                    &owner,
                    "step",
                    json!({
                        "prompt":"take over","activeTurnBehavior":"steer"
                    }),
                )
                .await?;
            assert_eq!(reply["disposition"], "steered");
            stop.cancel();
            Ok::<_, anyhow::Error>(())
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::try_join!(step, take_over)
        })
        .await??;
        assert_eq!(result["canceled"], true);
        let actor = json!({"kind":"system","source":"workflow"});
        assert_eq!(
            manager.control(&actor, "step", "cancel", json!({})).await?["status"],
            "superseded"
        );
        assert!(worker.data.lock().await.snapshot["activeTurnId"].is_string());
        manager.control(&owner, "step", "cancel", json!({})).await?;
        worker.cancel.cancel();
        worker.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_idle_steer_does_not_reclaim_an_operators_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let parent = managed_cell(&app, "parent", None).await;
        let child = managed_cell(&app, "child", Some("parent")).await;
        let independent = managed_cell(&app, "independent", Some("parent")).await;
        let started = manager
            .send(
                &owner,
                "independent",
                json!({"prompt":"withhold synthetic user message until interrupted"}),
            )
            .await?;
        let delegation = manager.notifications.delegation_id("parent").await;
        let steered = manager
            .send_immediate(
                &json!({"kind":"system"}),
                "independent",
                json!({"prompt":"another detail", "activeTurnBehavior":"steer",
                    "delegatingAgentId":"parent", "delegationId":delegation}),
            )
            .await?;
        assert_eq!(steered["disposition"], "steered");
        manager
            .apply_event(
                "parent",
                &parent,
                json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}),
                false,
            )
            .await?;
        let redirected = manager
            .send(
                &owner,
                "parent",
                json!({"prompt":"withhold synthetic user message until interrupted",
                    "activeTurnBehavior":"steer"}),
            )
            .await?;
        assert_eq!(redirected["disposition"], "turn_started");
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        assert_eq!(
            independent.data.lock().await.snapshot["activeTurnId"],
            started["turnId"]
        );
        for cell in [parent, child, independent] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_qualified_stop_cannot_follow_an_autonomous_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let child = managed_cell(&app, "child", Some("parent")).await;
        child.data.lock().await.snapshot["labels"]["paseo.parent-server-id"] = json!("remote");
        let started = manager
            .send(
                &owner,
                "child",
                json!({"prompt":"withhold synthetic user message until interrupted",
                    "initialPrompt":true, "delegationId":"remote-run"}),
            )
            .await?;
        let stop = json!({"expectedDelegation":{
            "parentAgentId":"parent", "parentServerId":"remote", "id":"remote-run"
        }});
        assert_eq!(
            manager
                .control(&owner, "child", "cancel", stop.clone())
                .await?["status"],
            "settled"
        );
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnId"],
            started["turnId"]
        );
        manager
            .apply_event(
                "child",
                &child,
                json!({"type":"turn_started","turnId":"autonomous","provider":"mock"}),
                false,
            )
            .await?;
        let nested = managed_cell(&app, "nested", Some("child")).await;
        assert_eq!(
            manager.control(&owner, "child", "cancel", stop).await?["status"],
            "superseded"
        );
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "autonomous"
        );
        assert_eq!(
            nested.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        for cell in [child, nested] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_does_not_cancel_replaced_or_detached_children() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let child = managed_cell(&app, "child", Some("parent")).await;
        let detached = managed_cell(&app, "detached", Some("parent")).await;
        let finished = managed_cell(&app, "finished", Some("parent")).await;
        let newer = managed_cell(&app, "newer", Some("finished")).await;
        let mut captured = Descendants::snapshot(manager, "parent").await?;
        captured.withdraw(manager, "parent").await;
        manager
            .apply_event(
                "child",
                &child,
                json!({
                    "type":"turn_completed","turnId":"live-turn","provider":"mock"
                }),
                false,
            )
            .await?;
        manager
            .apply_event(
                "child",
                &child,
                json!({
                    "type":"turn_started","turnId":"later-turn","provider":"mock"
                }),
                false,
            )
            .await?;
        detached.data.lock().await.snapshot["labels"] = json!({});
        for (kind, turn) in [
            ("turn_completed", "live-turn"),
            ("turn_started", "later-turn"),
            ("turn_completed", "later-turn"),
        ] {
            manager
                .apply_event(
                    "finished",
                    &finished,
                    json!({"type":kind,"turnId":turn,"provider":"mock"}),
                    false,
                )
                .await?;
        }
        captured.stop(manager).await?;
        assert_eq!(
            newer.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "later-turn"
        );
        assert_eq!(
            detached.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        for cell in [child, detached, finished, newer] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    async fn finish_wire_request(
        manager: &AgentManager,
        id: &str,
        options: Value,
        cancel: CancellationToken,
    ) -> Result<Option<Value>> {
        let (source, mut output) =
            crate::transport::RequestContext::attach(crate::transport::SourceConfig {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: "finish-session".into(),
                client_id: "finish-client".into(),
                capabilities: json!({"owned_subscriptions":true,"all_providers":true}),
                principal: json!({"id":"owner","kind":"owner"}),
                permissions: Arc::new(std::sync::RwLock::new(
                    ["workspace.read".to_owned()].into_iter().collect(),
                )),
                routed: true,
                app_version: None,
                cancel: cancel.clone(),
            });
        // Remote finish watches restore this subscription on every connection.
        let subscription = json!({
            "type":"agent.timeline.set_subscription.request",
            "requestId":"subscribe","agentIds":[id]
        });
        assert!(
            manager
                .handle(&source.for_request(subscription.clone()), &subscription)
                .await?
        );
        let frame = output.recv().await.unwrap();
        let crate::transport::OutboundFrame::Text(text) = &frame.frame else {
            panic!("expected subscription response");
        };
        let response: Value = serde_json::from_str(text)?;
        assert_eq!(
            response["message"]["type"],
            "agent.timeline.set_subscription.response"
        );

        let mut message = json!({
            "type":"wait_for_finish_request","requestId":"finish","agentId":id
        });
        merge(&mut message, &options);
        assert!(
            manager
                .handle(&source.for_request(message.clone()), &message)
                .await?
        );
        let mut response = None;
        loop {
            let frame = if cancel.is_cancelled() {
                match output.try_recv() {
                    Ok(frame) => frame,
                    Err(_) => break,
                }
            } else {
                output.recv().await.unwrap()
            };
            let crate::transport::OutboundFrame::Text(text) = &frame.frame else {
                panic!("expected finish response");
            };
            let message: Value = serde_json::from_str(text)?;
            if message["message"]["type"] == "wait_for_finish_response" {
                assert!(!cancel.is_cancelled(), "canceled request sent a response");
                response = Some(message["message"]["payload"].clone());
                assert_eq!(response.as_ref().unwrap()["requestId"], "finish");
                break;
            }
        }
        source.detach();
        Ok(response)
    }

    #[tokio::test]
    async fn finish_wait_reads_closed_persisted_results_after_recovery_and_reconnect() -> Result<()>
    {
        for status in ["closed", "error"] {
            for history in ["saved", "empty", "missing"] {
                let root = tempfile::tempdir()?;
                let home = root.path().join("home");
                let id = "00000000-0000-4000-8000-000000000052";
                let storage = AgentStorage::new(home.clone());
                storage.upsert(json!({
                    "id":id,"provider":"omp","cwd":root.path(),"config":{"model":"test/model"},
                    "internal":false,"lastStatus":status,"archivedAt":null,
                    "labels":{"paseo.parent-agent-id":"parent"},
                    "createdAt":"2026-10-24T00:00:00.000Z",
                    "updatedAt":"2026-10-31T00:00:00.000Z",
                    "lastActivityAt":"2026-10-31T00:00:00.000Z",
                    "requiresAttention":true,"attentionReason":"finished",
                    "lastError":if status == "error" { json!("Provider process exited") } else { Value::Null },
                    "persistence":{"provider":"omp","sessionId":"native","metadata":{"cwd":root.path()}}
                })).await?;
                let original = storage.get(id).await?.unwrap();
                let app = AppState::new(home.clone(), root.path().into(), std::env::current_exe()?);
                let manager = &app.agents;
                manager
                    .storage
                    .get_or_init(|| async { AgentStorage::new(home.clone()) })
                    .await;
                manager.restore_persisted_state().await?;
                // Like saved-history tests, no provider is configured: a resume
                // would fail instead of silently serving the stored result.
                assert!(app.providers.spec("omp").is_none());
                let path = manager.timeline_path(id)?;
                if history != "missing" {
                    let mut timeline = Timeline::new();
                    if history == "saved" {
                        timeline.append(
                            json!({"type":"assistant_message","text":"persisted final answer","messageId":"answer"}),
                            &json!({}),
                        );
                    }
                    timeline.persist(&path, id)?;
                }
                let before = manager.agent_snapshot(id).await?.unwrap();
                let mut events = manager.subscribe_events();
                // A recovered observer and a freshly reconnected observer both
                // use the real routed subscription + wire handler.
                for options in [json!({"timeoutMs":10_000}), json!({})] {
                    let response = tokio::time::timeout(
                        Duration::from_secs(10),
                        finish_wire_request(manager, id, options, CancellationToken::new()),
                    )
                    .await??
                    .unwrap();
                    assert_eq!(
                        response["status"],
                        if status == "error" { "error" } else { "idle" }
                    );
                    assert_eq!(response["final"], wire::snapshot_payload(&before));
                    assert_eq!(response["error"], original["lastError"]);
                    assert_eq!(
                        response["lastMessage"],
                        if history == "saved" {
                            json!("persisted final answer")
                        } else {
                            Value::Null
                        }
                    );
                    assert!(manager.session(id).await?.is_none());
                    assert!(manager.agents.read().await.is_empty());
                    assert!(
                        manager.lifecycle.lock().await.is_empty(),
                        "wait entered provider resume"
                    );
                    assert_eq!(manager.agent_snapshot(id).await?.unwrap(), before);
                    assert_eq!(
                        AgentStorage::new(home.clone()).get(id).await?.unwrap(),
                        original
                    );
                    assert!(matches!(
                        events.try_recv(),
                        Err(broadcast::error::TryRecvError::Empty)
                    ));
                }
                assert_eq!(path.exists(), history != "missing");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn archive_cascade_archives_healthy_child_when_sibling_write_fails() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let store = manager
            .storage
            .get_or_init(|| async { AgentStorage::new(app.home.clone()) })
            .await;
        for (id, cwd, labels) in [
            ("parent", "/parent", json!({})),
            (
                "healthy",
                "/healthy",
                json!({"paseo.parent-agent-id":"parent"}),
            ),
            (
                "blocked",
                "/blocked",
                json!({"paseo.parent-agent-id":"parent"}),
            ),
        ] {
            store
                .upsert(json!({
                    "id":id,"provider":"mock","cwd":cwd,"lastStatus":"closed","labels":labels,
                    "createdAt":"2026-10-24T00:00:00.000Z","updatedAt":"2026-10-31T00:00:00.000Z"
                }))
                .await?;
        }
        let path = app.home.join("agents/blocked/blocked.json");
        tokio::fs::rename(&path, path.with_extension("backup")).await?;
        tokio::fs::create_dir(&path).await?;
        app.automation.initialize().await?;

        let result = manager.archive(&json!({"kind":"owner"}), "parent").await?;
        let restarted = AgentStorage::new(app.home.clone());
        assert!(result["archivedAt"].is_string());
        assert!(restarted.get("healthy").await?.unwrap()["archivedAt"].is_string());
        assert!(store.get("blocked").await?.unwrap()["archivedAt"].is_null());
        app.automation.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn finish_wait_preserves_saved_history_read_errors() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(app.home.clone()) })
            .await;
        let id = "00000000-0000-4000-8000-000000000053";
        manager
            .storage()?
            .upsert(json!({
                "id":id,"provider":"omp","cwd":root.path(),"config":{},"lastStatus":"closed",
                "createdAt":"2026-10-24T00:00:00.000Z","updatedAt":"2026-10-31T00:00:00.000Z"
            }))
            .await?;
        let path = manager.timeline_path(id)?;
        tokio::fs::create_dir_all(path.parent().unwrap()).await?;
        tokio::fs::write(&path, b"not a sqlite database").await?;
        let response = finish_wire_request(manager, id, json!({}), CancellationToken::new())
            .await?
            .unwrap();
        assert_eq!(response["status"], "error");
        assert_eq!(response["final"]["status"], "closed");
        assert!(response["lastMessage"].is_null());
        assert!(manager.agents.read().await.is_empty());
        assert!(manager.lifecycle.lock().await.is_empty());
        assert_eq!(tokio::fs::read(path).await?, b"not a sqlite database");
        Ok(())
    }

    #[tokio::test]
    async fn finish_wait_preserves_start_permission_and_provider_failure_checkpoints() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000054";
        let cell = runtime::tests::staged_cell(&app, id).await;
        manager.release_event_stage(&cell).await?;
        manager
            .apply_event(
                id,
                &cell,
                json!({
                    "type":"turn_completed","provider":"mock","turnId":"live-turn"
                }),
                false,
            )
            .await?;
        let actor = json!({"kind":"owner"});
        let started = manager.wait(
            &actor,
            id,
            json!({"phase":"start"}),
            CancellationToken::new(),
        );
        tokio::pin!(started);
        assert!(futures_util::poll!(started.as_mut()).is_pending());
        manager
            .apply_event(
                id,
                &cell,
                json!({
                    "type":"turn_started","provider":"mock","turnId":"next-turn"
                }),
                false,
            )
            .await?;
        assert_eq!(started.await?["status"], "running");
        let finished = finish_wire_request(manager, id, json!({}), CancellationToken::new());
        tokio::pin!(finished);
        assert!(futures_util::poll!(finished.as_mut()).is_pending());
        let permission = json!({"id":"permission","kind":"tool","name":"shell"});
        manager.apply_event(id, &cell, json!({
            "type":"permission_requested","provider":"mock","turnId":"next-turn","request":permission
        }), false).await?;
        let checkpoint = finished.await?.unwrap();
        assert_eq!(checkpoint["status"], "permission");
        assert_eq!(
            checkpoint["final"]["pendingPermissions"],
            json!([permission])
        );
        assert!(checkpoint["error"].is_null());
        manager
            .apply_event(
                id,
                &cell,
                json!({
                    "type":"turn_failed","provider":"mock","turnId":"next-turn",
                    "sessionEnded":true,"error":"Provider process exited"
                }),
                false,
            )
            .await?;
        let failed = finish_wire_request(manager, id, json!({}), CancellationToken::new())
            .await?
            .unwrap();
        assert_eq!(failed["status"], "error");
        assert_eq!(failed["final"]["status"], "error");
        assert_eq!(failed["error"], "Provider process exited");
        assert!(manager.session(id).await?.is_none());
        assert!(manager.lifecycle.lock().await.is_empty());
        cell.cancel.cancel();
        cell.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[tokio::test]
    async fn finish_wait_keeps_queued_dispatch_inside_wire_timeout_and_cancellation() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        manager
            .receipts
            .get_or_init(|| async { MessageReceipts::new(app.home.clone()) })
            .await;
        let id = "00000000-0000-4000-8000-000000000055";
        let caller = "00000000-0000-4000-8000-000000000056";
        let cell = runtime::tests::staged_cell(&app, id).await;
        let sender = runtime::tests::staged_cell(&app, caller).await;
        manager.release_event_stage(&cell).await?;
        manager.release_event_stage(&sender).await?;
        manager
            .apply_event(
                id,
                &cell,
                json!({
                    "type":"turn_completed","provider":"mock","turnId":"live-turn"
                }),
                false,
            )
            .await?;
        let mutation = cell.mutation.lock().await;
        let queued = manager
            .send(
                &json!({"kind":"agent","agentId":caller}),
                id,
                json!({
                    "prompt":"queued prompt","messageId":"wait-queued","notifyOnFinish":false,
                    "activeTurnBehavior":"steer"
                }),
            )
            .await?;
        assert_eq!(queued["deliveryStatus"], "queued");
        tokio::time::pause();
        let wait = finish_wire_request(
            manager,
            id,
            json!({"timeoutMs":100}),
            CancellationToken::new(),
        );
        tokio::pin!(wait);
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(100)).await;
        let timed_out = wait.await?.unwrap();
        assert_eq!(timed_out["status"], "timeout");
        assert_eq!(timed_out["final"]["status"], "idle");
        assert!(timed_out["lastMessage"].is_null());
        let cancel = CancellationToken::new();
        let canceled = finish_wire_request(manager, id, json!({}), cancel.clone());
        tokio::pin!(canceled);
        assert!(futures_util::poll!(canceled.as_mut()).is_pending());
        cancel.cancel();
        assert!(canceled.await?.is_none());
        tokio::time::resume();
        let phase = manager.receipts()?.get(id, "wait-queued").await?["phase"].clone();
        assert!(
            matches!(phase.as_str(), Some("queued" | "preparing")),
            "{phase}"
        );
        assert_eq!(cell.data.lock().await.snapshot["status"], "idle");
        drop(mutation);
        manager.message_delivery.shutdown().await?;
        let phase = manager.receipts()?.get(id, "wait-queued").await?["phase"].clone();
        assert!(
            matches!(phase.as_str(), Some("submitted" | "accepted")),
            "{phase}"
        );
        cell.cancel.cancel();
        sender.cancel.cancel();
        cell.task.lock().await.take().unwrap().await?;
        sender.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_request_reports_provider_refusal_without_settling_the_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000051";
        let cell = runtime::tests::staged_cell_with_config(
            &app,
            id,
            json!({"featureValues":{"mockInterruptError":"Provider refused interruption"}}),
        )
        .await;
        manager.release_event_stage(&cell).await?;
        let (source, mut output) =
            crate::transport::RequestContext::attach(crate::transport::SourceConfig {
                id: "cancel-source".into(),
                session_id: "cancel-session".into(),
                client_id: "cancel-client".into(),
                capabilities: json!({"owned_subscriptions":true}),
                principal: json!({"id":"owner","kind":"owner"}),
                permissions: Arc::new(std::sync::RwLock::new(
                    ["workspace.write".to_owned()].into_iter().collect(),
                )),
                routed: false,
                app_version: None,
                cancel: CancellationToken::new(),
            });
        let message = json!({"type":"cancel_agent_request","requestId":"cancel","agentId":id});
        let request = source.for_request(message.clone());
        assert!(manager.handle(&request, &message).await?);
        let frame = output.recv().await.unwrap();
        let crate::transport::OutboundFrame::Text(text) = &frame.frame else {
            panic!("expected cancellation response");
        };
        let response: Value = serde_json::from_str(text)?;
        assert_eq!(response["message"]["type"], "cancel_agent_response");
        assert!(
            response["message"]["payload"]["error"]
                .as_str()
                .unwrap()
                .contains("Provider refused interruption")
        );
        {
            let data = cell.data.lock().await;
            assert_eq!(data.snapshot["lifecycle"], "running");
            assert_eq!(data.snapshot["activeTurnId"], "live-turn");
        }
        source.detach();
        cell.cancel.cancel();
        cell.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[test]
    fn continuation_identity_refuses_archived_and_replaced_provider_sessions() {
        let mut snapshot = json!({"provider":"omp","archivedAt":null,
            "persistence":{"sessionId":"native-one","nativeHandle":"/original.jsonl"}});
        let request = json!({"unarchive":false,"expectedPersistence":{
            "provider":"omp","sessionId":"native-one","nativeHandle":"/original.jsonl"}});
        validate_send_identity(&snapshot, &request).unwrap();
        snapshot["archivedAt"] = json!("2026-01-01T00:00:00Z");
        let error = validate_send_identity(&snapshot, &request).unwrap_err();
        assert!(
            !error
                .downcast_ref::<PromptDeliveryError>()
                .unwrap()
                .rejected
        );
        snapshot["archivedAt"] = Value::Null;
        for field in ["sessionId", "nativeHandle"] {
            let mut changed = snapshot.clone();
            changed["persistence"][field] = json!("replacement");
            let error = validate_send_identity(&changed, &request).unwrap_err();
            assert!(
                !error
                    .downcast_ref::<PromptDeliveryError>()
                    .unwrap()
                    .rejected
            );
        }
        snapshot["provider"] = json!("pi");
        assert!(validate_send_identity(&snapshot, &request).is_err());
    }

    #[tokio::test]
    async fn managed_interruption_receipt_replay_never_reinstalls_a_finish_watch() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        app.config
            .initialize_with_overrides(&json!({"listen":"127.0.0.1:0"}))
            .await?;
        app.transport.prepare().await?;
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000033";
        let parent = managed_cell(&app, "parent", None).await;
        let child = receipted_cell(&app, id).await;
        child.data.lock().await.snapshot["labels"] = json!({"paseo.parent-agent-id":"parent"});
        let actor = json!({"kind":"agent","agentId":"parent"});
        let input = json!({
            "prompt":"withhold synthetic user message until interrupted",
            "messageId":"original","notifyOnFinish":true
        });
        manager.send(&actor, id, input.clone()).await?;
        manager.message_delivery.shutdown().await?;
        assert!(manager.notifications.watches_local_child(id).await);
        manager
            .control(&json!({"kind":"owner"}), "parent", "cancel", json!({}))
            .await?;
        assert!(!manager.notifications.watches_local_child(id).await);
        let replay = manager.send(&actor, id, input).await?;
        assert_eq!(replay["receipt"]["phase"], "submitted");
        assert!(!manager.notifications.watches_local_child(id).await);
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        manager.notifications.shutdown().await?;
        for cell in [parent, child] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn queued_send_and_retry_return_while_recipient_delivery_is_blocked() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        manager
            .receipts
            .get_or_init(|| async { MessageReceipts::new(app.home.clone()) })
            .await;
        let id = "00000000-0000-4000-8000-000000000031";
        let caller = "00000000-0000-4000-8000-000000000032";
        let cell = runtime::tests::staged_cell(&app, id).await;
        let source = runtime::tests::staged_cell(&app, caller).await;
        manager.release_event_stage(&cell).await?;
        manager.release_event_stage(&source).await?;
        let mutation = cell.mutation.lock().await;
        let input = json!({
            "prompt":"queued prompt","messageId":"blocked-delivery",
            "notifyOnFinish":false,"activeTurnBehavior":"steer"
        });
        let actor = json!({"kind":"agent","agentId":caller});
        for _ in 0..2 {
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                manager.send(&actor, id, input.clone()),
            )
            .await??;
            assert_eq!(result["deliveryStatus"], "queued");
            assert_eq!(result["messageId"], "blocked-delivery");
            assert_eq!(result["status"], "running");
        }
        // The caller's canceled wait must leave both admission and delivery owned.
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(
            manager
                .message_delivery
                .wait_for_dispatch(id, cancel)
                .await
                .is_err()
        );
        manager
            .apply_event(
                id,
                &cell,
                json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}),
                false,
            )
            .await?;
        drop(mutation);
        tokio::time::timeout(Duration::from_secs(3), manager.message_delivery.shutdown()).await??;
        // Queue dispatch settled the durable receipt before shutdown drained it.
        let phase = manager.receipts()?.get(id, "blocked-delivery").await?["phase"].clone();
        assert!(
            matches!(phase.as_str(), Some("submitted" | "accepted")),
            "{phase}"
        );
        cell.cancel.cancel();
        source.cancel.cancel();
        if let Some(task) = cell.task.lock().await.take() {
            task.await?;
        }
        if let Some(task) = source.task.lock().await.take() {
            task.await?;
        }
        Ok(())
    }

    pub(in crate::agent) async fn receipted_cell(app: &Arc<AppState>, id: &str) -> Arc<AgentCell> {
        let manager = &app.agents;
        manager
            .storage
            .get_or_init(|| async { AgentStorage::new(app.home.clone()) })
            .await;
        manager
            .receipts
            .get_or_init(|| async { MessageReceipts::new(app.home.clone()) })
            .await;
        let cell = managed_cell(app, id, None).await;
        {
            let mut data = cell.data.lock().await;
            data.snapshot["internal"] = json!(false);
            data.snapshot["createdAt"] = json!(now());
            data.snapshot["cwd"] = json!(app.home.parent().unwrap());
        }
        cell
    }

    #[tokio::test]
    async fn fork_send_keeps_history_out_of_the_prompt_and_reuses_it_once() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000067";
        let cell = receipted_cell(&app, id).await;
        manager
            .apply_event(
                id,
                &cell,
                json!({"type":"turn_completed","turnId":"live-turn","provider":"mock"}),
                false,
            )
            .await?;
        let attachment = crate::activity::build_fork_context(&json!({"rows":[
            {"seq":1,"item":{"type":"assistant_message","text":"previous answer"}}
        ]}))?["attachment"]
            .take();
        let request =
            json!({"text":"continue here", "clientMessageId":"branch", "attachments":[attachment]});
        manager
            .send_immediate(&json!({"kind":"owner"}), id, request)
            .await?;
        manager.drain_events(&cell).await?;
        let items = manager.timeline_items(id).await?;
        let mut prompts = items.iter().filter(|item| item["type"] == "user_message");
        let prompt = prompts.next().unwrap();
        assert_eq!(prompt["text"], "continue here");
        assert_eq!(prompt["attachments"][0], attachment);
        assert!(prompts.next().is_none());
        assert_eq!(
            manager.timeline_prompts(id).await?["prompts"][0]["preview"],
            "continue here"
        );
        let next = manager.fork_context(id, &json!({})).await?;
        let context = next["attachment"]["text"].as_str().unwrap();
        assert!(context.contains("[Assistant] previous answer\n[User] continue here"));
        assert_eq!(context.matches("<chat-history-summary>").count(), 1);
        manager.teardown_cell(id, &cell).await?;
        let saved = Timeline::open_saved(&manager.timeline_path(id)?, id)?;
        assert_eq!(
            saved.submitted_user_message("branch")?.unwrap()["item"]["text"],
            "continue here"
        );
        Ok(())
    }

    #[tokio::test]
    async fn managed_interruption_unloaded_parent_still_requires_its_last_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let id = "00000000-0000-4000-8000-000000000034";
        let parent = receipted_cell(&app, id).await;
        manager
            .apply_event(
                id,
                &parent,
                json!({"type":"turn_completed","turnId":"live-turn","provider":"mock"}),
                false,
            )
            .await?;
        manager.teardown_cell(id, &parent).await?;
        let child = managed_cell(&app, "child", Some(id)).await;
        assert!(
            manager
                .control(&owner, id, "cancel", json!({"expectedTurnId":null}))
                .await
                .is_err()
        );
        assert_eq!(
            child.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        manager
            .control(&owner, id, "cancel", json!({"expectedTurnId":"live-turn"}))
            .await?;
        assert_eq!(
            child.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        assert!(manager.session(id).await?.is_none());
        child.cancel.cancel();
        child.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[tokio::test]
    async fn delayed_stop_cannot_reach_a_replacement_or_its_descendants() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let id = "00000000-0000-4000-8000-000000000053";
        let parent = receipted_cell(&app, id).await;
        let manager = &app.agents;
        let owner = json!({"kind":"owner"});
        let send = |mid: &str| {
            json!({"messageId":mid,
            "text":"withhold synthetic user message until interrupted","activeTurnBehavior":"interrupt"})
        };
        let first = manager.send(&owner, id, send("mobile")).await?;
        let delayed = json!({"expectedTurnId":first["turnId"],"expectedMessageId":"mobile"});
        let next = manager.send(&owner, id, send("desktop")).await?;
        let steer = manager
            .send(
                &owner,
                id,
                json!({
                    "messageId":"mobile-steer","text":"revise","activeTurnBehavior":"steer"
                }),
            )
            .await?;
        assert_eq!(steer["receipt"]["correlation"]["turnId"], next["turnId"]);
        let child = managed_cell(&app, "child", Some(id)).await;
        let grandchild = managed_cell(&app, "grandchild", Some("child")).await;
        let independent = managed_cell(&app, "independent", None).await;
        for stop in [
            delayed.clone(),
            json!({"expectedTurnId":null}),
            json!({"expectedMessageId":"unknown"}),
            json!({"expectedTurnId":first["turnId"],"expectedMessageId":"mobile-steer"}),
        ] {
            let err = manager
                .control(&owner, id, "cancel", stop)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Nothing was stopped"));
            assert_eq!(
                parent.data.lock().await.snapshot["activeTurnId"],
                next["turnId"]
            );
            for cell in [&child, &grandchild, &independent] {
                assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], "live-turn");
            }
        }
        // The desktop can stop its own send before the new snapshot reaches it.
        manager
            .control(
                &owner,
                id,
                "cancel",
                json!({
                    "expectedTurnId":first["turnId"],"expectedMessageId":"desktop"
                }),
            )
            .await?;
        for cell in [&parent, &child, &grandchild] {
            assert_eq!(
                cell.data.lock().await.snapshot["lastTurnOutcome"],
                "turn_canceled"
            );
        }
        assert_eq!(
            independent.data.lock().await.snapshot["activeTurnId"],
            "live-turn"
        );
        let idle = wire::snapshot_payload(&parent.data.lock().await.snapshot);
        assert_eq!(idle["lastTurnId"], next["turnId"]);
        let late = managed_cell(&app, "late", Some(id)).await;
        assert!(
            manager
                .control(&owner, id, "cancel", delayed)
                .await
                .is_err()
        );
        assert_eq!(late.data.lock().await.snapshot["activeTurnId"], "live-turn");
        manager
            .control(
                &owner,
                id,
                "cancel",
                json!({"expectedTurnId":idle["lastTurnId"]}),
            )
            .await?;
        assert_eq!(
            late.data.lock().await.snapshot["lastTurnOutcome"],
            "turn_canceled"
        );
        for cell in [parent, child, grandchild, independent, late] {
            cell.cancel.cancel();
            cell.task.lock().await.take().unwrap().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn buffered_steer_stop_and_prompt_apply_to_the_intended_turns() -> Result<()> {
        use crate::transport::{Admission, OutboundFrame};

        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let id = "00000000-0000-4000-8000-000000000042";
        let cell = receipted_cell(&app, id).await;
        let owner = json!({"kind":"owner"});
        let prompt = "withhold synthetic user message until interrupted";
        let first = app.agents.send(&owner, id, json!({"text":prompt})).await?;
        let (input, inbound) = mpsc::channel(8);
        let (outbound, mut output) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let blocked = cell.mutation.lock().await;
        for frame in [
            json!({"type":"hello","clientId":"burst","clientType":"cli","protocolVersion":1}),
            json!({"type":"session","message":{"type":"send_agent_message_request",
                "agentId":id,"requestId":"edit","messageId":"edit","text":"revise","activeTurnBehavior":"steer"}}),
            json!({"type":"session","message":{"type":"cancel_agent_request","agentId":id,
                "requestId":"stop","expectedTurnId":first["turnId"]}}),
            json!({"type":"session","message":{"type":"send_agent_message_request",
                "agentId":id,"requestId":"next","messageId":"next","text":prompt,"activeTurnBehavior":"steer"}}),
            json!({"type":"ping"}),
        ] {
            input.send(OutboundFrame::Text(frame.to_string())).await?;
        }
        let server = tokio::spawn({
            let app = app.clone();
            let cancel = cancel.clone();
            async move {
                app.transport
                    .run_channel(inbound, outbound, cancel, Admission::owner())
                    .await
            }
        });
        let mut blocked = Some(blocked);
        let mut replies = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while replies.len() < 3 {
                match output.recv().await.unwrap() {
                    OutboundFrame::Text(text) => {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        if frame["type"] == "pong" {
                            drop(blocked.take());
                        } else if frame["message"]["payload"]["requestId"].is_string() {
                            let payload = &frame["message"]["payload"];
                            assert!(payload["error"].is_null(), "{payload}");
                            replies.push(payload.clone());
                        }
                    }
                    OutboundFrame::Flush(ack) => ack.send(Ok(())).unwrap(),
                    _ => {}
                }
            }
        })
        .await?;
        assert_eq!(
            replies[0]["receipt"]["correlation"]["turnId"],
            first["turnId"]
        );
        assert_eq!(replies[0]["receipt"]["result"]["disposition"], "steered");
        assert_eq!(replies[1]["requestId"], "stop");
        assert!(replies[1]["agent"]["activeTurn"].is_null());
        let next = &replies[2]["receipt"]["correlation"]["turnId"];
        assert!(next.is_string() && *next != first["turnId"]);
        assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], *next);
        cancel.cancel();
        server.await??;
        app.agents.control(&owner, id, "cancel", json!({})).await?;
        cell.cancel.cancel();
        cell.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[tokio::test]
    async fn direct_send_dismissed_behind_running_work_never_dispatches() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let id = "00000000-0000-4000-8000-000000000041";
        let cell = receipted_cell(&app, id).await;
        // Another dispatch holds the agent; the new prompt waits behind it.
        let mutation = cell.mutation.lock().await;
        let sender = app.clone();
        let send = tokio::spawn(async move {
            sender
                .agents
                .send(
                    &json!({"kind":"owner"}),
                    id,
                    json!({"text":"replace it","messageId":"blocked","activeTurnBehavior":"interrupt"}),
                )
                .await
        });
        let receipts = manager.receipts()?;
        tokio::time::timeout(Duration::from_secs(3), async {
            while receipts.get(id, "blocked").await?["phase"] != "preparing" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        // Query and dismissal complete while the dispatch lock is still held.
        let dismissed =
            tokio::time::timeout(Duration::from_secs(1), receipts.dismiss(id, "blocked")).await??;
        assert_eq!(dismissed["dismissed"], true);
        drop(mutation);
        let error = tokio::time::timeout(Duration::from_secs(3), send)
            .await??
            .unwrap_err();
        assert_eq!(error.to_string(), "agent_request_dismissed");
        let receipt = &error.downcast_ref::<SendReceiptError>().unwrap().receipt;
        assert_eq!(receipt["phase"], "not_delivered");
        assert_eq!(receipt["mayHaveExecuted"], false);
        // The running turn was neither interrupted nor replaced.
        assert_eq!(cell.data.lock().await.snapshot["activeTurnId"], "live-turn");
        // Once idle, a fresh identity starts a turn; its retry replays the
        // recorded result without a second provider prompt.
        manager
            .apply_event(
                id,
                &cell,
                json!({"type":"turn_completed","provider":"mock","turnId":"live-turn"}),
                false,
            )
            .await?;
        let input = json!({"text":"start it","messageId":"start","activeTurnBehavior":"interrupt"});
        let started = manager
            .send(&json!({"kind":"owner"}), id, input.clone())
            .await?;
        assert_eq!(started["disposition"], "turn_started");
        assert_eq!(started["receipt"]["phase"], "submitted");
        assert_eq!(
            started["receipt"]["correlation"]["turnId"],
            started["turnId"]
        );
        // The mock provider exposes no separate native acknowledgement.
        assert_eq!(
            started["receipt"]["correlation"]["acknowledgementPending"],
            false
        );
        let replayed = manager.send(&json!({"kind":"owner"}), id, input).await?;
        assert_eq!(replayed["deduplicated"], true);
        assert_eq!(replayed["turnId"], started["turnId"]);
        assert_eq!(
            replayed["receipt"]["revision"],
            started["receipt"]["revision"]
        );
        cell.cancel.cancel();
        if let Some(task) = cell.task.lock().await.take() {
            task.await?;
        }
        Ok(())
    }
}
