//! Model comparison and explicit, same-account OMP recovery. A proposal is a
//! precondition for exactly one model change, never permission to send work.
mod history;
#[cfg(test)]
mod tests;

use super::{AgentManager, desk, missions, required, routing, rules, text};
use crate::{providers::api::UnloadReadiness, transport::RequestContext};
use anyhow::{Context, Result, ensure};
use history::History;
pub(super) use history::capture;
use psess_protocol::agent_team::Role;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::Arc,
};

const MAX_SESSIONS: usize = 128;
const CHANGED: &str = "Routing changed. Refresh the team and review the new proposal.";

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn permitted(context: &RequestContext) -> bool {
    context.is_live()
        && !context.is_host_channel()
        && !context.is_routed()
        && context.principal()["kind"] == "owner"
        && [
            "workspace.read",
            "workspace.write",
            "automation.manage",
            "daemon.read",
        ]
        .iter()
        .all(|p| context.allows(p))
}

fn idle(agent: &Value) -> bool {
    matches!(text(agent, "lifecycle"), Some("idle" | "error"))
        && agent["archivedAt"].is_null()
        && agent["internal"] != true
        && agent["activeTurnId"].is_null()
        && agent["activeTurn"].is_null()
        && agent["activeForegroundTurnId"].is_null()
        && array(&agent["pendingPermissions"]).is_empty()
        && array(&agent["queuedMessages"]).is_empty()
}

fn eligible(task: &Value, agent: &Value) -> bool {
    matches!(text(task, "lane"), Some("backlog" | "blocked"))
        && task["queued"] == false
        && task["wave"].is_null()
        && task["paused"] != true
        && task["spec"]["provider"] == agent["provider"]
        && task["workspaceId"] == agent["workspaceId"]
        && task["cwd"] == agent["cwd"]
}

fn native(id: &str) -> Option<&str> {
    let (p, m) = id.split_once('/')?;
    (!p.is_empty()
        && !m.is_empty()
        && routing::valid_model(id)
        && !id
            .chars()
            .any(|c| matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')))
    .then_some(p)
}

// Do not classify arbitrary tool errors or a failure on the previous model as
// an outage of the currently selected model. No diagnostics leave the daemon.
fn failure(agent: &Value, model: &str) -> Option<&'static str> {
    if agent["lastTurnOutcome"] != "turn_failed" || !agent["lastTurnId"].is_string() {
        return None;
    }
    let turn = array(&agent["inspectorSamples"]["turns"])
        .iter()
        .rev()
        .find(|t| t["id"] == agent["lastTurnId"])?;
    if turn["model"] != model || turn["mixedModels"] == true {
        return None;
    }
    let error = &agent["lastError"];
    let code = text(error, "code").unwrap_or_default();
    match error["status"]
        .as_u64()
        .or_else(|| error["statusCode"].as_u64())
    {
        Some(429) => return Some("limit"),
        Some(503 | 529) => return Some("outage"),
        _ => {}
    }
    let message = error
        .as_str()
        .or_else(|| text(error, "message"))
        .unwrap_or_default();
    let message = message[..message.floor_char_boundary(2048)].to_ascii_lowercase();
    if matches!(
        code,
        "insufficient_quota" | "rate_limit_exceeded" | "quota_exceeded"
    ) || [
        "rate limit",
        "rate_limit",
        "quota exceeded",
        "quota exhausted",
        "insufficient_quota",
        "usage limit",
        "too many requests",
        "http 429",
    ]
    .iter()
    .any(|s| message.contains(s))
    {
        Some("limit")
    } else if matches!(
        code,
        "model_not_found" | "model_unavailable" | "overloaded_error"
    ) || [
        "model not found",
        "model unavailable",
        "model is unavailable",
        "model is overloaded",
        "model_not_found",
        "overloaded_error",
        "service unavailable",
        "http 503",
        "http 529",
    ]
    .iter()
    .any(|s| message.contains(s))
    {
        Some("outage")
    } else {
        None
    }
}

fn card_failure(task: &Value, snapshots: &[Value], model: &str) -> Option<&'static str> {
    let last = array(&task["attempts"]).last()?;
    if last["model"] != model || last["provider"] != task["spec"]["provider"] {
        return None;
    }
    if last["outcome"] == "unavailable" {
        return Some("outage");
    }
    if last["outcome"] != "failed" || !last["turnId"].is_string() {
        return None;
    }
    let worker = snapshots.iter().find(|s| {
        s["id"] == last["agentId"]
            && s["labels"]["passession.mission-attempt"] == s["id"]
            && s["cwd"] == task["cwd"]
            && s["workspaceId"] == task["workspaceId"]
            && s["provider"] == last["provider"]
            && s["lastTurnId"] == last["turnId"]
    })?;
    failure(worker, model)
}

