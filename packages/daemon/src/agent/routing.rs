//! Opt-in project team routing. This module never selects credentials, changes a
//! provider session, or starts work. Team changes go through the team revision gate.
use super::{AgentManager, required, storage, teams, text};
use crate::{providers::pi_omp::omp_worker_usage, transport::RequestContext};
use anyhow::{Context, Result, ensure};
use psess_protocol::agent_team::Role;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};
use tokio::io::AsyncReadExt;

const MAX_CANDIDATES: usize = 32;
const MAX_BUDGET: u64 = 1_000_000_000;
const MAX_POLICY_BYTES: u64 = 32 * 1024;

#[derive(Default, Deserialize, Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Keep,
    Auto,
    Pin,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    mode: Mode,
    pin: Option<String>,
    budget: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Goal {
    Balanced,
    Speed,
    Economy,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    pub(super) candidates: Vec<String>,
    pub(super) reserve: u8,
    goal: Goal,
    roles: BTreeMap<String, Rule>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            candidates: Vec::new(),
            reserve: 10,
            goal: Goal::Balanced,
            roles: Role::ALL
                .into_iter()
                .map(|role| (role.id().into(), Rule::default()))
                .collect(),
        }
    }
}

impl Policy {
    fn validate(&self) -> Result<()> {
        let mut unique = HashSet::new();
        ensure!(
            self.candidates.len() <= MAX_CANDIDATES
                && self
                    .candidates
                    .iter()
                    .all(|id| { valid_model(id) && unique.insert(id) }),
            "Select up to 32 distinct models"
        );
        ensure!(
            self.reserve <= 100 && self.roles.len() == Role::ALL.len(),
            "Invalid routing policy"
        );
        for role in Role::ALL {
            let rule = self.roles.get(role.id()).context("Missing team role")?;
            ensure!(
                rule.budget.is_none_or(|n| (1..=MAX_BUDGET).contains(&n)),
                "Invalid task budget"
            );
            ensure!(
                match rule.mode {
                    Mode::Pin => rule
                        .pin
                        .as_ref()
                        .is_some_and(|id| self.candidates.contains(id)),
                    Mode::Auto => !self.candidates.is_empty() && rule.pin.is_none(),
                    Mode::Keep => rule.pin.is_none(),
                },
                "Choose a permitted model before enabling routing"
            );
        }
        Ok(())
    }
}

pub(super) fn valid_model(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && !id.starts_with(['-', '@'])
        && !id.contains([',', '*', '?', '[', ']'])
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    revision: String,
    policy: Policy,
}

async fn read(path: &Path) -> Result<Saved> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_POLICY_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() as u64 <= MAX_POLICY_BYTES,
        "Routing policy too large"
    );
    let saved: Saved = serde_json::from_slice(&bytes).context("Invalid routing policy")?;
    saved.policy.validate()?;
    Ok(saved)
}

#[derive(Default)]
struct Mean {
    sum: u64,
    n: u64,
}

impl Mean {
    fn add(&mut self, value: u64) {
        self.sum = self.sum.saturating_add(value);
        self.n += 1;
    }
    fn average(&self) -> Option<u64> {
        self.sum.checked_div(self.n)
    }
}

#[derive(Default)]
struct Samples {
    time: Mean,
    tokens: Mean,
}

#[derive(Default)]
struct Model {
    tokens: u64,
    child_tokens: u64,
    usd_micros: Mean,
    turns: Samples,
    roles: [Samples; Role::ALL.len()],
}

impl Model {
    fn record_cost(&mut self, usd: &Value) {
        if let Some(amount) = usd.as_f64().filter(|n| *n > 0.) {
            self.usd_micros.add((amount * 1_000_000.).round() as u64);
        }
    }

    fn sample(&mut self, role: Option<Role>, ms: Option<u64>, tokens: Option<u64>) {
        for samples in
            std::iter::once(&mut self.turns).chain(role.map(|r| &mut self.roles[r as usize]))
        {
            if let Some(ms) = ms {
                samples.time.add(ms);
            }
            if let Some(tokens) = tokens {
                samples.tokens.add(tokens);
            }
        }
    }

    fn estimate(&self, role: Role) -> (Option<u64>, Option<u64>) {
        let specific = &self.roles[role as usize];
        (
            specific
                .tokens
                .average()
                .or_else(|| self.turns.tokens.average()),
            specific
                .time
                .average()
                .or_else(|| self.turns.time.average()),
        )
    }
}

#[derive(Default)]
struct Measurements {
    models: BTreeMap<String, Model>,
    seen: HashSet<String>,
    total: u64,
    children: u64,
    partial: bool,
}

