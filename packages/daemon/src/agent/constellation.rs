//! Session-local work tree. Provider children and jobs are not Passession
//! sessions, even when their displayed names or provider ids coincide.
mod side;
mod usage;

use super::{AgentManager, desk, inspector, is_busy, job_history, required, text};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub(super) use side::Service;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const MAX_WORKERS: usize = 20;
const MAX_NODES: usize = 96;
const STALE: &str = "Worker changed; refresh and check the current turn";

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}
fn clean(value: &str, max: usize) -> String {
    let truncated = value.len() > max;
    let end = value.floor_char_boundary(if truncated {
        max.saturating_sub(3)
    } else {
        max
    });
    let mut s: String = value[..end]
        .chars()
        .map(|ch| match ch {
            '\n' | '\t' => ch,
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    if truncated && max >= 3 {
        s.push('…');
    }
    s
}
fn hash(value: Value) -> String {
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}
fn identity(agent: &Value) -> String {
    hash(json!([
        agent["id"],
        agent["createdAt"],
        agent["workspaceId"],
        agent["cwd"],
        agent["provider"],
        agent["runtimeInfo"]["sessionId"],
        agent["persistence"]["sessionId"]
    ]))
}
fn bounded<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    text(row, key).filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
}
fn parent<'a>(agent: &'a Value, local: &str) -> Option<&'a str> {
    let labels = &agent["labels"];
    if !labels["paseo.parent-server-id"].is_null() && labels["paseo.parent-server-id"] != local {
        return None;
    }
    bounded(labels, "paseo.parent-agent-id").filter(|&id| agent["id"] != id)
}
fn public(agent: &Value, source: &Value) -> bool {
    bounded(agent, "id").is_some()
        && agent["internal"] != true
        && agent["archivedAt"].is_null()
        && agent["workspaceId"] == source["workspaceId"]
}
fn live(agent: &Value) -> bool {
    agent["_live"] == true && agent["snapshotAvailability"].is_null()
}
fn worker_revision(worker: &Value) -> Option<String> {
    let turn = bounded(worker, "activeTurnId")?;
    (live(worker) && is_busy(worker) && array(&worker["queuedMessages"]).is_empty()).then(|| {
        hash(json!([
            identity(worker),
            turn,
            worker["lastUserMessageAt"],
            worker["labels"]["paseo.parent-agent-id"],
            worker["labels"]["paseo.parent-server-id"]
        ]))
    })
}
fn subagent_revision(owner: &Value, child: &Value) -> Option<String> {
    let id = bounded(child, "id")?;
    let call = bounded(child, "toolCallId")?;
    (live(owner)
        && child["parentAgentId"] == owner["id"]
        && child["provider"] == owner["provider"]
        && child["status"] == "running"
        && !id.chars().any(char::is_whitespace))
    .then(|| {
        hash(json!([
            identity(owner),
            id,
            call,
            child["updatedAt"],
            owner["activeTurnId"],
            owner["lastTurnId"]
        ]))
    })
}
fn compact_revision(agent: &Value) -> Option<String> {
    (live(agent)
        && agent["lifecycle"] == "idle"
        && agent["activeTurnId"].is_null()
        && ["queuedMessages", "pendingPermissions", "liveProviderTasks"]
            .iter()
            .all(|&k| array(&agent[k]).is_empty()))
    .then(|| {
        hash(json!([
            identity(agent),
            agent["updatedAt"],
            agent["lastTurnId"],
            agent["runtimeInfo"]["model"],
            agent["lastUsage"]["contextWindowUsedTokens"]
        ]))
    })
}
fn operation(agent: &Value) -> Option<&'static str> {
    if agent["snapshotAvailability"] == "last_persisted" {
        Some("saved")
    } else if !array(&agent["pendingPermissions"]).is_empty() {
        Some("permission")
    } else if agent["activeTurn"]["waitingFor"].is_string() {
        Some("waiting")
    } else if is_busy(agent) {
        inspector::active_tool(agent).or(Some("working"))
    } else if !array(&agent["queuedMessages"]).is_empty() {
        Some("queued")
    } else {
        None
    }
}
fn session_node(agent: &Value, kind: &str, direct: bool, owner: Option<&str>) -> Value {
    let id = agent["id"].as_str().unwrap_or_default();
    let label = text(agent, "title").filter(|s| !s.is_empty()).unwrap_or(id);
    let mut row = json!({"kind":kind,"id":id,"owner":owner,"cwd":agent["cwd"],"title":clean(label,160),"provider":bounded(agent,"provider"),"status":bounded(agent,"status"),"op":operation(agent),"model":bounded(&agent["runtimeInfo"],"model"),"role":bounded(&agent["labels"],"passession.team-role")});
    if kind == "worker" && direct {
        row["stop"] = json!(worker_revision(agent));
    }
    row
}
fn child_node(owner: &Value, child: &Value, controls: bool) -> Value {
    let title = text(child, "title")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text(child, "id").unwrap_or_default());
    let op = text(child, "subtitle")
        .filter(|s| !s.is_empty())
        .or_else(|| text(child, "description"))
        .unwrap_or_default();
    let mut row = json!({"kind":"native","owner":owner["id"],"parent":bounded(child,"parentSubagentId"),"id":child["id"],"title":clean(title,160),"status":bounded(child,"status"),"provider":bounded(child,"provider"),"detail":clean(op,512),"call":bounded(child,"toolCallId")});
    if controls {
        row["stop"] = json!(subagent_revision(owner, child));
    }
    row
}
fn job_node(owner: &Value, job: &Value, controls: bool) -> Option<Value> {
    let id = bounded(job, "id").or_else(|| bounded(job, "token"))?;
    let title = text(job, "description")
        .filter(|s| !s.is_empty())
        .or_else(|| bounded(job, "kind"))
        .unwrap_or(id);
    let token = bounded(job, "token").and_then(|s| Uuid::parse_str(s).ok());
    let status = bounded(job, "status").or_else(|| token.map(|_| "running"));
    let mut row = json!({"kind":"job","owner":owner["id"],"id":id,"title":clean(title,256),"status":status,"detail":bounded(job,"kind"),"call":bounded(job,"toolCallId")});
    if controls && live(owner) && status == Some("running") {
        row["stop"] = json!(token.map(|id| id.to_string()));
    }
    if let Some(output) = text(job, "output").or_else(|| text(job, "resultSummary")) {
        row["output"] = json!(clean(output, 1024));
    }
    Some(row)
}

