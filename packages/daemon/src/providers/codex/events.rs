use super::{
    permissions, projection,
    session::{CodexSession, State},
};
use anyhow::{Result, bail};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque, hash_map::Entry};

#[derive(Default)]
pub(super) struct LiveTurnItems {
    id: String,
    mcp_calls: HashMap<String, (String, Option<String>)>,
    // A None value is a completed item; a late delta must not reopen it.
    plan_previews: HashMap<String, Option<String>>,
    plan_explanation: Option<String>,
    moderation_noticed: bool,
    buffer_responses: bool,
}

impl LiveTurnItems {
    fn get<'a>(state: &'a mut State, child: Option<&str>, turn_id: &Value) -> Option<&'a mut Self> {
        state
            .live_items
            .get_mut(child.unwrap_or(""))
            .filter(|turn| turn_id.as_str() == Some(turn.id.as_str()))
    }

    fn cancel_previews(self, child: Option<&str>, events: &mut Vec<Value>) {
        events.extend(
            self.plan_previews.into_iter().filter_map(|(id, text)| {
                Some(timeline(child, plan_preview(&id, &text?, "canceled")))
            }),
        );
    }
}

impl State {
    pub(super) fn live_child_turn(&self, params: &Value) -> bool {
        let Some(thread) = params["threadId"].as_str() else {
            return false;
        };
        self.thread.as_deref() != Some(thread)
            && self
                .children
                .get(thread)
                .is_some_and(|child| child["status"] == "running")
            && self
                .live_items
                .get(thread)
                .is_some_and(|turn| params["turnId"] == turn.id)
    }

    pub(super) fn cancel_foreground(
        &mut self,
        provider: &str,
        events: &mut Vec<Value>,
    ) -> Result<()> {
        if let Some(native) = self.native_turn.take() {
            let thread = self.thread.as_deref();
            self.pending.retain(|_, pending| {
                pending.params["threadId"].as_str() != thread || pending.params["turnId"] != native
            });
            self.interrupted.insert(native);
        }
        if let Some(items) = self.live_items.remove("") {
            items.cancel_previews(None, events);
        }
        for _ in self.compactions.drain() {
            events
                .push(json!({"type":"timeline","item":{"type":"compaction","status":"completed"}}));
        }
        for request in self.async_questions.pending(provider) {
            if let Some(id) = request["id"].as_str() {
                let resolution = json!({"behavior":"deny","message":"Interrupted"});
                let prepared = self.async_questions.prepare_response(id, &resolution)?;
                let item = self.async_questions.complete(prepared)?;
                events.push(json!({"type":"timeline","item":item}));
                events.push(
                    json!({"type":"permission_resolved","requestId":id,"resolution":resolution}),
                );
            }
        }
        self.finish_foreground(
            json!({"type":"turn_canceled","reason":"interrupted"}),
            events,
        );
        Ok(())
    }

    fn finish_foreground(&mut self, terminal: Value, events: &mut Vec<Value>) {
        events.push(terminal);
        if let Some(turn) = self.foreground.take() {
            for event in events {
                if event.get("turnId").is_none() {
                    event["turnId"] = json!(turn);
                }
            }
        }
        self.native_turn = None;
        self.client_message = None;
        self.last_plan = None;
        self.text.clear();
        self.outputs.clear();
    }
}

// Orphaned child notifications replay after the spawn, with the original
// frame's delta and source identity even for legacy event translations.
#[derive(Default)]
pub(super) struct Notification {
    method: String,
    params: Value,
    source_id: Option<String>,
    delta: bool,
    exec_end: bool,
}

impl CodexSession {
    pub(super) async fn handle_frame(&self, mut frame: Value) -> Result<()> {
        let _frames = self.frame_gate.lock().await;
        let Some(Value::String(method)) = frame.get_mut("method").map(Value::take) else {
            bail!("Codex notification is missing its method")
        };
        let params = frame.get_mut("params").map(Value::take).unwrap_or_default();
        if let Some(id) = frame.get_mut("id").map(Value::take) {
            if !(id.is_string() || id.is_i64()) {
                return self
                    .client
                    .reject(id, "Codex server request IDs must be strings or integers")
                    .await;
            }
            let pending = match permissions::request(&self.spec.id, id.clone(), &method, params) {
                Ok(pending) => pending,
                Err(error) => return self.client.reject(id, &error.to_string()).await,
            };
            let interrupted = {
                let s = self.state.lock().unwrap();
                pending.params["threadId"].as_str() == s.thread.as_deref()
                    && pending.params["turnId"]
                        .as_str()
                        .is_some_and(|turn| s.interrupted.contains(turn))
            };
            if interrupted {
                return self.client.reply(id, permissions::deny(&pending)).await;
            }
            let question = matches!(
                pending.method.as_str(),
                "item/tool/requestUserInput" | "tool/requestUserInput"
            );
            let question_item = if question {
                Some(permissions::question_timeline(&pending, None)?)
            } else {
                None
            };
            let mut event = json!({"type":"permission_requested"});
            event["request"] = pending.request.clone();
            self.state
                .lock()
                .unwrap()
                .pending
                .insert(pending.id.clone(), pending);
            if let Some(item) = question_item {
                self.emit(timeline(None, item)).await?;
            }
            return self.emit(event).await;
        }
        let Some(first) = Notification::new(method, params) else {
            self.changed.notify_waiters();
            return Ok(());
        };
        let mut queue = VecDeque::new();
        let mut next = Some(first);
        while let Some(mut notification) = next {
            let mut events = self.notification(&mut notification, &mut queue)?;
            if events
                .iter()
                .any(|event| event["type"] == "provider_subagent")
            {
                let updates = Self::aggregate(
                    &mut self.state.lock().unwrap(),
                    &events,
                    notification.source_id.as_deref(),
                    notification.delta,
                )?;
                events.extend(updates);
            }
            self.changed.notify_waiters();
            for event in events {
                self.emit(event).await?;
            }
            next = queue.pop_front();
        }
        Ok(())
    }
}