fn tokens(usage: &Value, family: &str) -> Option<u64> {
    let total = usage["inputTokens"]
        .as_u64()?
        .checked_add(usage["outputTokens"].as_u64()?)?;
    // Codex includes cached input in inputTokens, unlike Claude and OMP.
    if family == "codex" {
        Some(total)
    } else {
        total.checked_add(usage["cachedInputTokens"].as_u64().unwrap_or(0))
    }
}

fn role_for(id: &str) -> Option<Role> {
    Role::ALL.into_iter().find(|role| role.id() == id)
}

impl Measurements {
    fn include_children(mut self, other: Self) -> Self {
        self.total = self.total.saturating_add(other.total);
        self.children = self.children.saturating_add(other.total);
        self.partial |= other.partial;
        self
    }

    fn account(&mut self, model: &str, amount: u64, child: bool, current_tree: bool) {
        if current_tree {
            self.total = self.total.saturating_add(amount);
            if child {
                self.children = self.children.saturating_add(amount);
            }
        }
        let row = self.models.entry(model.to_owned()).or_default();
        row.tokens = row.tokens.saturating_add(amount);
        if child {
            row.child_tokens = row.child_tokens.saturating_add(amount);
        }
    }

    fn session(&mut self, snapshot: &Value, usage: &Value, family: &str, tree: bool, root: &str) {
        let analytics = &usage["usageAnalytics"];
        if analytics["forked"] == true {
            self.partial = true;
            return;
        }
        if let Some(id) = text(usage, "nativeUsageSession")
            .or_else(|| text(&snapshot["persistence"], "sessionId"))
            && !self.seen.insert(id.to_owned())
        {
            return;
        }
        let labels = &snapshot["labels"];
        let role = text(labels, "passession.team-role").and_then(role_for);
        let child = snapshot["id"] != root && labels["paseo.parent-agent-id"].is_string();
        let turns = snapshot["inspectorSamples"]["turns"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let breakdown = analytics["models"].as_array();
        let managed = role.is_some() && labels["passession.team-project"].is_string();
        let mut previous = if managed && turns.len() == 1 && breakdown.is_none() {
            // Linked assignments start a fresh native session, unlike a resumed
            // parent. A finished worker may have unloaded since the last poll.
            Some(0)
        } else {
            None
        };
        let mut measured = false;
        for turn in turns {
            let raw = tokens(&turn["usage"], family);
            let amount = if family == "omp" {
                // OMP usage is cumulative. Missing baselines or a reset cannot be
                // charged to a single turn or to its final selected model.
                let delta = raw
                    .zip(previous)
                    .and_then(|(end, start)| end.checked_sub(start));
                previous = raw;
                delta
            } else {
                raw
            }
            .filter(|n| *n > 0);
            let Some(model) = text(turn, "model").filter(|s| valid_model(s)) else {
                self.partial = true;
                continue;
            };
            if let Some(amount) = amount
                && breakdown.is_none()
            {
                self.account(model, amount, child, tree);
                measured = true;
            }
            if turn["outcome"] == "turn_completed" {
                let ms = turn["endMs"]
                    .as_u64()
                    .zip(turn["startMs"].as_u64())
                    .and_then(|(end, start)| end.checked_sub(start))
                    .filter(|ms| *ms > 0);
                self.models
                    .entry(model.to_owned())
                    .or_default()
                    .sample(role, ms, amount);
            }
        }
        if let Some(rows) = breakdown {
            let mut sum = 0_u64;
            for row in rows {
                if let Some((id, amount)) = text(row, "model")
                    .filter(|s| valid_model(s))
                    .zip(row["tokens"].as_u64())
                {
                    self.account(id, amount, child, tree);
                    sum = sum.saturating_add(amount);
                    // A single completed managed assignment can have no preceding
                    // inspector sample. The verified session breakdown is then exact.
                    if rows.len() == 1
                        && turns.len() == 1
                        && turns[0]["outcome"] == "turn_completed"
                        && turns[0]["model"] == id
                        && analytics["partial"] != true
                        && analytics["totalTokens"].as_u64() == Some(amount)
                        && amount > 0
                        && managed
                    {
                        let row = self.models.get_mut(id).unwrap();
                        row.sample(role, None, Some(amount));
                        row.record_cost(&snapshot["lastUsage"]["totalCostUsd"]);
                    }
                }
            }
            self.partial |=
                analytics["partial"] == true || analytics["totalTokens"].as_u64() != Some(sum);
        } else {
            self.partial = true;
            if !measured
                && family != "omp"
                && turns.is_empty()
                && let Some(model) =
                    text(&snapshot["runtimeInfo"], "model").filter(|s| valid_model(s))
                && let Some(amount) = tokens(&snapshot["lastUsage"], family)
            {
                self.account(model, amount, child, tree);
            }
        }
    }

    fn worker(&mut self, journal: &Value, completed: bool, role: Option<Role>, tree: bool) {
        let Some(id) = text(journal, "id") else {
            self.partial = true;
            return;
        };
        if !self.seen.insert(id.to_owned()) {
            return;
        }
        let Some(models) = journal["models"].as_object() else {
            self.partial = true;
            return;
        };
        self.partial |= journal["partial"] == true || models.is_empty();
        for (model, amount) in models {
            let Some(amount) = amount.as_u64().filter(|_| valid_model(model)) else {
                self.partial = true;
                continue;
            };
            self.account(model, amount, true, tree);
            if completed && amount > 0 && models.len() == 1 && journal["partial"] != true {
                let row = self.models.get_mut(model).unwrap();
                row.sample(role, journal["durationMs"].as_u64(), Some(amount));
                row.record_cost(&journal["usd"]);
            }
        }
    }
}

fn descendants<'a>(snapshots: &'a [Value], root: &'a str) -> HashSet<&'a str> {
    let mut children = HashMap::<&str, Vec<&str>>::new();
    for row in snapshots {
        if let Some((parent, id)) =
            text(&row["labels"], "paseo.parent-agent-id").zip(text(row, "id"))
        {
            children.entry(parent).or_default().push(id);
        }
    }
    let mut tree = HashSet::from([root]);
    let mut todo = vec![root];
    while let Some(id) = todo.pop() {
        for &child in children.get(id).into_iter().flatten() {
            if tree.insert(child) {
                todo.push(child);
            }
        }
    }
    tree
}

async fn measure(
    manager: &AgentManager,
    agent: &Value,
    sessions: &[Value],
    family: &str,
    project: &str,
) -> Result<Measurements> {
    let app = manager.app()?;
    let mut snapshots = manager
        .list_workspace_snapshots(required(agent, "workspaceId")?)
        .await?;
    snapshots.retain(|s| s["internal"] != true && s["id"].is_string());
    let root = required(agent, "id")?;
    let tree: HashSet<String> = descendants(&snapshots, root)
        .into_iter()
        .map(str::to_owned)
        .collect();
    // A linked child can use another provider profile. Its usage belongs to the
    // tree total but not to this account's model performance history.
    snapshots.retain(|s| {
        s["provider"] == agent["provider"] || text(s, "id").is_some_and(|id| tree.contains(id))
    });
    snapshots.sort_by(|a, b| {
        let rank = |row: &Value| {
            let id = text(row, "id").unwrap_or_default();
            (id != root, !tree.contains(id))
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| text(b, "lastActivityAt").cmp(&text(a, "lastActivityAt")))
    });
    let mut result = Measurements {
        partial: snapshots.len() > 128,
        ..Default::default()
    };
    let mut other = Measurements::default();
    snapshots.truncate(128);
    let live: HashMap<_, _> = sessions
        .iter()
        .filter_map(|s| Some((text(s, "agentId")?, s)))
        .collect();
    let mut parents = HashMap::new();
    for snapshot in &snapshots {
        let id = required(snapshot, "id")?;
        let usage = live.get(id).copied().unwrap_or(&Value::Null);
        let local = snapshot["provider"] == agent["provider"];
        let entry = if local {
            None
        } else {
            text(snapshot, "provider").and_then(|provider| app.providers.entry(provider).ok())
        };
        let source = if local {
            family
        } else if let Some(entry) = &entry {
            entry.spec.family.as_str()
        } else {
            result.partial = true;
            continue;
        };
        let bucket = if local { &mut result } else { &mut other };
        bucket.session(snapshot, usage, source, tree.contains(id), root);
        if source == "omp"
            && let Some(file) = text(usage, "sessionFile")
                .or_else(|| text(&snapshot["persistence"], "nativeHandle"))
        {
            parents.insert(id.to_owned(), (file.to_owned(), local));
        }
    }
    if parents.is_empty() {
        return Ok(result.include_children(other));
    }
    let catalog = manager.subagent_store.clone();
    let dir = app.home.join("agent-subagents");
    let (mut workers, missing, parents) = tokio::task::spawn_blocking(move || -> Result<_> {
        let (workers, missing) = catalog
            .lock()
            .map_err(|_| anyhow::anyhow!("Child catalog unavailable"))?
            .list_persisted_parents(&dir, parents.keys().map(String::as_str));
        Ok((workers, !missing.is_empty(), parents))
    })
    .await??;
    result.partial |= missing || workers.len() > 32;
    workers.sort_by(|a, b| {
        let in_tree = |row: &Value| text(row, "parentAgentId").is_some_and(|id| tree.contains(id));
        in_tree(b)
            .cmp(&in_tree(a))
            .then_with(|| text(b, "updatedAt").cmp(&text(a, "updatedAt")))
    });
    let mut remaining = 16 * 1024 * 1024;
    let prefix = format!(
        "passession-{}-",
        &hex::encode(Sha256::digest(project))[..12]
    );
    for child in workers.into_iter().take(32) {
        let parent = required(&child, "parentAgentId")?;
        let source = &child["source"];
        let Some(path) = text(source, "path") else {
            result.partial = true;
            continue;
        };
        let role = text(source, "title")
            .and_then(|s| s.strip_prefix(&prefix))
            .and_then(role_for);
        let (file, local) = &parents[parent];
        let bucket = if *local { &mut result } else { &mut other };
        match omp_worker_usage(Path::new(file), Path::new(path), &mut remaining).await {
            Ok(usage) => bucket.worker(
                &usage,
                child["status"] == "completed",
                role,
                tree.contains(parent),
            ),
            Err(_) => result.partial = true,
        }
    }
    Ok(result.include_children(other))
}

fn available(entry: &Value, family: &str, native: &str) -> bool {
    entry["sourceId"] == family
        && (family != "omp"
            || (entry["analytics"]["provider"] == native
                && entry["analytics"]["authFailure"] != true
                && (entry["analytics"]["active"] == true
                    || entry["analytics"]["switchTargets"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty()))))
}

pub(super) fn active_account<'a>(
    entries: &'a [Value],
    family: &str,
    native: &str,
) -> Option<&'a Value> {
    let mut applicable = entries.iter().filter(|entry| {
        entry["sourceId"] == family
            && (family != "omp"
                || (entry["analytics"]["provider"] == native
                    && entry["analytics"]["active"] == true))
    });
    let account = applicable.next()?;
    applicable.next().is_none().then_some(account)
}