// Walk only local links rooted here. A parent label is not authority to
// enumerate siblings or to follow a remote/malformed link. Break cycles.
fn related<'a>(
    source: &Value,
    local: &str,
    snapshots: &'a [Value],
) -> (Option<&'a Value>, Vec<(&'a Value, usize)>, bool) {
    let source_id = text(source, "id").unwrap_or_default();
    let mut ancestor = None;
    let mut children: HashMap<&str, Vec<&Value>> = HashMap::new();
    for row in snapshots.iter().filter(|a| public(a, source)) {
        if parent(source, local).is_some_and(|id| row["id"] == id) {
            ancestor = Some(row);
        }
        if let Some(owner) = parent(row, local) {
            children.entry(owner).or_default().push(row);
        }
    }
    let mut seen = HashSet::from([source_id]);
    if let Some(id) = ancestor.and_then(|row| text(row, "id")) {
        seen.insert(id);
    }
    let mut result = vec![];
    let mut pending = vec![(source_id, 0)];
    while let Some((id, depth)) = pending.pop() {
        let Some(mut rows) = children.remove(id) else {
            continue;
        };
        rows.sort_unstable_by(|a, b| {
            is_busy(b)
                .cmp(&is_busy(a))
                .then_with(|| text(b, "updatedAt").cmp(&text(a, "updatedAt")))
                .then_with(|| text(a, "id").cmp(&text(b, "id")))
        });
        for row in rows {
            let Some(child) = text(row, "id") else {
                continue;
            };
            if seen.insert(child) {
                if result.len() >= MAX_WORKERS {
                    return (ancestor, result, true);
                }
                result.push((row, depth + 1));
                pending.push((child, depth + 1));
            }
        }
    }
    (ancestor, result, false)
}