impl Notification {
    fn new(mut method: String, mut params: Value) -> Option<Self> {
        let source_id = params["itemId"]
            .as_str()
            .or_else(|| params["item"]["id"].as_str())
            .map(str::to_owned);
        let delta = method.ends_with("/delta") || method.ends_with("TextDelta");
        let exec_end = method == "codex/event/exec_command_end";
        if method.starts_with("codex/event/") {
            let message = params.get_mut("msg").map(Value::take).unwrap_or_default();
            let thread = params
                .get("threadId")
                .or(params.get("thread_id"))
                .or(message.get("threadId"))
                .or(message.get("thread_id"))
                .cloned();
            let turn = params
                .get("turnId")
                .or(params.get("turn_id"))
                .or(message.get("turnId"))
                .or(message.get("turn_id"))
                .cloned();
            params = message;
            if !params.is_object() {
                params = json!({});
            }
            if let Some(thread) = thread {
                params["threadId"] = thread;
            }
            if let Some(turn) = turn {
                params["turnId"] = turn;
            }
            match method.as_str() {
                "codex/event/task_complete" => {
                    method = "turn/completed".into();
                    params["turn"] = json!({"id":params["turnId"],"status":"completed"});
                }
                "codex/event/turn_aborted" => {
                    method = "turn/completed".into();
                    params["turn"] = json!({"id":params["turnId"],"status":"interrupted"});
                }
                "codex/event/item_started" | "codex/event/item_completed" => {
                    if projection::child_threads(&params["item"]).is_empty() {
                        return None;
                    }
                    method = if method.ends_with("item_started") {
                        "item/started"
                    } else {
                        "item/completed"
                    }
                    .into();
                }
                "codex/event/exec_command_begin" | "codex/event/exec_command_end" => {
                    let done = method.ends_with("_end");
                    let exit = params
                        .get("exit_code")
                        .or(params.get("exitCode"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let failed =
                        params["success"] == false || exit.as_i64().is_some_and(|n| n != 0);
                    let output = [
                        "aggregated_output",
                        "aggregatedOutput",
                        "formatted_output",
                        "stdout",
                    ]
                    .iter()
                    .find_map(|key| {
                        params
                            .get_mut(*key)
                            .filter(|v| !v.is_null())
                            .map(Value::take)
                    })
                    .unwrap_or(Value::Null);
                    method = if done {
                        "item/completed"
                    } else {
                        "item/started"
                    }
                    .into();
                    let mut item = json!({"type":"commandExecution","id":params["call_id"],
                        "command":params["command"],"cwd":params["cwd"],
                        "status":if done{if failed{"failed"}else{"completed"}}else{"inProgress"},
                        "exitCode":exit,"aggregatedOutput":null,"durationMs":params["duration_ms"],
                        "error":if failed{json!({"message":params["stderr"].as_str().unwrap_or("Command failed")})}else{Value::Null}});
                    item["aggregatedOutput"] = output;
                    params["item"] = item;
                }
                "codex/event/exec_command_output_delta" => {
                    method = "item/commandExecution/outputDelta".into();
                    params["itemId"] = params["call_id"].clone();
                    let chunk = params["chunk"]
                        .as_str()
                        .or(params["delta"].as_str())
                        .unwrap_or("");
                    let text = base64::engine::general_purpose::STANDARD
                        .decode(chunk)
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                        .unwrap_or_else(|| chunk.into());
                    params["delta"] = text.into();
                }
                "codex/event/patch_apply_begin" | "codex/event/patch_apply_end" => {
                    let done = method.ends_with("_end");
                    method = if done {
                        "item/completed"
                    } else {
                        "item/started"
                    }
                    .into();
                    let mut item = json!({"type":"fileChange","id":params["call_id"],
                        "changes":null,
                        "status":if done{if params["success"]==false{"failed"}else{"completed"}}else{"inProgress"},
                        "output":params["stdout"],
                        "error":if params["success"]==false{
                            json!({"message":params["stderr"].as_str().unwrap_or("Patch failed")})
                        }else{Value::Null}});
                    item["changes"] = params["changes"].take();
                    params["item"] = item;
                }
                "codex/event/turn_diff" => return None,
                "codex/event/thread_rolled_back" => method = "thread/rolledBack".into(),
                "codex/event/terminal_interaction" => {
                    method = "item/commandExecution/terminalInteraction".into();
                    params["itemId"] = params["call_id"].clone();
                    params["processId"] = match &params["process_id"] {
                        Value::Number(number) => json!(number.to_string()),
                        value => value.clone(),
                    };
                }
                _ => {}
            }
        }
        Some(Self {
            method,
            params,
            source_id,
            delta,
            exec_end,
        })
    }
}

impl CodexSession {
    fn notification(
        &self,
        notification: &mut Notification,
        replay: &mut VecDeque<Notification>,
    ) -> Result<Vec<Value>> {
        let method = &notification.method;
        let params = &mut notification.params;
        let mut s = self.state.lock().unwrap();
        let mut events = Vec::new();
        let child = params["threadId"]
            .as_str()
            .filter(|id| s.thread.as_deref() != Some(*id))
            .map(str::to_owned);
        // A stopped run's buffered frames must not acquire the replacement's
        // foreground ID. Moderation can still retract a previously shown reply.
        if child.is_none()
            && params["turnId"]
                .as_str()
                .or(params["turn"]["id"].as_str())
                .is_some_and(|turn| s.interrupted.contains(turn))
        {
            let correction = method == "item/completed"
                && projection::moderation_notice(&params["item"]).is_some();
            let child_update = matches!(method.as_str(), "item/started" | "item/completed")
                && !projection::child_threads(&params["item"]).is_empty();
            if !correction && !child_update {
                return Ok(events);
            }
        }
        if let Some(id) = &child
            && !s.children.contains_key(id)
        {
            if !matches!(
                method.as_str(),
                "psess/transportClosed" | "serverRequest/resolved" | "thread/started"
            ) {
                if s.orphan_events.len() >= 32 && !s.orphan_events.contains_key(id) {
                    bail!("Codex announced more than 32 unresolved child threads")
                }
                let pending = s.orphan_events.entry(id.clone()).or_default();
                if pending.len() >= 128 {
                    bail!("Codex child thread '{id}' exceeded 128 unassociated events")
                }
                pending.push_back(std::mem::take(notification));
                return Ok(events);
            } else if method == "thread/started" {
                return Ok(events);
            }
        }
        match method.as_str() {
            "error" => {
                let active = match &child {
                    Some(id) => s.children[id]["status"] == "running",
                    None => s.foreground.is_some() || s.native_turn.is_some(),
                };
                if let Some(item) = error_notification(params, active) {
                    events.push(timeline(child.as_deref(), item));
                }
            }
            "warning" | "guardianWarning" => {
                if let Some(message) = params["message"].as_str() {
                    events.push(timeline(
                        child.as_deref(),
                        projection::notice("warning", message),
                    ));
                }
            }
            "configWarning" | "deprecationNotice" => {
                if let Some(summary) = params["summary"].as_str() {
                    let level = if method == "configWarning" {
                        "warning"
                    } else {
                        "info"
                    };
                    let item = match params["details"].as_str().map(str::trim) {
                        Some(details) if !details.is_empty() => {
                            projection::notice(level, &format!("{summary}\n{details}"))
                        }
                        _ => projection::notice(level, summary),
                    };
                    events.push(timeline(child.as_deref(), item));
                }
            }
            "model/rerouted" => {
                if let (Some(from), Some(to)) =
                    (params["fromModel"].as_str(), params["toModel"].as_str())
                {
                    let message = match params["reason"].as_str() {
                        Some("highRiskCyberActivity") => {
                            format!(
                                "Codex switched models: {from} → {to} (high-risk cyber activity)"
                            )
                        }
                        Some(reason) => format!("Codex switched models: {from} → {to} ({reason})"),
                        None => format!("Codex switched models: {from} → {to}"),
                    };
                    events.push(timeline(
                        child.as_deref(),
                        projection::notice("info", &message),
                    ));
                }
            }
            "turn/moderationMetadata" => {
                // The schema leaves moderation metadata opaque. Do not display it or
                // infer that a response was blocked from the mere presence of metadata.
                let metadata = &params["metadata"];
                if !metadata.is_null()
                    && !metadata.as_object().is_some_and(|data| data.is_empty())
                    && let Some(turn) =
                        LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"])
                    && !std::mem::replace(&mut turn.moderation_noticed, true)
                {
                    events.push(timeline(
                        child.as_deref(),
                        projection::notice("info", "Codex reported response moderation."),
                    ));
                }
            }
            "model/safetyBuffering/updated" => {
                if params["showBufferingUi"] == true
                    && let Some(turn) =
                        LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"])
                    && !std::mem::replace(&mut turn.buffer_responses, true)
                {
                    events.push(timeline(
                        child.as_deref(),
                        projection::notice(
                            "info",
                            "Codex is checking its response before displaying it.",
                        ),
                    ));
                }
            }
            "psess/transportClosed" => {
                let active = s.foreground.is_some() || s.native_turn.is_some();
                for (thread, items) in s.live_items.drain() {
                    items.cancel_previews(
                        (!thread.is_empty()).then_some(thread.as_str()),
                        &mut events,
                    );
                }
                if !s.closed
                    && let Some(event) =
                        transport_close_event(params, active, s.foreground.as_deref())
                {
                    events.push(event);
                }
                let discarded: Vec<_> = s
                    .pending
                    .iter()
                    .filter(|(_, pending)| active || pending.method != "plan")
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in discarded {
                    if let Some(pending) = s.pending.remove(&id)
                        && pending.method == "plan"
                    {
                        let mut event = json!({"type":"timeline","item":permissions::plan_timeline(&pending,Some("canceled"))});
                        if let Some(turn) = pending.params["turnId"].as_str() {
                            event["turnId"] = json!(turn);
                        }
                        events.push(event);
                    }
                }
                s.foreground = None;
                s.native_turn = None;
                s.client_message = None;
            }
            "thread/started" => {
                if let Some(id) = params["thread"]["id"].as_str() {
                    if s.thread.is_none() {
                        s.thread = Some(id.into());
                    }
                    if s.thread.as_deref() == Some(id) {
                        events.push(json!({"type":"thread_started","sessionId":id}));
                    }
                }
            }
            "turn/started" => {
                if let Some(id) = params["turn"]["id"].as_str() {
                    let key = child.as_deref().unwrap_or("");
                    if s.live_items.get(key).is_some_and(|turn| turn.id == id) {
                        return Ok(events);
                    }
                    if let Some(previous) = s.live_items.insert(
                        key.into(),
                        LiveTurnItems {
                            id: id.into(),
                            ..LiveTurnItems::default()
                        },
                    ) {
                        previous.cancel_previews(child.as_deref(), &mut events);
                    }
                }
                if let Some(child) = &child {
                    events.push(subagent_status(&s, child, "running"));
                } else if let Some(id) = params["turn"]["id"].as_str() {
                    s.native_turn = Some(id.into());
                    s.text.clear();
                    s.outputs.clear();
                    s.completed.clear();
                    s.last_plan = None;
                    s.assistant_boundary = false;
                    s.completed_compactions = 0;
                    events.push(json!({"type":"turn_started"}));
                }
            }
            "turn/completed" => {
                let status = params["turn"]["status"].as_str().unwrap_or("completed");
                let live_key = child.as_deref().unwrap_or("");
                if s.live_items.get(live_key).is_some_and(|turn| {
                    params["turn"]["id"].as_str().is_none_or(|id| id == turn.id)
                }) && let Some(items) = s.live_items.remove(live_key)
                {
                    items.cancel_previews(child.as_deref(), &mut events);
                }
                if let Some(child) = &child {
                    events.push(subagent_status(
                        &s,
                        child,
                        match status {
                            "failed" => "failed",
                            "interrupted" => "canceled",
                            _ => "completed",
                        },
                    ));
                } else {
                    let native = params["turn"]["id"].as_str();
                    if native.is_some()
                        && s.native_turn
                            .as_deref()
                            .is_some_and(|id| Some(id) != native)
                    {
                        return Ok(events);
                    }
                    if s.native_turn.is_none() && s.foreground.is_none() {
                        return Ok(events);
                    }
                    if status == "interrupted" {
                        s.cancel_foreground(&self.spec.id, &mut events)?;
                        return Ok(events);
                    }
                    for _ in s.compactions.drain() {
                        events.push(json!({"type":"timeline","item":{"type":"compaction","status":"completed"}}));
                    }
                    if status == "completed"
                        && s.config["featureValues"]["plan_mode"] == true
                        && let Some((item_id, text)) = s.last_plan.take()
                    {
                        let previous: Vec<_> = s
                            .pending
                            .values()
                            .filter(|pending| pending.method == "plan")
                            .cloned()
                            .collect();
                        for pending in previous {
                            s.pending.remove(&pending.id);
                            let mut event = json!({"type":"timeline",
                                    "item":permissions::plan_timeline(&pending,Some("rejected"))});
                            if let Some(turn) = pending.params["turnId"].as_str() {
                                event["turnId"] = json!(turn);
                            }
                            events.push(event);
                            events.push(json!({"type":"permission_resolved","requestId":pending.id,
                                    "resolution":{"behavior":"deny","message":"Superseded by a newer plan"}}));
                        }
                        let id = format!("permission-{}", uuid::Uuid::new_v4());
                        let mut pending = permissions::plan(
                            &self.spec.id,
                            id.clone(),
                            &text,
                            s.foreground.as_deref(),
                        );
                        if let Some(item_id) = item_id {
                            pending.params["itemId"] = json!(item_id);
                        }
                        events.push(json!({"type":"timeline","item":permissions::plan_timeline(&pending,None)}));
                        events
                            .push(json!({"type":"permission_requested","request":pending.request}));
                        s.pending.insert(id, pending);
                    }
                    let event = if status == "failed" {
                        json!({"type":"turn_failed","error":params["turn"]["error"]["message"].as_str().unwrap_or("Codex turn failed")})
                    } else {
                        json!({"type":"turn_completed","usage":s.usage})
                    };
                    s.finish_foreground(event, &mut events);
                }
            }
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta" => {
                let reasoning = method != "item/agentMessage/delta";
                let key = format!(
                    "{}:{}",
                    params["threadId"].as_str().unwrap_or(""),
                    params["itemId"].as_str().unwrap_or("")
                );
                if !reasoning
                    && (s.withheld_responses.contains_key(&key)
                        || LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"])
                            .is_some_and(|turn| turn.buffer_responses))
                {
                    return Ok(events);
                }
                let delta = take_delta(params);
                let entry = s.text.entry(key);
                let first = matches!(entry, Entry::Vacant(_));
                entry.or_default().push_str(&delta);
                let mut item = if reasoning {
                    json!({"type":"reasoning"})
                } else {
                    json!({"type":"assistant_message","messageId":params["itemId"].as_str().unwrap_or("")})
                };
                item["text"] = if !reasoning && first && s.assistant_boundary && child.is_none() {
                    s.assistant_boundary = false;
                    format!("\n\n---\n\n{delta}").into()
                } else {
                    delta.into()
                };
                events.push(timeline(child.as_deref(), item));
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                let id = params["itemId"].as_str().unwrap_or("");
                let key = format!("{}:{id}", params["threadId"].as_str().unwrap_or(""));
                let delta = take_delta(params);
                match s.outputs.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert(delta);
                    }
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().push_str(&delta);
                    }
                }
            }
            "item/mcpToolCall/progress" => {
                if let (Some(id), Some(message)) =
                    (params["itemId"].as_str(), params["message"].as_str())
                    && !message.trim().is_empty()
                    && let Some(turn) =
                        LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"])
                    && let Some((name, previous)) = turn.mcp_calls.get_mut(id)
                    && previous.as_deref() != Some(message)
                {
                    // Do not copy the tool arguments or write progress into the result.
                    *previous = Some(message.into());
                    events.push(timeline(
                        child.as_deref(),
                        json!({"type":"tool_call","callId":id,
                        "name":name,"status":"running","metadata":{"progressMessage":message}}),
                    ));
                }
            }
            "item/plan/delta" => {
                if let (Some(id), Some(delta)) =
                    (params["itemId"].as_str(), params["delta"].as_str())
                    && !id.is_empty()
                    && !delta.is_empty()
                    && let Some(turn) =
                        LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"])
                {
                    let item = match turn.plan_previews.get_mut(id) {
                        Some(Some(text)) => {
                            text.push_str(delta);
                            plan_preview(id, text, "running")
                        }
                        Some(None) => return Ok(events),
                        None => {
                            turn.plan_previews.insert(id.into(), Some(delta.into()));
                            plan_preview(id, delta, "running")
                        }
                    };
                    events.push(timeline(child.as_deref(), item));
                }
            }
            "item/started" | "item/completed" => {
                let mut raw = params.get_mut("item").map(Value::take).unwrap_or_default();
                let id = raw["id"].as_str().unwrap_or("").to_owned();
                let kind = raw["type"].as_str().unwrap_or("").to_owned();
                let done = method == "item/completed";
                let key = format!("{}:{id}", params["threadId"].as_str().unwrap_or(""));
                let dedup = format!("{}:{key}", if done { "end" } else { "start" });
                if notification.exec_end {
                    if !s.completed.insert(format!("exec:{key}")) {
                        return Ok(events);
                    }
                    s.completed.insert(dedup);
                } else if !id.is_empty() && !s.completed.insert(dedup) {
                    return Ok(events);
                }
                let is_plan = matches!(kind.as_str(), "plan" | "Plan");
                let is_mcp = matches!(kind.as_str(), "mcpToolCall" | "McpToolCall");
                let mut had_progress = false;
                let mut plan_preview_text = None;
                if done
                    && (is_mcp || is_plan)
                    && let Some(turn) =
                        LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"])
                {
                    if is_mcp {
                        had_progress = turn
                            .mcp_calls
                            .remove(&id)
                            .is_some_and(|(_, message)| message.is_some());
                    } else {
                        plan_preview_text = turn.plan_previews.insert(id.clone(), None).flatten();
                    }
                }
                if is_plan && !done {
                    return Ok(events);
                }
                let reported = projection::moderation_notice(&raw);
                if let Some(message) = reported
                    && !id.is_empty()
                {
                    s.withheld_responses.insert(key.clone(), message);
                }
                let withheld = if matches!(kind.as_str(), "agentMessage" | "AgentMessage") {
                    reported.or(s.withheld_responses.get(&key).copied())
                } else {
                    None
                };
                if !done
                    && (withheld.is_some()
                        || matches!(
                            kind.as_str(),
                            "agentMessage" | "reasoning" | "enteredReviewMode" | "exitedReviewMode"
                        ))
                {
                    return Ok(events);
                }
                if let Some(message) = withheld {
                    s.text.remove(&key);
                    let item = projection::moderation_item(Some(&id), message);
                    if id.is_empty() {
                        events.push(timeline(child.as_deref(), item));
                    } else if let Some(child) = child.as_deref() {
                        let sources = moderation_preview_sources(&s, child, &id);
                        events.push(
                            json!({"type":"timeline_reconcile","reason":"codex_moderation",
                            "messageId":id,"previewSources":sources}),
                        );
                        events.push(json!({"type":"provider_subagent","event":{
                            "type":"codex_moderation","reason":"codex_moderation","id":child,
                            "messageId":id,"item":item}}));
                    } else {
                        let turn = (params["turnId"].as_str() == s.native_turn.as_deref())
                            .then_some(s.foreground.as_deref())
                            .flatten();
                        events.push(
                            json!({"type":"timeline_reconcile","reason":"codex_moderation",
                            "messageId":id,"turnId":turn,"item":item}),
                        );
                    }
                    return Ok(events);
                }
                if done
                    && child.is_none()
                    && let Some(request) = s.async_questions.receive(&self.spec.id, &raw)
                {
                    events.push(json!({"type":"permission_requested","request":request}));
                }
                if kind == "contextCompaction" || kind == "context_compaction" {
                    if done {
                        s.compactions.remove(&key);
                        if s.completed_compactions > 0 {
                            s.completed_compactions -= 1;
                            return Ok(events);
                        }
                        s.completed_compactions -= 1;
                    } else {
                        s.compactions.insert(key);
                    }
                    let mut item =
                        json!({"type":"compaction","status":if done{"completed"}else{"loading"}});
                    if s.manual_compactions > 0 {
                        item["trigger"] = json!("manual");
                        if done {
                            s.manual_compactions -= 1;
                        }
                    }
                    events.push(timeline(child.as_deref(), item));
                    return Ok(events);
                }
                if let Some(output) = s.outputs.remove(&key) {
                    if raw["aggregatedOutput"].is_null() {
                        raw["aggregatedOutput"] = output.into();
                    }
                    if matches!(kind.as_str(), "toolCall" | "tool_call") && raw["output"].is_null()
                    {
                        raw["output"] = raw["aggregatedOutput"].clone();
                    }
                }
                if !done {
                    raw["status"] = json!("inProgress");
                }
                if kind == "commandExecution" {
                    let process = raw["processId"].as_str().map(str::to_owned).or_else(|| {
                        static PROCESS: std::sync::LazyLock<regex::Regex> =
                            std::sync::LazyLock::new(|| {
                                regex::Regex::new(
                                    r"(?i)process running with session id\s+([A-Za-z0-9._:-]+)",
                                )
                                .unwrap()
                            });
                        PROCESS
                            .captures(raw["aggregatedOutput"].as_str().unwrap_or(""))
                            .and_then(|capture| capture.get(1).map(|id| id.as_str().to_owned()))
                    });
                    if let Some(process) = process
                        && let Some(command) = projection::command(&raw["command"])
                    {
                        if let Some(pending) = s.terminal_pending.remove(&process) {
                            for mut event in pending {
                                if event["type"] == "provider_subagent" {
                                    event["event"]["item"]["detail"]["label"] = json!(command);
                                } else {
                                    event["item"]["detail"]["label"] = json!(command);
                                }
                                events.push(event);
                            }
                        }
                        s.terminal_commands.insert(process, command);
                    }
                }
                let cwd = s.config["cwd"].as_str();
                let mut materialize = |data: &str, mime: Option<&str>| {
                    crate::providers::prompt::materialize_image(data, mime)
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned())
                };
                let entries =
                    projection::item_entries_with_images(&raw, true, cwd, &mut materialize);
                if entries.is_empty()
                    && let Some(text) = plan_preview_text.as_deref()
                {
                    events.push(timeline(
                        child.as_deref(),
                        plan_preview(&id, text, "canceled"),
                    ));
                }
                for mut item in entries {
                    if item["type"] == "user_message" {
                        if child.is_none() {
                            let message = item["messageId"].as_str().unwrap_or(&id).to_owned();
                            let native = params["turnId"]
                                .as_str()
                                .map(str::to_owned)
                                .or_else(|| s.native_turn.clone());
                            if let Some(existing) = s.user_turns.iter_mut().find(|v| v.0 == message)
                            {
                                if native.is_some() {
                                    existing.1 = native;
                                }
                                continue;
                            }
                            s.user_turns.push((message, native));
                            if item["clientMessageId"].is_null() {
                                if let Some(client_id) = s.client_message.take() {
                                    item["clientMessageId"] = json!(client_id);
                                }
                            } else {
                                s.client_message = None;
                            }
                        } else if !s.completed.insert(format!("user:{key}")) {
                            continue;
                        }
                    }
                    if matches!(
                        item["type"].as_str(),
                        Some("assistant_message" | "reasoning")
                    ) && done
                    {
                        if let Some(child) = &child {
                            let message = item["messageId"].as_str().unwrap_or(&id).to_owned();
                            upsert_child_item(
                                s.child_items.entry(child.clone()).or_default(),
                                message,
                                item.clone(),
                                false,
                            );
                        }
                        if let Some(streamed) = s.text.remove(&key) {
                            let text = item["text"].as_str().unwrap_or("");
                            if text == streamed {
                                if item["type"] == "assistant_message" && child.is_none() {
                                    s.assistant_boundary = true;
                                }
                                continue;
                            }
                            if let Some(suffix) = text.strip_prefix(&streamed) {
                                item["text"] = json!(suffix);
                            }
                        }
                    }
                    if is_plan && child.is_none() && s.config["featureValues"]["plan_mode"] == true
                    {
                        if let Some(text) = item["detail"]["text"].as_str() {
                            s.last_plan =
                                Some((item["callId"].as_str().map(str::to_owned), text.into()));
                        }
                        if plan_preview_text.is_none() {
                            continue;
                        }
                    }
                    if is_mcp && item["type"] == "tool_call" {
                        if had_progress {
                            // The timeline merges metadata fields on lifecycle updates.
                            item["metadata"]["progressMessage"] = Value::Null;
                        }
                        if !done
                            && let Some(turn) =
                                LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"])
                        {
                            let name = item["name"].as_str().unwrap_or_default();
                            turn.mcp_calls.insert(id.clone(), (name.into(), None));
                        }
                    }
                    for id in projection::child_threads(&raw) {
                        if kind == "subAgentActivity"
                            && let Some(existing) = s.child_tools.get(&id)
                        {
                            let mut original = existing.clone();
                            original["status"] = item["status"].clone();
                            original["detail"]["subAgentType"] =
                                item["detail"]["subAgentType"].clone();
                            item = original;
                        }
                        let mut upsert = json!({"type":"upsert","id":id,
                            "title":item["detail"]["subAgentType"].as_str().unwrap_or("Codex subagent"),
                            "description":item["detail"]["description"],
                            "status":item["status"].as_str().unwrap_or("running"),
                            "toolCallId":item["callId"],"parentSubagentId":child});
                        if upsert["status"] == "completed" && kind.contains("Spawn") {
                            upsert["status"] = json!("running");
                        }
                        s.children.insert(id.clone(), upsert.clone());
                        s.child_tools.insert(id.clone(), item.clone());
                        events.push(json!({"type":"provider_subagent","event":upsert}));
                        if let Some(pending) = s.orphan_events.remove(&id) {
                            replay.extend(pending);
                        }
                    }
                    if item["type"] == "assistant_message" && child.is_none() {
                        if s.assistant_boundary
                            && !s.text.contains_key(&key)
                            && let Some(text) = item["text"].as_str()
                        {
                            item["text"] = format!("\n\n---\n\n{text}").into();
                        }
                        s.assistant_boundary = done;
                    }
                    if item["name"] == "request_user_input_async"
                        && let Some(reconciled) = s
                            .async_questions
                            .timeline(item["callId"].as_str().unwrap_or(""))
                    {
                        item = reconciled;
                    }
                    events.push(timeline(child.as_deref(), item));
                }
            }
            "turn/plan/updated" => {
                if let Some(explanation) = params["explanation"].as_str().map(str::trim)
                    && !explanation.is_empty()
                    && LiveTurnItems::get(&mut s, child.as_deref(), &params["turnId"]).is_none_or(
                        |turn| {
                            if turn.plan_explanation.as_deref() == Some(explanation) {
                                return false;
                            }
                            turn.plan_explanation = Some(explanation.to_owned());
                            true
                        },
                    )
                {
                    events.push(timeline(
                        child.as_deref(),
                        projection::notice("info", explanation),
                    ));
                }
                let plan = &params["plan"];
                if s.config["featureValues"]["plan_mode"] == true && child.is_none() {
                    // Checklist updates can arrive after the actual proposal.
                    if s.last_plan.as_ref().is_none_or(|(id, _)| id.is_none()) {
                        let mut text = String::new();
                        for step in plan.as_array().into_iter().flatten().filter_map(|step| {
                            step["step"].as_str().filter(|s| !s.trim().is_empty())
                        }) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str("- ");
                            text.push_str(step);
                        }
                        s.last_plan = (!text.is_empty()).then_some((None, text));
                    }
                } else {
                    events.push(timeline(child.as_deref(), projection::plan_todo(plan)));
                }
            }
            "turn/diff/updated" => {}
            "thread/tokenUsage/updated" => {
                if child.is_none() {
                    s.usage = projection::usage(&params["tokenUsage"]);
                    if let Some(usage) = &s.usage {
                        events.push(json!({"type":"usage_updated","usage":usage}));
                    }
                }
            }
            "thread/compacted" => {
                if child.is_none() {
                    if s.completed_compactions < 0 {
                        s.completed_compactions += 1;
                    } else {
                        s.completed_compactions += 1;
                        if let Some(id) = s.compactions.iter().next().cloned() {
                            s.compactions.remove(&id);
                        }
                        let mut item = json!({"type":"compaction","status":"completed"});
                        if s.manual_compactions > 0 {
                            s.manual_compactions -= 1;
                            item["trigger"] = json!("manual");
                        }
                        events.push(timeline(None, item));
                    }
                }
            }
            "thread/rolledBack" => {
                let n = params["numTurns"]
                    .as_u64()
                    .or(params["num_turns"].as_u64())
                    .unwrap_or(0) as usize;
                let retain = s.user_turns.len().saturating_sub(n);
                s.user_turns.truncate(retain);
            }
            "serverRequest/resolved" => {
                let id = &params["requestId"];
                let key = s
                    .pending
                    .iter()
                    .find(|(_, p)| {
                        p.native_id.as_ref() == Some(id)
                            && p.params["threadId"] == params["threadId"]
                    })
                    .map(|(id, _)| id.clone());
                if let Some(key) = key
                    && let Some(pending) = s.pending.remove(&key)
                {
                    let resolution = if pending.elicitation.is_some() {
                        crate::providers::mcp_elicitation::Answer::cancel().resolution()
                    } else {
                        json!({"behavior":"deny","message":"Permission request canceled"})
                    };
                    events.push(json!({"type":"permission_resolved","requestId":key,"resolution":resolution}));
                }
            }
            "item/commandExecution/terminalInteraction" => {
                let process = params["processId"].as_str();
                let stdin = params["stdin"].as_str();
                let key = format!("{}\0{}", process.unwrap_or(""), stdin.unwrap_or(""));
                if !s.terminal_seen.insert(key) {
                    return Ok(events);
                }
                s.terminal_ordinal += 1;
                let base = process
                    .map(|id| format!("terminal-session-{id}"))
                    .unwrap_or_else(|| {
                        params["itemId"]
                            .as_str()
                            .unwrap_or("terminal-interaction")
                            .to_owned()
                    });
                let mut item = json!({"type":"tool_call",
                    "callId":format!("{base}-{}",s.terminal_ordinal),"name":"terminal",
                    "status":"completed","error":null,
                    "detail":{"type":"plain_text","icon":"square_terminal"}});
                if let Some(stdin) = stdin {
                    item["detail"]["text"] = json!(stdin);
                }
                if let Some(process) = process {
                    item["metadata"] = json!({"processId":process});
                    if let Some(command) = s.terminal_commands.get(process) {
                        item["detail"]["label"] = json!(command);
                    }
                }
                let event = timeline(child.as_deref(), item);
                if let Some(process) =
                    process.filter(|process| !s.terminal_commands.contains_key(*process))
                {
                    s.terminal_pending
                        .entry(process.to_owned())
                        .or_default()
                        .push(event.clone());
                }
                events.push(event);
            }
            _ => tracing::debug!(method=%method,"Unmapped Codex notification"),
        }
        Ok(events)
    }
    pub(super) fn aggregate(
        state: &mut State,
        events: &[Value],
        source_id: Option<&str>,
        delta: bool,
    ) -> Result<Vec<Value>> {
        let mut changed = Vec::new();
        for event in events {
            if event["type"] != "provider_subagent" {
                continue;
            }
            let update = &event["event"];
            let Some(id) = update["id"].as_str() else {
                continue;
            };
            if update["type"] == "upsert" {
                state.children.insert(id.to_owned(), update.clone());
            } else if matches!(
                update["type"].as_str(),
                Some("timeline" | "codex_moderation")
            ) {
                if update["item"]["metadata"]["progressMessage"].is_string()
                    && update["item"].get("detail").is_none()
                {
                    // The child card already holds the full started item.
                    continue;
                }
                let item = &update["item"];
                let key = item["messageId"]
                    .as_str()
                    .or(item["callId"].as_str())
                    .or(source_id)
                    .unwrap_or_else(|| item["type"].as_str().unwrap_or("item"))
                    .to_owned();
                let items = state.child_items.entry(id.to_owned()).or_default();
                // A recorded item from a previous session continues when the same
                // native item reports again, with deltas or its full text.
                if delta
                    || !matches!(
                        item["type"].as_str(),
                        Some("assistant_message" | "reasoning")
                    )
                    || items
                        .iter()
                        .any(|(existing, item)| existing == &key && item["recorded"] == true)
                {
                    upsert_child_item(items, key, item.clone(), delta);
                }
            } else {
                continue;
            }
            if !changed.iter().any(|v| v == id) {
                changed.push(id.to_owned());
            }
        }
        let mut updates = Vec::new();
        for id in changed {
            let mut current = Some(id);
            let mut visited = std::collections::HashSet::new();
            while let Some(id) = current.take() {
                if !visited.insert(id.clone()) {
                    break;
                }
                let Some(tool) = state.child_tools.get(&id) else {
                    break;
                };
                let descriptor = state.children.get(&id).unwrap_or(&Value::Null);
                let mut siblings: Vec<_> = state
                    .child_tools
                    .iter()
                    .filter(|(_, other)| other["callId"] == tool["callId"])
                    .map(|(id, _)| id)
                    .collect();
                siblings.sort_unstable();
                // Each native item renders its own lines; the card records which
                // item produced which lines so a resumed session continues it.
                let prefix = tool["callId"]
                    .as_str()
                    .and_then(|call| state.card_logs.get(call))
                    .filter(|log| !log.is_empty());
                let mut log = String::new();
                let mut identities = Vec::new();
                if let Some(prefix) = prefix {
                    identities.push(json!({"kind":"recorded","lines":prefix.split('\n').count()}));
                    log.push_str(prefix);
                }
                let options = json!({"labelAssistantMessages":true});
                for child in siblings {
                    for (key, item) in state.child_items.get(child).into_iter().flatten() {
                        let start = log.len();
                        if start != 0 {
                            log.push('\n');
                        }
                        let text_start = log.len();
                        if item["type"] == "recorded" {
                            log.push_str(item["text"].as_str().unwrap_or_default());
                        } else {
                            // A single native item has no adjacent rows to merge.
                            let entries = crate::activity::curate_projected(
                                std::slice::from_ref(item),
                                &options,
                            )?;
                            for (index, entry) in entries.iter().enumerate() {
                                if index != 0 {
                                    log.push('\n');
                                }
                                log.push_str(entry["text"].as_str().unwrap_or_default());
                            }
                        }
                        if log.len() == text_start {
                            log.truncate(start);
                            continue;
                        }
                        let mut identity = json!({"child":child,"key":key,"kind":item["type"],
                            "lines":log[text_start..].split('\n').count()});
                        if matches!(
                            item["type"].as_str(),
                            Some("assistant_message" | "reasoning")
                        ) {
                            let raw = item["text"].as_str().unwrap_or_default();
                            let trailing = &raw[raw.trim_end().len()..];
                            if !trailing.is_empty() {
                                identity["trailing"] = json!(trailing);
                            }
                        }
                        identities.push(identity);
                    }
                }
                let tool = state.child_tools.get_mut(&id).unwrap();
                if !descriptor["status"].is_null() {
                    tool["status"] = descriptor["status"].clone();
                }
                if tool["status"] == "failed" && tool["error"].is_null() {
                    tool["error"] = json!({"message":"Sub-agent failed"});
                }
                tool["detail"]["log"] = log.into();
                tool["metadata"]["subagentLog"] = Value::Array(identities);
                let tool = tool.clone();
                let parent = descriptor["parentSubagentId"].as_str().map(str::to_owned);
                if let Some(parent) = parent {
                    let key = tool["callId"].as_str().unwrap_or(&id).to_owned();
                    upsert_child_item(
                        state.child_items.entry(parent.clone()).or_default(),
                        key,
                        tool,
                        false,
                    );
                    current = Some(parent);
                } else {
                    updates.push(timeline(None, tool));
                }
            }
        }
        Ok(updates)
    }
}
fn take_delta(params: &mut Value) -> String {
    match params.get_mut("delta").map(Value::take) {
        Some(Value::String(text)) => text,
        _ => String::new(),
    }
}
fn timeline(child: Option<&str>, item: Value) -> Value {
    if let Some(child) = child {
        let mut event = json!({"type":"provider_subagent","event":{"type":"timeline","id":child}});
        event["event"]["item"] = item;
        event
    } else {
        let mut event = json!({"type":"timeline"});
        event["item"] = item;
        event
    }
}
fn plan_preview(id: &str, text: &str, status: &str) -> Value {
    let mut item = json!({"type":"tool_call","callId":id,"name":"plan","status":status,
        "error":null,"detail":{"type":"plan","text":text}});
    if status == "canceled" {
        // No authoritative plan item may exist for a canceled preview.
        item["daemonOwned"] = json!(true);
    }
    item
}