fn applies(family: &str, window: &str, metadata: &Value, model: &str) -> bool {
    match family {
        "omp" => text(metadata, "modelId").is_none_or(|scope| {
            scope == model || model.split_once('/').is_some_and(|(_, id)| id == scope)
        }),
        // These are separate feature meters, not the quota for a normal turn.
        "codex" => !window.starts_with("code_review:") && !window.starts_with("limit:"),
        "claude" => {
            !window.starts_with("weekly_surface_")
                && window.strip_prefix("weekly_model_").is_none_or(|scope| {
                    model == scope || model.split('-').any(|part| part == scope)
                })
        }
        _ => true,
    }
}

// Use only the selected account's tightest applicable window. A different
// account's free capacity is not evidence that a model can use that capacity.
pub(super) fn quota<'a>(entry: &'a Value, model: Option<&str>) -> Option<(u8, Option<&'a str>)> {
    if entry["report"]["status"] != "available" {
        return None;
    }
    entry["report"]["windows"]
        .as_array()?
        .iter()
        .filter_map(|window| {
            let id = text(window, "id")?;
            let metadata = &entry["analytics"]["windows"][id];
            if let Some(model) = model
                && !applies(text(entry, "sourceId")?, id, metadata, model)
            {
                return None;
            }
            let pct = if metadata["status"] == "exhausted" {
                0
            } else {
                // Reserve comparisons use whole percentages, but a positive
                // fraction of a percent is not an exhausted account.
                window["remainingPct"].as_f64()?.clamp(0., 100.).ceil() as u8
            };
            let reset = text(window, "resetsAt")
                .filter(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok());
            Some((pct, reset))
        })
        .min_by_key(|(pct, _)| *pct)
}