fn role(agent: &Value) -> Role {
    Role::ALL
        .into_iter()
        .find(|r| agent["labels"]["passession.team-role"] == r.id())
        .unwrap_or(Role::Lead)
}

// OMP selectors may append an explicit effort. Prefer exact IDs (including
// colons). Never silently discard an effort to make a fallback eligible.
fn selector<'a>(
    value: &'a str,
    catalog: &BTreeMap<&str, &Value>,
    effort: Option<&str>,
) -> Option<&'a str> {
    if catalog.contains_key(value) {
        return Some(value);
    }
    let (id, suffix) = value.rsplit_once(':')?;
    (Some(suffix) == effort && catalog.contains_key(id)).then_some(id)
}

struct Recovery<'a> {
    provider: &'a str,
    native: &'a str,
    account: Option<&'a Value>,
    failed: Option<&'a str>,
    catalog: BTreeMap<&'a str, &'a Value>,
    policy: &'a routing::Policy,
    roles: &'a BTreeMap<String, String>,
    rules: &'a rules::ProjectRules,
    session_role: Option<&'a str>,
    scope: String,
}

impl Recovery<'_> {
    fn quota(&self, id: &str) -> Option<(u8, Option<&str>)> {
        self.account.and_then(|a| routing::quota(a, Some(id)))
    }

    fn choices(
        &self,
        history: &History<'_>,
        role: Role,
        mission: bool,
        model: &str,
        effort: Option<&str>,
    ) -> Vec<Value> {
        let mut picks = Vec::new();
        let pin = self.policy.pin(role);
        let rule = self.rules.model.as_str();
        let key = if mission {
            "task"
        } else {
            self.session_role
                .or_else(|| rule.strip_prefix('@'))
                .unwrap_or("default")
        };
        let chain = self.roles.get(key).or_else(|| self.roles.get("default"));
        let preferred = chain
            .into_iter()
            .flat_map(|s| s.split(','))
            .take(32)
            .filter_map(|s| selector(s.trim(), &self.catalog, effort))
            .collect::<Vec<_>>();
        let pool = &self.policy.candidates;
        let candidates = pool
            .iter()
            .map(String::as_str)
            .chain(preferred.iter().copied())
            .chain(std::iter::once(rule));
        for id in candidates {
            if id == model
                || self.failed == Some(id)
                || native(id) != Some(self.native)
                || pin.is_some_and(|pin| pin != id)
                || (!pool.is_empty() && !pool.iter().any(|p| p == id))
                || picks.iter().any(|(_, _, candidate, _, _)| *candidate == id)
            {
                continue;
            }
            let Some(target) = self.catalog.get(id) else {
                continue;
            };
            if let Some(effort) = effort
                && !(effort == "off" && target["thinkingOptions"].is_null())
                && !array(&target["thinkingOptions"])
                    .iter()
                    .any(|o| o["id"] == effort)
            {
                continue;
            }
            let left = self.quota(id).map(|(n, _)| n);
            let estimate = history.estimate(
                self.provider,
                id,
                if mission { "mission" } else { role.id() },
            );
            let Some(score) = self.policy.score(role, left, estimate) else {
                continue;
            };
            let (priority, source) = if pin == Some(id) {
                (0, "pin")
            } else if rule == id {
                (1, "rules")
            } else if let Some(index) = preferred.iter().position(|&p| p == id) {
                (index + 2, "role")
            } else {
                (usize::MAX, "routing")
            };
            picks.push((priority, score, id, left, source));
        }
        picks.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        picks
            .into_iter()
            .take(4)
            .map(|(_, _, id, left, source)| json!({"model":id,"left":left,"source":source}))
            .collect()
    }

    fn offer(
        &self,
        agent: &Value,
        history: &History<'_>,
        task: Option<&Value>,
        model: &str,
        failed: Option<&str>,
        revision: &Value,
    ) -> Result<Value> {
        if native(model) != Some(self.native) {
            return Ok(Value::Null);
        }
        let quota = self.quota(model);
        let left = quota.map(|(n, _)| n);
        let reason = if self
            .account
            .is_some_and(|a| a["analytics"]["authFailure"] == true)
        {
            Some("account")
        } else if left == Some(0) {
            Some("quota")
        } else if !self.catalog.contains_key(model) {
            Some("missing")
        } else if failed.is_some() {
            failed
        } else if left.is_some_and(|n| n <= self.policy.reserve) {
            Some("reserve")
        } else {
            None
        };
        let Some(reason) = reason else {
            return Ok(json!({"left":left}));
        };
        let role = task.map_or_else(
            || role(agent),
            |task| {
                if array(&task["spec"]["scopes"]).is_empty() {
                    Role::Review
                } else {
                    Role::Implement
                }
            },
        );
        // A mission worker owns its selector and runs at provider-default effort.
        let effort = if task.is_some() {
            None
        } else {
            text(&agent["runtimeInfo"], "thinkingOptionId")
                .or_else(|| text(&agent["config"], "thinkingOptionId"))
        };
        let choices = if reason != "account" && (task.is_some() || idle(agent)) {
            self.choices(history, role, task.is_some(), model, effort)
        } else {
            Vec::new()
        };
        let mut result = json!({"reason":reason,"left":left,"reset":quota.and_then(|(_,reset)|reset),"choices":choices,
            "busy":task.is_none() && !idle(agent),"effort":effort});
        if !choices.is_empty() {
            result["proposal"] = json!(digest(&(
                &self.scope,
                model,
                &result,
                task.map(|t| (&t["id"], revision))
            ))?);
        }
        Ok(result)
    }
}

