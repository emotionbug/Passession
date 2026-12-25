use super::super::projection::{directory_payload, session_jobs};
use super::*;
use crate::agent::job_history;
use crate::directory_sync::{agent_directory_includes, matches_agent_updates_filter};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    cmp::Ordering,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
};

#[path = "wire_search.rs"]
mod search;

pub(super) async fn handle(
    manager: &AgentManager,
    context: &RequestContext,
    request: &Value,
) -> Result<bool> {
    match text(request, "type") {
        "fetch_agents_request" | "fetch_agent_history_request" => {
            let history = request["type"] == "fetch_agent_history_request";
            let owner = if !history && request["subscribe"].is_object() {
                Some(context.begin_subscription(
                    "agents",
                    request["subscribe"]["subscriptionId"].as_str(),
                    None,
                )?)
            } else {
                None
            };
            let events = owner.as_ref().map(|_| manager.subscribe_events());
            match list(manager, context, request).await {
                Ok(mut payload) => {
                    let mut followed = HashMap::new();
                    if let Some(owner) = &owner {
                        payload["subscriptionId"] = json!(owner.response_id());
                        for entry in payload["entries"].as_array().into_iter().flatten() {
                            let agent = &entry["agent"];
                            followed.insert(
                                text(agent, "id").to_owned(),
                                FollowedAgent {
                                    updated_at: text(agent, "updatedAt").to_owned(),
                                    sent: Some(entry.clone()),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                    reply(
                        context,
                        if history {
                            "fetch_agent_history_response"
                        } else {
                            "fetch_agents_response"
                        },
                        correlated(request, payload),
                    )
                    .await?;
                    if let Some(owner) = owner {
                        owner.activate().await?;
                        follow(
                            manager,
                            owner,
                            events.expect("subscription receiver"),
                            request,
                            followed,
                        )?;
                    }
                }
                Err(error) => {
                    if let Some(owner) = owner {
                        owner.release().await?;
                    }
                    let code = if error.to_string().contains("cursor") {
                        "invalid_cursor"
                    } else if request.get("sync").is_some()
                        && (request["scope"] != "active" || request.get("filter").is_some())
                    {
                        "invalid_request"
                    } else if history {
                        "fetch_agent_history_failed"
                    } else {
                        "fetch_agents_failed"
                    };
                    rpc_error(context, request, code, &error).await?;
                }
            }
        }
        "fetch_agent_request" => {
            let result = async {
                let Some(id) = resolve(manager, text(request, "agentId")).await? else {
                    return Ok(json!({"agent":null,"project":null,"error":null}));
                };
                let Some(agent) = manager.observe_agent_snapshot(&id).await? else {
                    return Ok(json!({"agent":null,"project":null,"error":null}));
                };
                if !provider_visible(context, text(&agent, "provider")) {
                    return Ok(json!({"agent":null,"project":null,"error":null}));
                }
                let project = manager
                    .app()?
                    .projects
                    .project_placement_for_workspace(text(&agent, "workspaceId"))
                    .await?;
                let mut payload =
                    directory_entry(snapshot_payload(&agent), project.unwrap_or(Value::Null));
                payload["error"] = Value::Null;
                Ok::<_, anyhow::Error>(payload)
            }
            .await;
            let payload = result.unwrap_or_else(
                |error| json!({"agent":null,"project":null,"error":error.to_string()}),
            );
            reply(
                context,
                "fetch_agent_response",
                correlated(request, payload),
            )
            .await?;
        }
        "fetch_recent_provider_sessions_request" => {
            match manager.recent_provider_sessions(request).await {
                Ok(listing) => {
                    reply(
                        context,
                        "fetch_recent_provider_sessions_response",
                        correlated(request, listing.into_wire()),
                    )
                    .await?;
                }
                Err(error) => {
                    rpc_error(
                        context,
                        request,
                        if error.to_string() == "Invalid recent provider sessions since" {
                            "invalid_since"
                        } else {
                            "fetch_recent_provider_sessions_failed"
                        },
                        &error,
                    )
                    .await?
                }
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}
fn provider_visible(context: &RequestContext, provider: &str) -> bool {
    if supports(context, "all_providers") || matches!(provider, "claude" | "codex" | "opencode") {
        return true;
    }
    let Some(version) = context.app_version().filter(|v| !v.is_empty()) else {
        return false;
    };
    let mut parts = version.split('-').next().unwrap_or("").split('.');
    for minimum in [0.0, 1.0, 45.0] {
        let value = parts
            .next()
            .map(|part| {
                if part.trim().is_empty() {
                    0.0
                } else {
                    part.parse::<f64>().unwrap_or(f64::NAN)
                }
            })
            .unwrap_or(0.0);
        if value > minimum {
            return true;
        }
        if value < minimum {
            return false;
        }
    }
    true
}
async fn list(manager: &AgentManager, context: &RequestContext, request: &Value) -> Result<Value> {
    let sync = request.get("sync").is_some();
    if sync && (request["scope"] != "active" || request.get("filter").is_some()) {
        bail!("Sequenced agent directory reads require scope=active and no filter.");
    }
    let history = request["type"] == "fetch_agent_history_request";
    let mut search = history.then(|| search::Search::new(text(request, "search")));
    let mut filter = request.get("filter").cloned().unwrap_or_else(|| json!({}));
    if history && filter.get("includeArchived").is_none() {
        filter["includeArchived"] = json!(true);
    }
    let background = request["includeBackground"] == true || filter["includeBackground"] == true;
    let app = manager.app()?;
    let mut workspace_cache = HashMap::new();
    let mut placement_cache = HashMap::new();
    let active_projects = if request["scope"] == "active" {
        Some(
            app.projects
                .list_projects()
                .await?
                .into_iter()
                .filter(|p| p["archivedAt"].is_null())
                .filter_map(|p| p["projectId"].as_str().map(str::to_owned))
                .collect::<std::collections::HashSet<_>>(),
        )
    } else {
        None
    };
    let mut entries = Vec::new();
    for raw in manager.list_snapshots().await? {
        if (!sync && !provider_visible(context, text(&raw, "provider")))
            || (!history
                && (raw["providerUnavailable"] == true || raw["_providerAvailable"] == false))
        {
            continue;
        }
        let workspace_id = text(&raw, "workspaceId");
        if workspace_id.is_empty() {
            continue;
        }
        if !workspace_cache.contains_key(workspace_id) {
            workspace_cache.insert(
                workspace_id.to_owned(),
                app.projects.workspace(workspace_id).await?,
            );
        }
        let workspace = workspace_cache.get(workspace_id).and_then(Option::as_ref);
        if !agent_directory_includes(&raw, workspace, background || sync) {
            continue;
        }
        if !placement_cache.contains_key(workspace_id) {
            placement_cache.insert(
                workspace_id.to_owned(),
                app.projects
                    .project_placement_for_workspace(workspace_id)
                    .await?,
            );
        }
        let Some(project) = placement_cache.get(workspace_id).and_then(Option::as_ref) else {
            continue;
        };
        if request["scope"] == "active"
            && (!raw["archivedAt"].is_null()
                || workspace.is_none_or(|w| {
                    !w["archivedAt"].is_null()
                        || !active_projects
                            .as_ref()
                            .unwrap()
                            .contains(text(w, "projectId"))
                }))
        {
            continue;
        }
        let agent = directory_payload(&raw);
        if !matches_agent_updates_filter(&agent, project, Some(&filter)) {
            continue;
        }
        if search
            .as_mut()
            .is_some_and(|search| !search.matches(&agent, project))
        {
            continue;
        }
        entries.push(directory_entry(agent, project.clone()));
    }
    if sync {
        let entries = ordered(entries, &normalize_sort(request), None, usize::MAX)
            .into_iter()
            .map(|row| row.entry)
            .collect();
        let mut result =
            manager
                .directory_sync
                .synchronize_agents(entries, &request["sync"], background)?;
        if let Some(entries) = result["entries"].as_array_mut() {
            entries.retain(|entry| {
                provider_visible(context, text(&entry["agent"], "provider"))
                    && agent_directory_includes(
                        &entry["agent"],
                        workspace_cache
                            .get(text(&entry["agent"], "workspaceId"))
                            .and_then(Option::as_ref),
                        background,
                    )
            });
        }
        return Ok(result);
    }
    paginate(entries, request)
}
fn directory_entry(agent: Value, project: Value) -> Value {
    let mut entry = json!({});
    entry["agent"] = agent;
    entry["project"] = project;
    entry
}

#[derive(Default)]
struct FollowedAgent {
    updated_at: String,
    sent: Option<Value>,
    // Do not retain session output or live stop tokens in the directory cache.
    history: Option<u64>,
    offers: Option<u64>,
}

fn fingerprint(value: &Value) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

impl FollowedAgent {
    fn upsert(&mut self, entry: &Value, agent: &Value, watching: bool) -> Option<Value> {
        let (offers, history) = if watching {
            session_jobs(agent, &entry["agent"])
        } else {
            (None, None)
        };
        let history_key = history.map(fingerprint);
        let offers_key = offers.map(fingerprint);
        let history_changed = self.history != history_key;
        if !self.remember(entry) && !history_changed && self.offers == offers_key {
            return None;
        }
        self.history = history_key;
        self.offers = offers_key;
        let mut payload = json!({"kind":"upsert","agent":entry["agent"],"project":entry["project"]});
        // Stop offers are authoritative on every live update. History may
        // contain 48 output tails, so only send it when the contents change.
        if let Some(tasks) = offers {
            payload["agent"]["liveProviderTasks"] = tasks.clone();
        }
        if history_changed && let Some(rows) = history {
            payload["agent"][job_history::KEY] = rows.clone();
        }
        Some(payload)
    }

    fn remember(&mut self, entry: &Value) -> bool {
        if self.sent.as_ref() == Some(entry) {
            return false;
        }
        self.sent = Some(entry.clone());
        true
    }
}

fn follow(
    manager: &AgentManager,
    owner: crate::transport::OwnedSubscription,
    mut events: tokio::sync::broadcast::Receiver<std::sync::Arc<Value>>,
    request: &Value,
    mut followed: HashMap<String, FollowedAgent>,
) -> Result<()> {
    let app = std::sync::Arc::downgrade(&manager.app()?);
    let sync = request.get("sync").is_some();
    let task_updates = supports(owner.context(), "timeline_task_snapshot");
    let mut filter = request.get("filter").cloned().unwrap_or_else(|| json!({}));
    if request["includeBackground"] == true {
        filter["includeBackground"] = json!(true);
    }
    let background = filter["includeBackground"] == true;
    tokio::spawn(async move {
        let cancel = owner.cancellation();
        let mut pending = std::collections::VecDeque::new();
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let event = if let Some(event) = pending.pop_front() {
                event
            } else {
                let event = tokio::select! { biased; _ = cancel.cancelled() => break, event = events.recv() => event };
                match event {
                    Ok(value) => value,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let Some(app) = app.upgrade() else {
                            break;
                        };
                        let snapshots = match app.agents.list_snapshots().await {
                            Ok(snapshots) => snapshots,
                            Err(_) => break,
                        };
                        let present: std::collections::HashSet<_> =
                            snapshots.iter().map(|agent| text(agent, "id")).collect();
                        for id in followed.keys().filter(|id| !present.contains(id.as_str())) {
                            pending.push_back(std::sync::Arc::new(
                                json!({"type":"agent_deleted","agentId":id}),
                            ));
                        }
                        pending.extend(snapshots.into_iter().map(|agent| {
                            let mut event = json!({"type":"agent_state"});
                            event["agent"] = agent;
                            std::sync::Arc::new(event)
                        }));
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            };
            let Some(app) = app.upgrade() else {
                break;
            };
            let result: Result<()> = async {
                let (id, entry, matches) = if event["type"] == "agent_deleted" {
                    (text(&event, "agentId"), None, false)
                } else if event["type"] == "agent_state" || event["type"] == "agent_preparation" {
                    let id = text(&event["agent"], "id");
                    let agent = directory_payload(&event["agent"]);
                    let state = match followed.get_mut(id) {
                        Some(state) => state,
                        None => followed.entry(id.to_owned()).or_default(),
                    };
                    let updated_at = text(&agent, "updatedAt");
                    if updated_at < state.updated_at.as_str() {
                        return Ok(());
                    }
                    updated_at.clone_into(&mut state.updated_at);
                    let project = app
                        .projects
                        .project_placement_for_workspace(text(&agent, "workspaceId"))
                        .await?;
                    let workspace = app.projects.workspace(text(&agent, "workspaceId")).await?;
                    let matches = project
                        .as_ref()
                        .is_some_and(|p| matches_agent_updates_filter(&agent, p, Some(&filter)))
                        && agent_directory_includes(&agent, workspace.as_ref(), background);
                    let entry = project.map(|project| directory_entry(agent, project));
                    (id, entry, matches)
                } else {
                    return Ok(());
                };
                let visible = entry.as_ref().is_none_or(|entry| {
                    provider_visible(owner.context(), text(&entry["agent"], "provider"))
                });
                let payload = if !visible {
                    None
                } else if matches {
                    let agent = &event["agent"];
                    let watching = task_updates
                        && (agent["liveProviderTasks"].is_array() || agent[job_history::KEY].is_array())
                        && owner.context().observes_timeline(id);
                    followed
                        .get_mut(id)
                        .unwrap()
                        .upsert(entry.as_ref().unwrap(), agent, watching)
                } else {
                    if let Some(state) = followed.get_mut(id) {
                        state.sent = None;
                        state.offers = None;
                        state.history = None;
                    }
                    Some(json!({"kind":"remove","agentId":id}))
                };
                let directory = &app.agents.directory_sync;
                let Some(payload) = payload else {
                    // Source sequencing is independent of this observer's delivery.
                    directory.record_agent_update(entry, id)?;
                    return Ok(());
                };
                let payload =
                    directory.sequence_agent_update(payload, entry, id, sync, background)?;
                owner.emit(response_message("agent_update", payload)).await
            }
            .await;
            if result.is_err() {
                break;
            }
        }
        let _ = owner.release().await;
    });
    Ok(())
}

fn sort_value(agent: &Value, key: &str) -> Value {
    match key {
        "title" => json!(text(agent, "title").to_lowercase()),
        "created_at" | "updated_at" => chrono::DateTime::parse_from_rfc3339(text(
            agent,
            if key == "created_at" {
                "createdAt"
            } else {
                "updatedAt"
            },
        ))
        .ok()
        .map(|d| json!(d.timestamp_millis()))
        .unwrap_or(Value::Null),
        "status_priority" => json!(if agent["pendingPermissions"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
            || agent["attentionReason"] == "permission"
        {
            0
        } else if agent["status"] == "error" || agent["attentionReason"] == "error" {
            1
        } else if agent["status"] == "running" {
            2
        } else if agent["status"] == "initializing" {
            3
        } else {
            4
        }),
        _ => Value::Null,
    }
}
fn compare_value(left: &Value, right: &Value) -> Ordering {
    if left == right {
        Ordering::Equal
    } else if left.is_null() {
        Ordering::Less
    } else if right.is_null() {
        Ordering::Greater
    } else if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
        a.total_cmp(&b)
    } else {
        crate::json::locale_compare(left.as_str().unwrap_or(""), right.as_str().unwrap_or(""))
    }
}
fn compare(
    left: &[Value],
    left_id: &str,
    right: &[Value],
    right_id: &str,
    sort: &[Value],
) -> Ordering {
    for ((left, right), spec) in left.iter().zip(right).zip(sort) {
        let order = compare_value(left, right);
        if order != Ordering::Equal {
            return if spec["direction"] == "asc" {
                order
            } else {
                order.reverse()
            };
        }
    }
    crate::json::locale_compare(left_id, right_id)
}
fn paginate(entries: Vec<Value>, request: &Value) -> Result<Value> {
    let sort = normalize_sort(request);
    let after = if let Some(token) = request["page"]["cursor"].as_str().filter(|s| !s.is_empty()) {
        let decoded: Value = URL_SAFE_NO_PAD
            .decode(token.trim_end_matches('='))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| anyhow!("Invalid fetch_agents cursor"))?;
        let valid = decoded["sort"].as_array().is_some_and(|s| {
            s.iter().all(|spec| {
                matches!(
                    text(spec, "key"),
                    "status_priority" | "created_at" | "updated_at" | "title"
                ) && matches!(text(spec, "direction"), "asc" | "desc")
            })
        });
        if !valid || !decoded["values"].is_object() || !decoded["id"].is_string() {
            bail!("Invalid fetch_agents cursor");
        }
        if decoded["sort"].as_array() != Some(&sort) {
            bail!("fetch_agents cursor does not match current sort");
        }
        Some(decoded)
    } else {
        None
    };
    let limit = request["page"]["limit"].as_u64().unwrap_or(200) as usize;
    let mut entries = ordered(entries, &sort, after.as_ref(), limit);
    let has_more = entries.len() > limit;
    entries.truncate(limit);
    let cursor = if has_more {
        entries.last().map(|row| {
            let keys = Value::Object(
                sort.iter()
                    .zip(&row.keys)
                    .map(|(spec, key)| (text(spec, "key").to_owned(), key.clone()))
                    .collect(),
            );
            URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(
                    &json!({"sort":sort,"values":keys,"id":row.entry["agent"]["id"]}),
                )
                .expect("JSON cursor"),
            )
        })
    } else {
        None
    };
    let mut result = json!({});
    result["entries"] = Value::Array(entries.into_iter().map(|row| row.entry).collect());
    result["pageInfo"] =
        json!({"nextCursor":cursor,"prevCursor":request["page"]["cursor"],"hasMore":has_more});
    Ok(result)
}

fn normalize_sort(request: &Value) -> Vec<Value> {
    let mut sort = Vec::new();
    if let Some(specs) = request["sort"].as_array() {
        for spec in specs {
            if !sort.iter().any(|s: &Value| s["key"] == spec["key"]) {
                sort.push(spec.clone());
            }
        }
    }
    if sort.is_empty() {
        sort.push(json!({"key":"updated_at","direction":"desc"}));
    }
    sort
}
struct OrderedEntry {
    entry: Value,
    keys: Vec<Value>,
    index: usize,
}

fn ordered(
    entries: Vec<Value>,
    sort: &[Value],
    after: Option<&Value>,
    limit: usize,
) -> Vec<OrderedEntry> {
    let after = after.map(|cursor| {
        let keys: Vec<_> = sort
            .iter()
            .map(|spec| cursor["values"][text(spec, "key")].clone())
            .collect();
        (keys, text(cursor, "id"))
    });
    let mut entries: Vec<_> = entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let agent = &entry["agent"];
            let keys: Vec<_> = sort
                .iter()
                .map(|spec| sort_value(agent, text(spec, "key")))
                .collect();
            if let Some((previous, id)) = &after
                && compare(&keys, text(agent, "id"), previous, id, sort) != Ordering::Greater
            {
                return None;
            }
            Some(OrderedEntry { entry, keys, index })
        })
        .collect();
    let order = |a: &OrderedEntry, b: &OrderedEntry| {
        compare(
            &a.keys,
            text(&a.entry["agent"], "id"),
            &b.keys,
            text(&b.entry["agent"], "id"),
            sort,
        )
        .then_with(|| a.index.cmp(&b.index))
    };
    if entries.len() > limit {
        // Keep one unsorted witness for hasMore; the ordinal preserves stable collation ties.
        entries.select_nth_unstable_by(limit, order);
        entries.truncate(limit + 1);
    }
    let count = entries.len().min(limit);
    entries[..count].sort_unstable_by(order);
    entries
}

pub(crate) async fn legacy_attention_eligible(
    manager: &AgentManager,
    context: &RequestContext,
    snapshot: &Value,
) -> Result<bool> {
    if context.is_modern() {
        return Ok(false);
    }
    let requests = context.subscription_requests("agents");
    if requests.is_empty() {
        return Ok(false);
    }
    let agent = directory_payload(snapshot);
    if !provider_visible(context, text(&agent, "provider")) {
        return Ok(false);
    }
    let app = manager.app()?;
    let Some(project) = app
        .projects
        .project_placement_for_workspace(text(&agent, "workspaceId"))
        .await?
    else {
        return Ok(false);
    };
    let workspace = app.projects.workspace(text(&agent, "workspaceId")).await?;
    Ok(requests.iter().any(|request| {
        let background =
            request["includeBackground"] == true || request["filter"]["includeBackground"] == true;
        agent_directory_includes(&agent, workspace.as_ref(), background)
            && matches_agent_updates_filter(&agent, &project, request.get("filter"))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_job_counts_exclude_output_and_stop_credentials() {
        let mut raw = json!({"id":"a","provider":"omp","status":"idle",
            "liveProviderTasks":[{"background":true,"token":"only_for_session"}],
            "backgroundWorkHistory":[{"status":"failed","output":"only_for_session"},{"status":"completed"}]});
        let listed = directory_payload(&raw);
        assert_eq!(
            listed["backgroundWorkSummary"],
            json!({"running":1,"failed":1,"recent":2})
        );
        assert!(!listed.to_string().contains("only_for_session"));
        let opened = snapshot_payload(&raw);
        assert_eq!(
            opened["backgroundWorkHistory"][0]["output"],
            "only_for_session"
        );
        raw["_live"] = json!(false);
        assert_eq!(
            directory_payload(&raw)["backgroundWorkSummary"]["running"],
            0
        );
    }

    #[test]
    fn timeline_job_updates_are_scoped_and_notice_same_count_changes() {
        let mut state = FollowedAgent::default();
        let mut raw = json!({"id":"a","status":"running","provider":"omp",
            "liveProviderTasks":[{"background":true,"token":"first"}],
            "backgroundWorkHistory":[{"status":"completed","output":"one"}]});
        let mut entry = directory_entry(directory_payload(&raw), Value::Null);
        let listed = state.upsert(&entry, &raw, false).unwrap();
        assert!(!listed.to_string().contains("first"));
        assert!(listed["agent"][job_history::KEY].is_null());
        let opened = state.upsert(&entry, &raw, true).unwrap();
        assert_eq!(opened["agent"][job_history::KEY][0]["output"], "one");
        assert_eq!(opened["agent"]["liveProviderTasks"][0]["token"], "first");
        assert!(state.upsert(&entry, &raw, true).is_none());
        entry["agent"]["title"] = json!("renamed");
        let renamed = state.upsert(&entry, &raw, true).unwrap();
        assert!(renamed["agent"][job_history::KEY].is_null());
        assert_eq!(renamed["agent"]["liveProviderTasks"][0]["token"], "first");
        raw[job_history::KEY][0]["output"] = json!("two");
        let changed = state.upsert(&entry, &raw, true).unwrap();
        assert_eq!(changed["agent"][job_history::KEY][0]["output"], "two");
        raw["liveProviderTasks"][0]["token"] = json!("next");
        let replaced = state.upsert(&entry, &raw, true).unwrap();
        assert_eq!(replaced["agent"]["liveProviderTasks"][0]["token"], "next");
        assert!(replaced["agent"][job_history::KEY].is_null());
        raw["_live"] = json!(false);
        let closed = state.upsert(&entry, &raw, true).unwrap();
        assert!(closed["agent"]["liveProviderTasks"].is_null());
        assert!(entry["agent"][job_history::KEY].is_null());
    }

    #[test]
    fn unchanged_agent_and_project_upserts_are_skipped() {
        let mut state = FollowedAgent::default();
        let mut entry = json!({"agent":{"id":"a","title":"A"},"project":{"projectName":"P"}});
        assert!(state.remember(&entry));
        assert!(!state.remember(&entry));
        entry["project"]["projectName"] = json!("Renamed");
        assert!(state.remember(&entry));
        entry["agent"]["title"] = json!("Renamed");
        assert!(state.remember(&entry));
    }
    #[test]
    fn cursor_tiebreaker_avoids_losing_equal_timestamps() {
        let entries = vec![
            json!({"agent":{"id":"b","updatedAt":"2026-01-01T00:00:00Z"}}),
            json!({"agent":{"id":"a","updatedAt":"2026-01-01T00:00:00Z"}}),
        ];
        let first = paginate(entries.clone(), &json!({"page":{"limit":1}})).unwrap();
        assert_eq!(first["entries"][0]["agent"]["id"], "a");
        let second = paginate(
            entries,
            &json!({"page":{"cursor":first["pageInfo"]["nextCursor"],"limit":1}}),
        )
        .unwrap();
        assert_eq!(second["entries"][0]["agent"]["id"], "b");
        assert_eq!(second["pageInfo"]["hasMore"], false);
    }
    #[test]
    fn paged_composite_sort_keeps_nulls_ties_and_cursor_key_order() {
        let entries = vec![
            json!({"agent":{"id":"d","title":"Beta","updatedAt":"invalid"}}),
            json!({"agent":{"id":"b","title":"Alpha","updatedAt":"2026-01-01T00:00:00Z"}}),
            json!({"agent":{"id":"c","title":"ALPHA"}}),
            json!({"agent":{"id":"a","title":"Alpha","updatedAt":"2026-01-01T00:00:00Z"}}),
        ];
        let mut request = json!({"sort":[{"key":"title","direction":"asc"},
            {"key":"updated_at","direction":"desc"}],"page":{"limit":2}});
        let page = paginate(entries.clone(), &request).unwrap();
        assert_eq!(page["entries"], json!([entries[3], entries[1]]));
        let token = &page["pageInfo"]["nextCursor"];
        let decoded = URL_SAFE_NO_PAD.decode(token.as_str().unwrap()).unwrap();
        let cursor: Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(
            cursor["values"].to_string(),
            r#"{"title":"alpha","updated_at":1767225600000}"#
        );
        request["page"]["cursor"] = token.clone();
        let page = paginate(entries.clone(), &request).unwrap();
        assert_eq!(page["entries"], json!([entries[2], entries[0]]));
        assert_eq!(&page["pageInfo"]["prevCursor"], token);
        assert_eq!(page["pageInfo"]["hasMore"], false);
    }
    #[test]
    fn cursor_rejects_changed_sort() {
        let token = URL_SAFE_NO_PAD.encode(
            br#"{"sort":[{"key":"title","direction":"asc"}],"values":{"title":"a"},"id":"a"}"#,
        );
        assert_eq!(
            paginate(vec![], &json!({"page":{"cursor":token}}))
                .unwrap_err()
                .to_string(),
            "fetch_agents cursor does not match current sort"
        );
    }
}
