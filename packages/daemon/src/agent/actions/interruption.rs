use super::*;

/// Runtime identity, not persisted session identity. A steer stays on the same
/// provider turn, but operator takeover must invalidate an ancestor's Stop.
#[derive(Default)]
pub(in crate::agent) struct ManagedWork {
    revision: u64,
    independent: bool,
    delegation: Option<DelegatedTurn>,
    pub(super) workflow: Option<CancellationToken>,
}

pub(super) enum ManagedStop {
    Linked(String),
    Workflow,
}

struct DelegatedTurn {
    id: String,
    turn: String,
}

impl ManagedWork {
    pub(super) fn started(&mut self, input: &Value, operator: bool, turn: &str) {
        if let Some(previous) = self.workflow.take() {
            previous.cancel();
        }
        if !operator && input["workflowStep"] == true {
            self.workflow = Some(CancellationToken::new());
        }
        self.revision += 1;
        self.independent =
            input["initialPrompt"] != true && (operator || !input["delegationId"].is_string());
        self.delegation = text(input, "delegationId")
            .filter(|_| !self.independent)
            .map(|id| DelegatedTurn {
                id: id.to_owned(),
                turn: turn.to_owned(),
            });
    }

    pub(super) fn steered(&mut self, input: &Value, operator: bool, turn: Option<&str>) {
        if operator {
            self.revision += 1;
            self.independent = true;
            self.delegation = None;
            if let Some(workflow) = self.workflow.take() {
                workflow.cancel();
            }
        } else if !self.independent
            && input["delegationId"].is_string()
            && let Some(turn) = turn
        {
            // A message from the parent cannot reclaim an operator's turn.
            self.started(input, false, turn);
        }
    }

    fn delegated(&self, snapshot: &Value, id: &str) -> bool {
        self.delegation
            .as_ref()
            .is_some_and(|work| work.id == id && stop_turn(snapshot) == Some(work.turn.as_str()))
    }
}

struct CapturedRun {
    cell: Arc<AgentCell>,
    turn: Option<String>,
    revision: u64,
}

impl CapturedRun {
    fn new(cell: &Arc<AgentCell>, data: &AgentData) -> Self {
        Self {
            cell: cell.clone(),
            turn: stop_turn(&data.snapshot).map(str::to_owned),
            revision: data.work.revision,
        }
    }

    fn current(&self, data: &AgentData) -> bool {
        self.revision == data.work.revision && stop_turn(&data.snapshot) == self.turn.as_deref()
    }
}

pub(super) fn stop_turn(snapshot: &Value) -> Option<&str> {
    text(snapshot, "activeTurnId").or_else(|| text(snapshot, "lastTurnId"))
}

pub(super) fn parent<'a>(snapshot: &'a Value, local: Option<&str>) -> Option<&'a str> {
    if !snapshot["archivedAt"].is_null() {
        return None;
    }
    let labels = &snapshot["labels"];
    if let Some(server) = text(labels, "paseo.parent-server-id")
        && Some(server) != local
    {
        return None;
    }
    text(labels, "paseo.parent-agent-id")
}

/// Capture the tree before asking any provider to interrupt. Never recursively
/// acquire an agent lane: labels can form cycles and detach uses the same lane.
pub(in crate::agent) struct Descendants {
    local_server: Option<String>,
    children: HashMap<String, HashMap<String, Option<CapturedRun>>>,
    pending: VecDeque<(String, Option<String>)>,
    remote: Vec<(String, notifications::RemoteChild)>,
    withdrawal_error: Option<anyhow::Error>,
}