async fn view(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
) -> Result<Value> {
    let app = manager.app()?;
    let local = app.transport.identity();
    let server = required(&local, "serverId")?;
    let id = required(agent, "id")?;
    let entry = app.providers.entry(required(agent, "provider")?).ok();
    let omp = entry
        .as_ref()
        .is_some_and(|e| e.enabled && e.spec.family == "omp");
    let snapshots = manager
        .list_workspace_snapshots(required(agent, "workspaceId")?)
        .await?;
    let (ancestor, workers, mut partial) = related(agent, server, &snapshots);
    let mut nodes = Vec::new();
    let ancestor = if let Some(other) = ancestor
        && desk::in_directory(workspace, required(other, "cwd")?).await
    {
        nodes.push(session_node(other, "parent", false, None));
        text(other, "id")
    } else {
        None
    };
    nodes.push(session_node(agent, "source", false, ancestor));
    let mut owners = HashMap::from([(id, agent)]);
    for (worker, depth) in workers {
        let Some(owner) = parent(worker, server).filter(|id| owners.contains_key(*id)) else {
            continue;
        };
        if !desk::in_directory(workspace, required(worker, "cwd")?).await {
            continue;
        }
        nodes.push(session_node(worker, "worker", depth == 1, Some(owner)));
        owners.insert(required(worker, "id")?, worker);
    }
    let catalog: Vec<_> = owners.keys().map(|id| json!({"id":id})).collect();
    let (mut children, unavailable) = manager
        .list_provider_subagent_activity_from_snapshots(&catalog)
        .await?;
    partial |= !unavailable.is_empty();
    let compact = if omp
        && unavailable.is_empty()
        && !children
            .iter()
            .any(|c| c["parentAgentId"] == id && c["status"] == "running")
    {
        compact_revision(agent)
    } else {
        None
    };
    children.retain(|c| {
        bounded(c, "id").is_some()
            && bounded(c, "parentAgentId").is_some_and(|p| owners.contains_key(p))
    });
    children.sort_unstable_by(|a, b| {
        (a["status"] != "running", a["parentAgentId"] != id)
            .cmp(&(b["status"] != "running", b["parentAgentId"] != id))
            .then_with(|| text(b, "updatedAt").cmp(&text(a, "updatedAt")))
            .then_with(|| text(a, "id").cmp(&text(b, "id")))
    });
    // Keep live work ahead of settled history when the view must be bounded.
    let mut extra = vec![];
    for running in [true, false] {
        for owner in &nodes {
            let Some(&source) = text(owner, "id").and_then(|s| owners.get(s)) else {
                continue;
            };
            let jobs = if running {
                array(&source["liveProviderTasks"])
            } else {
                array(&source[job_history::KEY])
            };
            for job in jobs {
                if nodes.len() + extra.len() >= MAX_NODES {
                    partial = true;
                    break;
                }
                if let Some(row) = job_node(source, job, running && source["id"] == id) {
                    extra.push(row);
                }
            }
        }
        for child in children
            .iter()
            .filter(|c| (c["status"] == "running") == running)
        {
            if nodes.len() + extra.len() >= MAX_NODES {
                partial = true;
                break;
            }
            let source = owners[text(child, "parentAgentId").unwrap()];
            extra.push(child_node(source, child, omp && source["id"] == id));
        }
    }
    nodes.extend(extra);
    let side = manager
        .constellation
        .status(context, agent, workspace)
        .await?;
    Ok(
        json!({"nodes":nodes,"partial":partial,"omp":omp,"identity":identity(agent),"usage":usage::view(agent,chrono::Utc::now().timestamp_millis()),"compact":compact,"model":entry.as_deref().and_then(|e|side::model(e,agent)),"side":side}),
    )
}

async fn reauthorize(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
) -> Result<Value> {
    let target =
        json!({"agentId":agent["id"],"cwd":agent["cwd"],"workspaceId":agent["workspaceId"]});
    let (current, directory) = desk::resolve(manager, context, &target).await?;
    ensure!(
        context.is_live()
            && !context.is_host_channel()
            && !context.is_routed()
            && context.principal()["kind"] == "owner"
            && context.allows("workspace.write")
            && context.allows("workspace.read")
            && directory["projectId"] == workspace["projectId"]
            && directory["cwd"] == workspace["cwd"]
            && identity(&current) == identity(agent),
        "Session or directory changed"
    );
    Ok(current)
}