fn digest(value: &impl serde::Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

// Bind to the exact runtime/account, including automatic vs explicit selection.
// The client sees a digest only, never account IDs, options or launch data.
fn identity(agent: &Value, live: &Value) -> Result<String> {
    digest(&(
        &agent["id"],
        &agent["workspaceId"],
        &agent["cwd"],
        &agent["provider"],
        &agent["updatedAt"],
        &agent["lastTurnId"],
        &agent["persistence"]["sessionId"],
        &live["sessionKey"],
        &live["model"],
        &live["activeUsageCredential"],
        &live["oauthTargets"],
        array(&agent["runtimeInfo"]["features"])
            .iter()
            .find(|f| f["id"] == "oauth_account")
            .map(|f| &f["value"]),
    ))
}

async fn switch(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    live: &Value,
    target: &str,
) -> Result<()> {
    let id = required(agent, "id")?;
    let _resident = manager.keep_runtime(id).await;
    let lane = manager.lane(id).await;
    let _lane = lane.try_lock().context(CHANGED)?;
    let cell = manager.cell(id).await?;
    let _mutation = cell.mutation.try_lock().context(CHANGED)?;
    manager.drain_events(&cell).await?;
    let session = manager.session(id).await?.context(CHANGED)?;
    ensure!(
        session.unload_readiness().await == UnloadReadiness::Ready
            && cell.stage.lock().await.is_none()
            && !manager.message_delivery.has_pending_delivery(id).await,
        "This run changed; refresh before continuing"
    );
    {
        let data = cell.data.lock().await;
        ensure!(
            data.serves_runtime()
                && !data.pending_replacement
                && idle(&data.snapshot)
                && identity(&data.snapshot, &session.usage_session().context(CHANGED)?)?
                    == identity(agent, live)?
                && permitted(context),
            CHANGED
        );
    }
    manager
        .change_model(&cell, session.as_ref(), Some(target))
        .await
        .context("Model switch not confirmed; refresh before continuing")?;
    ensure!(
        session
            .usage_session()
            .is_some_and(|s| s["model"] == target),
        "Model switch not confirmed; refresh before continuing"
    );
    Ok(())
}

fn account_ambiguous(live: &Value, reports: &Value, native: &str) -> bool {
    routing::active_account(array(reports), "omp", native).is_none()
        && (!array(&live["oauthTargets"]).is_empty()
            || live["activeUsageCredential"].is_number()
            || array(reports)
                .iter()
                .any(|r| r["sourceId"] == "omp" && r["analytics"]["provider"] == native))
}

struct Review<'a> {
    manager: &'a AgentManager,
    context: &'a RequestContext,
    agent: &'a Value,
    workspace: &'a Value,
    board: &'a Value,
    project: &'a str,
    provider: &'a str,
}