impl Descendants {
    pub(super) async fn snapshot(manager: &AgentManager, root: &str) -> Result<Self> {
        let identity = manager.app()?.transport.identity();
        let local_server = text(&identity, "serverId").map(str::to_owned);
        let cells: Vec<_> = manager.agents.read().await.values().cloned().collect();
        let mut children = HashMap::<String, HashMap<String, Option<CapturedRun>>>::new();
        let mut seen = HashSet::from([root.to_owned()]);
        for cell in cells {
            let data = cell.data.lock().await;
            let id = required(&data.snapshot, "id")?;
            if seen.insert(id.to_owned())
                && !data.work.independent
                && data
                    .work
                    .delegation
                    .as_ref()
                    .is_none_or(|work| stop_turn(&data.snapshot) == Some(work.turn.as_str()))
                && let Some(owner) = parent(&data.snapshot, local_server.as_deref())
            {
                children
                    .entry(owner.to_owned())
                    .or_default()
                    .insert(id.to_owned(), Some(CapturedRun::new(&cell, &data)));
            }
        }
        if let Some(storage) = manager.storage.get() {
            let mut links = manager.notifications.delegation_links().await;
            links.extend(children.keys().cloned());
            while let Some(id) = links.pop() {
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(snapshot) = storage.get(&id).await?
                    && let Some(owner) = parent(&snapshot, local_server.as_deref())
                {
                    children
                        .entry(owner.to_owned())
                        .or_default()
                        .insert(id, None);
                    links.push(owner.to_owned());
                }
            }
        }
        Ok(Self {
            local_server,
            children,
            pending: VecDeque::new(),
            remote: Vec::new(),
            withdrawal_error: None,
        })
    }

    pub(super) async fn withdraw(&mut self, manager: &AgentManager, owner: &str) {
        let mut ids = self
            .children
            .get(owner)
            .map(|group| group.keys().cloned().collect())
            .unwrap_or_default();
        let (delegation, remote, persisted) = manager.notifications.withdraw(owner, &mut ids).await;
        if let Err(error) = persisted {
            self.withdrawal_error.get_or_insert(error);
        }
        if !ids.is_empty() {
            let group = self.children.entry(owner.to_owned()).or_default();
            for child in ids {
                manager
                    .message_delivery
                    .withdraw(owner, &child, None, None)
                    .await;
                manager
                    .message_delivery
                    .withdraw(&child, owner, None, delegation.as_deref())
                    .await;
                group.entry(child).or_insert(None);
            }
        }
        for target in remote {
            manager
                .message_delivery
                .withdraw(owner, &target.child, Some(&target.server), None)
                .await;
            self.remote.push((owner.to_owned(), target));
        }
        self.pending.push_back((owner.to_owned(), delegation));
    }

    async fn stop_child(
        &mut self,
        manager: &AgentManager,
        owner: &str,
        child: &str,
        delegation: Option<&str>,
        run: Option<CapturedRun>,
    ) -> Result<()> {
        let lane = manager.lane(child).await;
        let _lane = lane.lock().await;
        let cell = manager.agents.read().await.get(child).cloned();
        let Some(cell) = cell else {
            if run.is_none()
                && let Some(storage) = manager.storage.get()
                && let Some(snapshot) = storage.get(child).await?
                && parent(&snapshot, self.local_server.as_deref()) == Some(owner)
            {
                self.withdraw(manager, child).await;
            }
            return Ok(());
        };
        let _mutation = cell.mutation.lock().await;
        if !cell.owner_ended.is_cancelled() {
            manager.drain_events(&cell).await?;
        }
        let live = {
            let data = cell.data.lock().await;
            let captured = run
                .as_ref()
                .is_some_and(|run| Arc::ptr_eq(&cell, &run.cell) && run.current(&data));
            // A late start has no captured run. Only the retired delegation
            // and the exact turn it started can authorize cancellation.
            let admitted = delegation.is_some_and(|id| data.work.delegated(&data.snapshot, id));
            if (!captured && !admitted)
                || data.work.independent
                || parent(&data.snapshot, self.local_server.as_deref()) != Some(owner)
            {
                return Ok(());
            }
            data.session.is_some() && !data.owner_ended
        };
        let result = if live {
            manager.interrupt_work(child, &cell, true).await.map(|_| ())
        } else {
            Ok(())
        };
        self.withdraw(manager, child).await;
        result
    }