pub(super) async fn check_assignment(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    family: &str,
    model: &str,
) -> Result<()> {
    if !context.allows("daemon.read") || !matches!(family, "omp" | "codex" | "claude") {
        return Ok(());
    }
    let app = manager.app()?;
    let usage = app.usage_context().await?;
    let native = if family == "omp" {
        model.split_once('/').context("Invalid OMP model")?.0
    } else {
        family
    };
    let request = json!({"agentId":agent["id"],"analytics":true});
    // Missing usage is advisory for a manually reviewed assignment. Never
    // substitute another model or borrow a different account's quota.
    if let Ok(Value::Array(entries)) = app
        .usage
        .list_reports(&request, &usage, context.cancellation())
        .await
        && let Some(account) = active_account(&entries, family, native)
    {
        ensure!(
            account["analytics"]["authFailure"] != true
                && !matches!(quota(account, Some(model)), Some((0, _))),
            "The selected model's active account is unavailable or out of quota. Check account usage before starting."
        );
    }
    Ok(())
}

struct Candidate<'a> {
    id: &'a str,
    left: Option<u8>,
    stats: Option<&'a Model>,
    efforts: Vec<&'a str>,
}

impl Candidate<'_> {
    fn estimate(&self, role: Role) -> (Option<u64>, Option<u64>) {
        self.stats
            .map(|stats| stats.estimate(role))
            .unwrap_or_default()
    }
    fn score(&self, role: Role, policy: &Policy) -> Option<f64> {
        policy.score(role, self.left, self.estimate(role))
    }
}