impl Review<'_> {
    async fn recovery(
        &self,
        data: &mut Value,
        history: &mut History<'_>,
        snapshots: &[Value],
        input: &Value,
    ) -> Result<()> {
        let Self {
            manager,
            context,
            agent,
            workspace,
            board,
            project,
            provider,
        } = *self;
        let app = manager.app()?;
        let entry = app.providers.entry(provider)?;
        let id = required(agent, "id")?;
        let cwd = required(agent, "cwd")?;
        let directory = required(agent, "workspaceId")?;
        let action = required(input, "action")?;
        let writing = action != "load";
        let usage = app.usage_context().await?;
        let Some(live) = usage.sessions.iter().find(|s| {
            s["agentId"] == id && s["provider"] == provider && s["_runtimeUnavailable"] != true
        }) else {
            data["status"] = json!("offline");
            return Ok(());
        };
        let Some((model, native)) = text(live, "model").and_then(|m| Some((m, native(m)?))) else {
            data["status"] = json!("offline");
            return Ok(());
        };
        data["model"] = json!(model);
        let request = json!({"agentId":id,"analytics":true,"forceRefresh":writing});
        let (catalog, reports, roles, rules, policy) = tokio::join!(
            app.providers.catalog(provider, Some(Path::new(cwd)), true),
            app.usage
                .list_reports(&request, &usage, context.cancellation()),
            async {
                if context.allows("daemon.manage") {
                    rules::model_roles(manager, agent, workspace).await
                } else {
                    Ok(BTreeMap::new())
                }
            },
            rules::load(&app.home, project),
            routing::fallback_policy(&app.home, project, provider, native)
        );
        ensure!(permitted(context), "Session tool not permitted");
        data["status"] = json!("unavailable");
        let (Ok(catalog), Ok(reports), Ok(roles), Ok(rules), Ok((revision, policy))) =
            (catalog, reports, roles, rules, policy)
        else {
            return Ok(());
        };
        if catalog["status"] != "ready" || !(1..=4096).contains(&array(&catalog["models"]).len()) {
            return Ok(());
        }
        if account_ambiguous(live, &reports, native) {
            data["status"] = json!("account");
            return Ok(());
        }
        let account = routing::active_account(array(&reports), "omp", native);
        data["status"] = json!(if account.is_some() {
            "active"
        } else {
            "unmetered"
        });
        let failed = failure(agent, model);
        let market = Recovery {
            provider,
            native,
            account,
            roles: &roles,
            rules: &rules,
            policy: &policy,
            failed: failed.map(|_| model),
            session_role: text(&agent["config"], "model").and_then(|id| id.strip_prefix('@')),
            scope: digest(&(
                context.source_id(),
                context.session_id(),
                project,
                identity(agent, live)?,
                account.map(|a| &a["id"]),
                &revision,
                &roles,
                &rules.model,
                &rules.effort,
            ))?,
            catalog: array(&catalog["models"])
                .iter()
                .filter(|m| m["isSelectable"] != false)
                .filter_map(|m| Some((text(m, "id")?, m)))
                .collect(),
        };
        let current = market.offer(agent, history, None, model, failed, &board["revision"])?;
        for (index, task) in array(&board["tasks"]).iter().enumerate() {
            if !eligible(task, agent) {
                continue;
            }
            let assigned = required(&task["spec"], "model")?;
            let issue =
                card_failure(task, snapshots, assigned).or(failed.filter(|_| model == assigned));
            let offer = market.offer(
                agent,
                history,
                Some(task),
                assigned,
                issue,
                &board["revision"],
            )?;
            if offer["reason"].is_string() {
                history.cards[index]["offer"] = offer;
            }
        }
        if !writing {
            data["current"] = current;
            return Ok(());
        }
        let task = if action == "reassign" {
            Some(
                array(&board["tasks"])
                    .iter()
                    .position(|t| t["id"] == input["id"])
                    .context(CHANGED)?,
            )
        } else {
            None
        };
        let offer = task.map_or(&current, |i| &history.cards[i]["offer"]);
        let target = required(input, "model")?;
        ensure!(
            input["proposal"].is_string()
                && offer["proposal"] == input["proposal"]
                && array(&offer["choices"])
                    .iter()
                    .any(|c| c["model"] == target),
            CHANGED
        );
        let _admission = manager.update_admission.enter()?;
        let _team = manager.team_locks.lock(project).await;
        ensure!(
            entry.enabled
                && entry.spec.family == "omp"
                && Arc::ptr_eq(&entry, &app.providers.entry(provider)?)
                && routing::fallback_policy(&app.home, project, provider, native)
                    .await?
                    .0
                    == revision
                && rules::load(&app.home, project).await? == rules
                && (!context.allows("daemon.manage") || {
                    let fresh = manager.agent_snapshot(id).await?.context(CHANGED)?;
                    fresh["provider"] == agent["provider"]
                        && fresh["workspaceId"] == agent["workspaceId"]
                        && fresh["cwd"] == agent["cwd"]
                        && rules::model_roles(manager, &fresh, workspace).await? == roles
                })
                && app
                    .projects
                    .workspace(directory)
                    .await?
                    .is_some_and(|w| w["archivedAt"].is_null()
                        && w["projectId"] == project
                        && w["cwd"] == workspace["cwd"])
                && desk::in_directory(workspace, cwd).await
                && app
                    .projects
                    .project(project)
                    .await?
                    .is_some_and(|p| p["archivedAt"].is_null())
                && permitted(context),
            CHANGED
        );
        if let Some(index) = task {
            let fresh = manager.agent_snapshot(id).await?.context(CHANGED)?;
            let runtime = manager
                .session(id)
                .await?
                .and_then(|s| s.usage_session())
                .context(CHANGED)?;
            ensure!(
                fresh["archivedAt"].is_null()
                    && identity(&fresh, &runtime)? == identity(agent, live)?
                    && permitted(context),
                CHANGED
            );
            let card = &board["tasks"][index];
            let mut request = json!({"action":"save","id":card["id"],"revision":board["revision"],"spec":card["spec"]});
            request["spec"]["model"] = json!(target);
            missions::execute(manager, context, agent, workspace, &request).await?;
        } else {
            switch(manager, context, agent, live, target).await?;
        }
        data["model"] = json!(target);
        data["applied"] = json!(true);
        Ok(())
    }
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(permitted(context), "Session tool not permitted");
    let action = required(input, "action")?;
    let writing = action != "load";
    ensure!(
        !writing || (matches!(action, "switch" | "reassign") && input["confirmed"] == true),
        "Unknown or unconfirmed model action"
    );
    let app = manager.app()?;
    let project = required(workspace, "projectId")?;
    let provider = required(agent, "provider")?;
    let directory = required(agent, "workspaceId")?;
    let entry = app.providers.entry(provider)?;
    let family = entry.spec.family.as_str();
    let board = missions::current(manager, project).await?;
    let mut snapshots = manager.list_workspace_snapshots(directory).await?;
    snapshots.retain(|s| s["internal"] != true && s["workspaceId"] == directory);
    let partial = snapshots.len() > MAX_SESSIONS;
    if partial {
        snapshots.select_nth_unstable_by(MAX_SESSIONS, |a, b| {
            text(b, "lastActivityAt")
                .cmp(&text(a, "lastActivityAt"))
                .then_with(|| text(a, "id").cmp(&text(b, "id")))
        });
        snapshots.truncate(MAX_SESSIONS);
    }
    let entries = app.providers.entries();
    let families = entries
        .iter()
        .map(|e| (e.spec.id.as_str(), e.spec.family.as_str()))
        .collect::<HashMap<_, _>>();
    let mut history = history::collect(&board, &snapshots, &families);
    let mut data = json!({"projectId":project,"provider":provider,"family":family,"partial":partial || history.partial,
        "model":text(&agent["runtimeInfo"],"model").or_else(||text(&agent["config"],"model")),"status":"secondary"});
    if !writing {
        data["metrics"] = Value::Array(history.metrics());
    }
    if entry.enabled && family == "omp" {
        Review {
            manager,
            context,
            agent,
            workspace,
            board: &board,
            project,
            provider,
        }
        .recovery(&mut data, &mut history, &snapshots, input)
        .await?;
    }
    if writing {
        ensure!(data["applied"] == true, CHANGED);
    } else {
        data["cards"] = Value::Array(history.cards);
    }
    Ok(data)
}