    pub(super) async fn stop(mut self, manager: &AgentManager) -> Result<()> {
        let mut failure = None;
        let mut visited = HashSet::new();
        while let Some((owner, delegation)) = self.pending.pop_front() {
            visited.insert(owner.clone());
            if let Some(group) = self.children.remove(&owner) {
                for (child, run) in group {
                    if visited.contains(&child) {
                        continue;
                    }
                    if let Err(error) = self
                        .stop_child(manager, &owner, &child, delegation.as_deref(), run)
                        .await
                    {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        for (owner, target) in self.remote {
            if let Err(error) = manager
                .stop_remote_delegation(&owner, &target.server, &target.child, &target.delegation)
                .await
            {
                failure.get_or_insert(error);
            }
        }
        match failure.or(self.withdrawal_error) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl AgentManager {
    pub(crate) async fn stop_remote_delegation(
        &self,
        caller: &str,
        server: &str,
        child: &str,
        delegation: &str,
    ) -> Result<()> {
        let app = self.app()?;
        let local = app.transport.identity();
        let origin = required(&local, "serverId")?;
        let client = app
            .transport
            .hosts
            .tool_client(server, app.cancel.child_token())
            .await?;
        let result = async {
            if client.features().get("qualifiedDelegationStop") != Some(&Value::Bool(true)) {
                bail!("Update host {server} to stop delegated work safely");
            }
            let response = client.request(json!({
                "type":"cancel_agent_request", "agentId":child,
                "expectedDelegation":{"parentAgentId":caller,"parentServerId":origin,"id":delegation}
            }), "cancel_agent_response").await?;
            let payload = &response["payload"];
            if let Some(error) = text(payload, "error") {
                bail!("Failed to stop child {child} on {server}: {error}");
            }
            if payload["agentId"] != child {
                bail!("Missing cancellation acknowledgement for {child} on {server}");
            }
            Ok(())
        }.await;
        let closed = client.close().await;
        result.and(closed)
    }

    /// A workflow's cancellation authority ends at detach, replacement, or a
    /// direct operator steer (which keeps the same provider turn ID).
    pub(in crate::agent) async fn stop_managed_turn(
        &self,
        actor: &Value,
        id: &str,
        parent: &str,
        target: &Value,
    ) -> Result<bool> {
        let _resident = self.keep_runtime(id).await;
        self.authorize(actor, id).await?;
        let reply = self
            .stop_user_work(id, target, Some(ManagedStop::Linked(parent.to_owned())))
            .await?;
        Ok(reply["status"] != "superseded")
    }

    pub(super) async fn stop_user_work(
        &self,
        id: &str,
        input: &Value,
        managed: Option<ManagedStop>,
    ) -> Result<Value> {
        let expected = input.get("expectedDelegation").cloned();
        let expected_turn = input.get("expectedTurnId").cloned();
        let message = text(input, "expectedMessageId").map(str::to_owned);
        let scoped = expected_turn.is_some() || message.is_some();
        if expected.is_some() && scoped {
            bail!("Cannot combine delegated and foreground stop targets");
        }
        // Capture after earlier direct input has committed, not while it is
        // changing the work revision. Host-to-host stops carry their own
        // delegation fence and must not wait on another host's prompt queue.
        let order = if expected.is_none() {
            Some(self.prompt_order.lock(id).await)
        } else {
            None
        };
        let cell = if expected.is_none() {
            self.agents.read().await.get(id).cloned()
        } else {
            None
        };
        let run = if let Some(cell) = cell {
            let data = cell.data.lock().await;
            Some(CapturedRun::new(&cell, &data))
        } else {
            None
        };
        let manager = self.app()?.agents.clone();
        let id = id.to_owned();
        // Once admitted, a lost response connection must not abandon a Stop.
        tokio::spawn(async move {
            let _order = order;
            let lane = manager.lane(&id).await;
            let lane = lane.lock().await;
            let current = manager.agents.read().await.get(&id).cloned();
            let mutation = match (&current, &run) {
                (Some(cell), _) if expected.is_some() => Some(cell.mutation.lock().await),
                (Some(cell), Some(run)) if Arc::ptr_eq(cell, &run.cell) => {
                    Some(cell.mutation.lock().await)
                }
                (None, None) => None,
                _ if scoped => bail!("Agent session changed. Nothing was stopped."),
                _ => return Ok(json!({"status":"superseded"})),
            };
            // A local start can cross the wire before its turn is visible.
            // A steer into someone else's turn must not extend the target.
            let observed = expected_turn.as_ref().map(Value::as_str);
            let mut sent = None;
            if let Some(message) = message
                && run
                    .as_ref()
                    .is_none_or(|run| observed != Some(run.turn.as_deref()))
            {
                let mut receipt = manager.receipts()?.get(&id, &message).await?;
                if receipt["correlation"]["delivery"] == "start" {
                    sent = Some(receipt["correlation"]["turnId"].take());
                }
            }
            let matches_turn = |snapshot: &Value| {
                let turn = stop_turn(snapshot);
                observed == Some(turn)
                    || sent
                        .as_ref()
                        .is_some_and(|id| id.is_string() && id.as_str() == turn)
            };
            let mut children = Descendants::snapshot(&manager, &id).await?;
            let live = if let Some(cell) = &current {
                if !cell.owner_ended.is_cancelled() {
                    manager.drain_events(cell).await?;
                }
                let data = cell.data.lock().await;
                let owned = match &managed {
                    Some(ManagedStop::Linked(owner)) => {
                        !data.work.independent
                            && parent(&data.snapshot, children.local_server.as_deref())
                                == Some(owner.as_str())
                            && matches_turn(&data.snapshot)
                    }
                    Some(ManagedStop::Workflow) => {
                        data.work.workflow.is_some() && (!scoped || matches_turn(&data.snapshot))
                    }
                    None => true,
                };
                if !owned {
                    return Ok(json!({"status":"superseded"}));
                }
                if run.as_ref().is_some_and(|run| !run.current(&data)) {
                    if scoped {
                        bail!("Agent work changed. Nothing was stopped.");
                    }
                    return Ok(json!({"status":"superseded"}));
                }
                // Compare under the replacement lock before withdrawing any
                // notification or touching the descendants of a newer turn.
                if scoped && !matches_turn(&data.snapshot) {
                    bail!("The active turn changed. Nothing was stopped.");
                }
                data.session.is_some() && !data.owner_ended
            } else {
                if managed.is_some() {
                    return Ok(json!({"status":"not_running"}));
                }
                if scoped {
                    let snapshot = manager
                        .agent_snapshot(&id)
                        .await?
                        .context("Agent not found")?;
                    if !matches_turn(&snapshot) {
                        bail!("Agent session changed. Nothing was stopped.");
                    }
                }
                false
            };
            if let Some(expected) = &expected {
                let owner = required(expected, "parentAgentId")?;
                let server = required(expected, "parentServerId")?;
                let delegation = required(expected, "id")?;
                let snapshot = manager
                    .agent_snapshot(&id)
                    .await?
                    .context("Child no longer exists")?;
                if parent(&snapshot, Some(server)) != Some(owner)
                    || snapshot["labels"]["paseo.parent-server-id"] != server
                {
                    return Ok(json!({"status":"detached"}));
                }
                manager
                    .message_delivery
                    .withdraw(&id, owner, Some(server), Some(delegation))
                    .await;
                let Some(cell) = current.as_ref() else {
                    return Ok(json!({"status":"not_running"}));
                };
                let data = cell.data.lock().await;
                if data.work.independent || !data.work.delegated(&data.snapshot, delegation) {
                    return Ok(json!({"status":"superseded"}));
                }
            }
            // Never cancel a pending automatic run on a stale or delegated Stop.
            // A confirmed operator Stop also covers gaps between worker turns.
            if managed.is_none() && expected.is_none() {
                manager.verification.stop_parent(&id);
                manager.decisions.stop_parent(&id).await;
            }
            let result = if let Some(cell) = current.as_ref().filter(|_| live) {
                manager.interrupt_work(&id, cell, true).await
            } else {
                Ok(json!({"status":"not_running"}))
            };
            // Close the delegation after the provider stops launching work,
            // before releasing the recipient lock or admitting the next turn.
            children.withdraw(&manager, &id).await;
            drop(mutation);
            drop(lane);
            let stopped = children.stop(&manager).await;
            let result = result?;
            stopped?;
            Ok(result)
        })
        .await?
    }
}