fn moderation_preview_sources(state: &State, child: &str, message: &str) -> Vec<Value> {
    let mut sources = vec![json!({"child":child,"key":message,"kind":"assistant_message"})];
    let mut current = child;
    while let (Some(parent), Some(call)) = (
        state
            .children
            .get(current)
            .and_then(|descriptor| descriptor["parentSubagentId"].as_str()),
        state
            .child_tools
            .get(current)
            .and_then(|tool| tool["callId"].as_str()),
    ) {
        if sources.iter().any(|source| source["child"] == parent) {
            break;
        }
        // Ancestor cards log the immediate child's tool as one block.
        sources.push(json!({"child":parent,"key":call,"kind":"tool_call"}));
        current = parent;
    }
    sources
}

fn subagent_status(state: &State, id: &str, status: &str) -> Value {
    let mut event=state.children.get(id).cloned().unwrap_or_else(||json!({"type":"upsert","id":id,"title":"Codex subagent","description":null,"toolCallId":null,"parentSubagentId":null}));
    event["status"] = json!(status);
    json!({"type":"provider_subagent","event":event})
}

fn upsert_child_item(items: &mut Vec<(String, Value)>, key: String, mut item: Value, delta: bool) {
    if let Some((_, existing)) = items.iter_mut().find(|(id, _)| id == &key) {
        if delta
            && matches!(
                item["type"].as_str(),
                Some("assistant_message" | "reasoning")
            )
        {
            let mut text = match existing.get_mut("text").map(Value::take) {
                Some(Value::String(text)) => text,
                _ => String::new(),
            };
            text.push_str(item["text"].as_str().unwrap_or(""));
            item["text"] = text.into();
        }
        *existing = item;
    } else {
        items.push((key, item));
    }
}