impl Policy {
    pub(super) fn pin(&self, role: Role) -> Option<&str> {
        self.roles[role.id()].pin.as_deref()
    }

    pub(super) fn score(
        &self,
        role: Role,
        left: Option<u8>,
        (tokens, ms): (Option<u64>, Option<u64>),
    ) -> Option<f64> {
        if left.is_some_and(|n| n <= self.reserve)
            || self.roles[role.id()]
                .budget
                .is_some_and(|limit| tokens.is_none_or(|n| n > limit))
        {
            return None;
        }
        let speed = match self.goal {
            Goal::Speed => 0.85,
            Goal::Economy => 0.15,
            Goal::Balanced => match role {
                Role::Explore | Role::Verify => 0.65,
                Role::Lead | Role::Review => 0.35,
                Role::Implement => 0.5,
            },
        };
        // Log scales compare ratios rather than unlike units. Unmeasured work
        // ranks after observed candidates, never as free or instantaneous.
        let weight = |n: Option<u64>| n.map_or(30., |n| (n as f64).ln_1p());
        let pressure = left.map_or(2., |pct| (100. / f64::from(pct)).ln());
        Some(speed * weight(ms) + (1. - speed) * weight(tokens) + pressure)
    }
}

fn recommend(policy: &Policy, models: &[Candidate<'_>], role: Role) -> Value {
    let rule = &policy.roles[role.id()];
    let mut ranked: Vec<_> = policy
        .candidates
        .iter()
        .filter_map(|id| {
            let c = models.iter().find(|m| m.id == id)?;
            Some((c, c.score(role, policy)?))
        })
        .collect();
    ranked.sort_by(|a, b| a.1.total_cmp(&b.1));
    let selected = match rule.mode {
        Mode::Keep => None,
        Mode::Auto => ranked.first().map(|(c, _)| c.id),
        Mode::Pin => models
            .iter()
            .find(|m| Some(m.id) == rule.pin.as_deref() && m.left != Some(0))
            .map(|m| m.id),
    };
    let alternative = ranked
        .iter()
        .find(|(m, _)| Some(m.id) != selected)
        .map(|(m, _)| m.id);
    // Manual assignments also get a warning before a pool is configured.
    // A comparison is informational; only opted-in candidates are proposed.
    let eligible = models.iter().filter(|m| {
        (policy.candidates.is_empty() || policy.candidates.iter().any(|id| id == m.id))
            && m.left.is_none_or(|left| left > policy.reserve)
    });
    let cheapest = eligible.clone().filter_map(|m| m.estimate(role).0).min();
    let lowest_cost = eligible.filter_map(|m| m.stats?.usd_micros.average()).min();
    json!({"model":selected,"alternative":alternative,"cheapest":cheapest,"lowestCost":lowest_cost})
}

// Only the reviewed roles matter. Activity on another model must not block a
// save, but changed account, policy, effort support or quota must prompt review.
fn proposal(
    scope: &str,
    revision: &str,
    agent: &Value,
    account: Option<&Value>,
    models: &[Candidate<'_>],
    routes: &BTreeMap<&str, Value>,
) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(
        scope,
        revision,
        &agent["id"],
        &agent["workspaceId"],
        &agent["cwd"],
        account.and_then(|a| text(a, "id")),
    ))?);
    for role in Role::ALL {
        let route = &routes[role.id()];
        if let Some(model) = models.iter().find(|model| route["model"] == model.id) {
            hash.update(serde_json::to_vec(&(
                role,
                route,
                model.left,
                &model.efforts,
                model.estimate(role).0,
                model.stats.and_then(|stats| stats.usd_micros.average()),
            ))?);
        }
    }
    Ok(hex::encode(hash.finalize()))
}

fn scope(project: &str, provider: &str, native: &str) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
        project, provider, native,
    ))?)))
}