async fn stop_worker(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<()> {
    let app = manager.app()?;
    let id = required(input, "id")?;
    let revision = required(input, "revision")?;
    let local = app.transport.identity();
    let server = required(&local, "serverId")?;
    ensure!(id != required(agent, "id")? && id.len() <= 512, STALE);
    manager.authorize(context.principal(), id).await?;
    let order = manager.prompt_order.lock(id).await;
    let lane = manager.lane(id).await.lock_owned().await;
    let cell = manager.cell(id).await?;
    let current = reauthorize(manager, context, agent, workspace).await?;
    let worker = manager.agent_snapshot(id).await?.context(STALE)?;
    ensure!(
        public(&worker, &current)
            && parent(&current, server) != Some(id)
            && parent(&worker, server) == text(&current, "id")
            && desk::in_directory(workspace, required(&worker, "cwd")?).await
            && context.is_live(),
        STALE
    );
    // Keep the same lane while moving the interrupt into daemon ownership.
    // Unlike operator Stop this must not withdraw sibling or remote delegations.
    let id = id.to_owned();
    let revision = revision.to_owned();
    let server = server.to_owned();
    tokio::spawn(async move {
        let (_order, _lane) = (order, lane);
        let _mutation = cell.mutation.lock().await;
        app.agents.drain_events(&cell).await?;
        {
            let data = cell.data.lock().await;
            let latest = &data.snapshot;
            ensure!(
                data.serves_runtime()
                    && !data.pending_replacement
                    && public(latest, &current)
                    && latest["cwd"] == worker["cwd"]
                    && parent(latest, &server) == text(&current, "id")
                    && worker_revision(latest).as_deref() == Some(revision.as_str()),
                STALE
            );
        }
        app.agents.interrupt_cell(&id, &cell).await.map(|_| ())
    })
    .await?
}

async fn control(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<()> {
    let app = manager.app()?;
    let id = required(agent, "id")?;
    let revision = required(input, "revision")?;
    let action = required(input, "action")?;
    let lane = manager.lane(id).await.lock_owned().await;
    let cell = manager.cell(id).await?;
    let _mutation = cell.mutation.lock().await;
    manager.drain_events(&cell).await?;
    let current = reauthorize(manager, context, agent, workspace).await?;
    let session = {
        let data = cell.data.lock().await;
        ensure!(
            data.serves_runtime() && !data.pending_replacement && live(&current),
            STALE
        );
        data.session.clone().context(STALE)?
    };
    if action == "stopJob" {
        let token = Uuid::parse_str(revision)?;
        let target = required(input, "id")?;
        ensure!(
            session
                .provider_tasks()
                .iter()
                .any(|j| j["token"] == revision
                    && bounded(j, "id").or_else(|| bounded(j, "token")) == Some(target)),
            STALE
        );
        return tokio::spawn(async move {
            let _lane = lane;
            session.stop_provider_task(token).await
        })
        .await?;
    }
    let entry = app.providers.entry(required(&current, "provider")?)?;
    ensure!(
        entry.enabled && entry.spec.family == "omp",
        "This action requires OMP"
    );
    let children = manager.subagents(id).await?;
    ensure!(context.is_live(), STALE);
    match action {
        "stopNative" => {
            let target = required(input, "id")?;
            ensure!(
                children.iter().any(|child| child["id"] == target
                    && subagent_revision(&current, child).as_deref() == Some(revision)),
                STALE
            );
            let command = session
                .prepare_out_of_band(&json!(format!("/subagent-cancel {target}")))
                .context(STALE)?;
            let work = manager.update_admission.enter()?;
            tokio::spawn(async move {
                let (_lane, _work) = (lane, work);
                command.await
            })
            .await?
        }
        "compact" => {
            ensure!(
                compact_revision(&current).as_deref() == Some(revision)
                    && !children.iter().any(|child| child["status"] == "running"),
                STALE
            );
            // Only admit the built-in command. Its provider implementation checks
            // native support and delivers the outcome to the original timeline.
            let prompt = json!("/compact");
            ensure!(
                session.prepare_out_of_band(&prompt).is_some(),
                "OMP compaction is unavailable"
            );
            let result = manager
                .dispatch_prompt_unlocked_gated(
                    id,
                    &cell,
                    &json!({"prompt":prompt,"requireIdle":true}),
                    Some(&mut None),
                    None,
                )
                .await?;
            ensure!(
                result["disposition"] == "out_of_band",
                "OMP compaction was not accepted"
            );
            Ok(())
        }
        _ => bail!("Unknown work action"),
    }
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let action = required(input, "action")?;
    if action == "get" {
        return view(manager, context, agent, workspace).await;
    }
    ensure!(
        context.is_live()
            && context.allows("workspace.write")
            && input["identity"] == identity(agent),
        STALE
    );
    match action {
        "ask" | "preview" | "cancelQuestion" => {
            return side::execute(manager, context, agent, workspace, input).await;
        }
        "stopWorker" => stop_worker(manager, context, agent, workspace, input).await?,
        "stopJob" | "stopNative" | "compact" => {
            control(manager, context, agent, workspace, input).await?
        }
        _ => bail!("Unknown work action"),
    }
    Ok(json!({"accepted":true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tree_ignores_remote_hidden_detached_and_cross_workspace_children_and_breaks_cycles() {
        let source = json!({"id":"a","workspaceId":"w","labels":{"paseo.parent-agent-id":"p"}});
        let row = |id: &str, parent: &str| json!({"id":id,"workspaceId":"w","labels":{"paseo.parent-agent-id":parent}});
        let mut snapshots = vec![
            row("p", "a"),
            row("b", "a"),
            row("c", "b"),
            row("foreign", "a"),
            row("remote", "a"),
            row("internal", "a"),
            row("archived", "a"),
            row("other", "p"),
        ];
        snapshots[3]["workspaceId"] = json!("other");
        snapshots[4]["labels"]["paseo.parent-server-id"] = json!("other");
        snapshots[5]["internal"] = json!(true);
        snapshots[6]["archivedAt"] = json!("then");
        let (parent, rows, partial) = related(&source, "host", &snapshots);
        assert_eq!(parent.unwrap()["id"], "p");
        assert!(!partial);
        assert_eq!(rows, vec![(&snapshots[1], 1), (&snapshots[2], 2)]);
    }
    #[test]
    fn native_revival_and_worker_steer_revoke_old_offers() {
        let mut owner = json!({"_live":true,"id":"a","provider":"omp","lifecycle":"running","activeTurnId":"first"});
        let mut child = json!({"parentAgentId":"a","id":"task","provider":"omp","status":"running","toolCallId":"old"});
        let stop = subagent_revision(&owner, &child).unwrap();
        child["toolCallId"] = json!("new");
        assert_ne!(subagent_revision(&owner, &child), Some(stop));
        child["id"] = json!("other /command");
        assert!(subagent_revision(&owner, &child).is_none());
        let turn = worker_revision(&owner).unwrap();
        owner["lastUserMessageAt"] = json!("later");
        assert_ne!(worker_revision(&owner), Some(turn));
        owner["queuedMessages"] = json!([{}]);
        assert!(worker_revision(&owner).is_none());
    }
    #[test]
    fn only_a_live_idle_unencumbered_session_can_offer_compaction() {
        let mut agent = json!({"_live":true,"lifecycle":"idle"});
        let initial = compact_revision(&agent).unwrap();
        agent["lastTurnId"] = json!("new");
        assert_ne!(compact_revision(&agent), Some(initial));
        for key in ["pendingPermissions", "queuedMessages", "liveProviderTasks"] {
            agent[key] = json!([{}]);
            assert!(compact_revision(&agent).is_none());
            agent[key] = Value::Null;
        }
        agent["_live"] = json!(false);
        assert!(compact_revision(&agent).is_none());
    }
}