fn error_notification(params: &Value, active: bool) -> Option<Value> {
    let retry = params["willRetry"] == true;
    if active && !retry {
        // The failed turn carries this error on turn/completed.
        return None;
    }
    let error = &params["error"];
    let text = error["message"].as_str()?;
    let mut message = if retry {
        format!("Codex is retrying: {text}")
    } else {
        text.to_owned()
    };
    if let Some(detail) = error["additionalDetails"]
        .as_str()
        .and_then(|details| details.lines().map(str::trim).find(|line| !line.is_empty()))
        .filter(|detail| *detail != text)
    {
        message.push_str(" — ");
        if let Some((end, _)) = detail.char_indices().nth(240) {
            message.push_str(&detail[..end]);
            message.push('…');
        } else {
            message.push_str(detail);
        }
    }
    Some(projection::notice(
        if retry { "warning" } else { "error" },
        &message,
    ))
}

fn transport_close_event(params: &Value, active: bool, foreground: Option<&str>) -> Option<Value> {
    if active {
        let mut event = json!({"type":"turn_failed","error":params["message"]});
        if let Some(turn) = foreground {
            event["turnId"] = json!(turn);
        }
        Some(event)
    } else if params["framingFailure"] == true {
        Some(json!({"type":"timeline",
            "item":{"type":"notification","level":"error","message":params["message"]}}))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_codex_reports_framing_failure_but_not_ordinary_exit() {
        let exit = json!({"message":"Codex app-server exited"});
        assert!(transport_close_event(&exit, false, None).is_none());
        let framing = json!({"message":"JSONL stdout ended with an unterminated frame","framingFailure":true});
        let idle = transport_close_event(&framing, false, None).unwrap();
        assert_eq!(idle["item"]["type"], "notification");
        assert_eq!(idle["item"]["message"], framing["message"]);
        let active = transport_close_event(&framing, true, Some("turn")).unwrap();
        assert_eq!(active["type"], "turn_failed");
        assert_eq!(active["turnId"], "turn");
    }
}