pub(super) async fn fallback_policy(
    home: &Path,
    project: &str,
    provider: &str,
    native: &str,
) -> Result<(String, Policy)> {
    let key = scope(project, provider, native)?;
    let saved = read(&home.join("agent-routing").join(format!("{key}.json"))).await?;
    Ok((saved.revision, saved.policy))
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(
        context.allows("daemon.read"),
        "Routing requires access to usage reports"
    );
    let action = required(input, "action")?;
    ensure!(matches!(action, "load" | "save"), "Unknown routing action");
    let write = action == "save";
    ensure!(
        !write || context.allows("workspace.write"),
        "Cannot save routing preferences"
    );
    let app = manager.app()?;
    let provider = required(agent, "provider")?;
    let project = required(workspace, "projectId")?;
    let id = required(agent, "id")?;
    let entry = app.providers.entry(provider)?;
    let family = entry.spec.family.as_str();
    ensure!(
        entry.enabled && matches!(family, "omp" | "codex" | "claude"),
        "Routing requires OMP, Codex or Claude"
    );
    let usage = app.usage_context().await?;
    let live = usage.sessions.iter().find(|s| {
        s["agentId"] == id && s["provider"] == provider && s["_runtimeUnavailable"] != true
    });
    let native = if family == "omp" {
        live.and_then(|s| text(s, "model"))
            .and_then(|s| s.split_once('/'))
            .map(|(p, _)| p)
            .filter(|p| valid_model(p))
            .context("Open a live OMP session to load the current model provider")?
    } else {
        family
    };
    let key = scope(project, provider, native)?;
    let path = app.home.join("agent-routing").join(format!("{key}.json"));
    let request = json!({"agentId":id,"analytics":true});
    let (catalog, reports, stats) = tokio::join!(
        app.providers
            .catalog(provider, Some(Path::new(required(agent, "cwd")?)), true),
        app.usage
            .list_reports(&request, &usage, context.cancellation()),
        measure(manager, agent, &usage.sessions, family, project),
    );
    let catalog = catalog?;
    let stats = stats?;
    ensure!(catalog["status"] == "ready", "Model catalog not ready");
    let reports = reports.ok();
    let entries = reports
        .as_ref()
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let active = active_account(entries, family, native);
    let auth_failure = active.is_some_and(|entry| entry["analytics"]["authFailure"] == true);
    let accounts = entries.iter().filter(|s| available(s, family, native));
    let default_model = teams::select_model(&catalog, "", teams::parent_model(agent, family))
        .ok()
        .and_then(|model| text(model, "id"));
    let catalog_rows = catalog["models"].as_array().context("Missing catalog")?;
    let mut seen = HashSet::new();
    let models: Vec<_> = catalog_rows
        .iter()
        .filter(|m| m["isSelectable"] != false)
        .filter_map(|m| {
            let id = text(m, "id")?;
            if auth_failure
                || id == "default"
                || !valid_model(id)
                || (family == "omp"
                    && id
                        .split_once('/')
                        .is_none_or(|(p, m)| p != native || m.is_empty()))
                || !seen.insert(id)
            {
                return None;
            }
            let efforts = m["thinkingOptions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| text(row, "id"))
                .filter(|s| matches!(*s, "low" | "medium" | "high" | "xhigh"))
                .collect();
            Some(Candidate {
                id,
                left: active.and_then(|a| quota(a, Some(id))).map(|v| v.0),
                stats: stats.models.get(id),
                efforts,
            })
        })
        .take(512)
        .collect();
    let _guard = if write {
        Some(manager.team_locks.lock(project).await)
    } else {
        None
    };
    let mut saved = read(&path).await?;
    if write {
        ensure!(
            input["scope"] == key && input["revision"] == saved.revision,
            "Routing preferences changed. Reopen routing before saving."
        );
        let policy = Policy::deserialize(&input["policy"])?;
        policy.validate()?;
        ensure!(
            policy
                .candidates
                .iter()
                .all(|id| models.iter().any(|c| c.id == id)),
            "A selected model is no longer available in this provider"
        );
        ensure!(
            context.is_live() && context.allows("workspace.write") && context.allows("daemon.read"),
            "Save canceled"
        );
        saved = Saved {
            policy,
            revision: uuid::Uuid::new_v4().to_string(),
        };
        storage::atomic_json(&path, &serde_json::to_value(&saved)?).await?;
    }
    let routes: BTreeMap<_, _> = Role::ALL
        .into_iter()
        .map(|role| (role.id(), recommend(&saved.policy, &models, role)))
        .collect();
    let proposal = proposal(&key, &saved.revision, agent, active, &models, &routes)?;
    let account_rows = accounts
        .take(16)
        .map(|e| {
            let window = quota(e, None);
            json!({"active":active.is_some_and(|current| std::ptr::eq(current, e)),
            "left":window.map(|w| w.0),"reset":window.and_then(|w| w.1)})
        })
        .collect::<Vec<_>>();
    let catalog = models
        .iter()
        .map(|c| json!({"id":c.id, "left":c.left, "efforts":c.efforts}))
        .collect::<Vec<_>>();
    let mut measured: Vec<_> = stats.models.iter().collect();
    measured.sort_by_key(|(_, m)| std::cmp::Reverse(m.tokens));
    let metrics = measured.iter().take(128).map(|(id, model)| {
        let estimates: BTreeMap<_, _> = Role::ALL.into_iter().map(|role| {
            let (amount, ms) = model.estimate(role);
            (role.id(), json!({"tokens":amount,"ms":ms}))
        }).collect();
        json!({"id":id,"tokens":model.tokens,"children":model.child_tokens,"ms":model.turns.time.average(),
            "usdMicros":model.usd_micros.average(),
            "samples":model.turns.time.n,"estimates":estimates})
    }).collect::<Vec<_>>();
    Ok(
        json!({"provider":provider,"projectId":project,"native":native,"scope":key,"defaultModel":default_model,
        "revision":saved.revision,"proposal":proposal,"policy":saved.policy,"routes":routes,"catalog":catalog,
        "accounts":account_rows,"metrics":metrics,"total":stats.total,"children":stats.children,
        "partial":stats.partial || measured.len() > 128}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_routing_respects_budget_and_reserve_without_overwriting_a_pin() {
        let mut policy = Policy {
            candidates: vec!["a".into(), "b".into(), "c".into()],
            ..Policy::default()
        };
        let role = Role::Review;
        policy.roles.insert(
            role.id().into(),
            Rule {
                mode: Mode::Auto,
                pin: None,
                budget: Some(100),
            },
        );
        let mut cheap = Model::default();
        cheap.sample(Some(role), Some(20), Some(50));
        let mut costly = Model::default();
        costly.sample(Some(role), Some(1), Some(110));
        let mut models = [
            Candidate {
                id: "a",
                stats: Some(&cheap),
                left: Some(9),
                efforts: vec![],
            },
            Candidate {
                id: "b",
                stats: Some(&costly),
                left: Some(90),
                efforts: vec![],
            },
            Candidate {
                id: "c",
                stats: Some(&cheap),
                left: Some(50),
                efforts: vec![],
            },
        ];
        assert_eq!(recommend(&policy, &models, role)["model"], "c");
        policy.roles.insert(
            role.id().into(),
            Rule {
                mode: Mode::Pin,
                pin: Some("a".into()),
                budget: Some(100),
            },
        );
        let rec = recommend(&policy, &models, role);
        assert_eq!(rec["model"], "a");
        assert_eq!(rec["alternative"], "c");
        models[0].left = Some(0);
        let exhausted = recommend(&policy, &models, role);
        assert!(exhausted["model"].is_null());
        assert_eq!(exhausted["alternative"], "c");
        policy.candidates.remove(0);
        assert!(policy.validate().is_err());
    }

    #[test]
    fn reviewed_route_expires_on_account_policy_effort_or_quota_change() {
        let agent = json!({"id":"root","workspaceId":"ws","cwd":"/repo"});
        let routes = Role::ALL
            .into_iter()
            .map(|role| (role.id(), json!({"model":"p/a"})))
            .collect();
        let reviewed = |revision: &str, account: &str, left, effort: &str| {
            let models = [Candidate {
                id: "p/a",
                stats: None,
                left,
                efforts: vec![effort],
            }];
            proposal(
                "project-provider",
                revision,
                &agent,
                Some(&json!({"id":account})),
                &models,
                &routes,
            )
            .unwrap()
        };
        let original = reviewed("one", "active", Some(30), "high");
        assert_ne!(original, reviewed("two", "active", Some(30), "high"));
        assert_ne!(original, reviewed("one", "other", Some(30), "high"));
        assert_ne!(original, reviewed("one", "active", Some(0), "high"));
        assert_ne!(original, reviewed("one", "active", Some(30), "low"));
    }

    #[test]
    fn incomplete_or_inconsistent_worker_usage_does_not_become_a_budget_estimate() {
        let worker = json!({"id":"a","labels":{"paseo.parent-agent-id":"root",
            "passession.team-role":"review","passession.team-project":"project"},
            "inspectorSamples":{"turns":[{"model":"p/m","outcome":"turn_completed"}]}});
        let usage =
            json!({"usageAnalytics":{"totalTokens":100,"models":[{"model":"p/m","tokens":30}]}});
        let mut measured = Measurements::default();
        measured.session(&worker, &usage, "omp", true, "root");
        assert!(measured.partial);
        assert_eq!(measured.total, 30);
        assert_eq!(measured.models["p/m"].estimate(Role::Review).0, None);
        let mut complete = Measurements::default();
        let usage =
            json!({"usageAnalytics":{"totalTokens":100,"models":[{"model":"p/m","tokens":100}]}});
        complete.session(&worker, &usage, "omp", true, "a");
        assert_eq!(complete.children, 0);
        assert_eq!(complete.models["p/m"].estimate(Role::Review).0, Some(100));
    }

    #[test]
    fn native_usage_is_not_added_to_its_inspector_delta_or_to_a_fork() {
        let session = json!({"labels":{"paseo.parent-agent-id":"owner"},"inspectorSamples":{"turns":[
            {"model":"p/m","usage":{"inputTokens":20,"outputTokens":5},"outcome":"turn_failed","startMs":2,"endMs":4},
            {"model":"p/m","usage":{"inputTokens":30,"outputTokens":10},"outcome":"turn_completed","startMs":5,"endMs":40}
        ]}});
        let usage = json!({"nativeUsageSession":"worker","usageAnalytics":{"totalTokens":40,"models":[{"model":"p/m","tokens":40}]}});
        let mut measured = Measurements::default();
        measured.session(&session, &usage, "omp", true, "owner");
        measured.session(
            &session,
            &json!({"usageAnalytics":{"forked":true}}),
            "omp",
            true,
            "owner",
        );
        measured.worker(
            &json!({"id":"worker","models":{"p/m":40}}),
            true,
            None,
            true,
        );
        assert_eq!((measured.total, measured.children), (40, 40));
        assert_eq!(
            measured.models["p/m"].estimate(Role::Lead),
            (Some(15), Some(35))
        );
    }

    #[test]
    fn unloaded_linked_workers_keep_their_first_consumption_and_nested_totals() {
        let worker = json!({"id":"a","labels":{"paseo.parent-agent-id":"root","passession.team-project":"p",
            "passession.team-role":"review"},"inspectorSamples":{"turns":[{"model":"p/m","outcome":"turn_completed",
            "startMs":100,"endMs":260,"usage":{"inputTokens":12,"cachedInputTokens":30,"outputTokens":7}}]}});
        let nested = json!({"id":"b","labels":{"paseo.parent-agent-id":"a"}});
        let all = [worker, nested];
        assert_eq!(descendants(&all, "root"), HashSet::from(["root", "a", "b"]));
        let mut stats = Measurements::default();
        stats.session(&all[0], &Value::Null, "omp", true, "root");
        let mut other = Measurements::default();
        other.account("foreign", 20, true, true);
        let stats = stats.include_children(other);
        assert_eq!((stats.total, stats.children), (69, 69));
        assert_eq!(
            stats.models["p/m"].estimate(Role::Review),
            (Some(49), Some(160))
        );
        assert!(!stats.models.contains_key("foreign"));
    }

    #[test]
    fn quota_uses_only_active_model_windows_and_does_not_round_positive_capacity_to_zero() {
        let entries = [
            json!({"sourceId":"omp","analytics":{"provider":"p","switchTargets":["p/2"]},
                "report":{"status":"available","windows":[{"id":"session","remainingPct":90}]}}),
            json!({"sourceId":"omp","analytics":{"provider":"p","active":true,
                "windows":{"model":{"modelId":"p/one","status":"exhausted"}}},
                "report":{"status":"available","windows":[
                    {"id":"session","remainingPct":0.1},{"id":"model","remainingPct":20}]}}),
        ];
        let active = active_account(&entries, "omp", "p").unwrap();
        assert_eq!(quota(active, Some("p/one")).unwrap().0, 0);
        assert_eq!(quota(active, Some("p/two")).unwrap().0, 1);
        assert!(active_account(&entries, "omp", "other").is_none());
        let claude = json!({"sourceId":"claude","report":{"status":"available","windows":[
            {"id":"weekly_model_opus","remainingPct":0},{"id":"weekly","remainingPct":40}]}});
        assert_eq!(quota(&claude, Some("claude-opus-4")).unwrap().0, 0);
        assert_eq!(quota(&claude, Some("claude-sonnet-4")).unwrap().0, 40);
        let codex = json!({"sourceId":"codex","report":{"status":"available","windows":[
            {"id":"code_review:weekly","remainingPct":0},{"id":"weekly","remainingPct":22}]}});
        assert_eq!(quota(&codex, Some("gpt-5")).unwrap().0, 22);
    }

    #[test]
    fn quota_excludes_unrelated_model_windows_and_unoffered_accounts() {
        let mut report = json!({"sourceId":"omp","analytics":{"provider":"p","windows":{"only":{"modelId":"other"}}},
            "report":{"status":"available","windows":[{"id":"all","remainingPct":40},{"id":"only","remainingPct":1}]}});
        assert!(!available(&report, "omp", "p"));
        report["analytics"]["active"] = json!(true);
        assert!(available(&report, "omp", "p"));
        assert_eq!(quota(&report, Some("p/m")).unwrap().0, 40);
        assert_eq!(quota(&report, Some("p/other")).unwrap().0, 1);
    }
}
