//! A read-only projection of the board. All limit choices use the same snapshot;
//! never reserve a card, refresh a model catalog or finalize an edit capture here.
use super::*;
use crate::agent::{desk, rules, verification};
use history::{Estimate, History};

mod history;
#[cfg(test)]
mod tests;

#[derive(Default, Serialize)]
struct Limits {
    project: u8,
    team: u8,
    profile: u8,
    external: usize,
}

impl Limits {
    fn managed(&self) -> usize {
        [self.project, self.team, self.profile]
            .into_iter()
            .filter(|&n| n != 0)
            .min()
            .map_or(usize::from(u8::MAX), usize::from)
    }

    fn available(&self) -> usize {
        self.managed().saturating_sub(self.external)
    }
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Gate {
    Held,
    Paused,
    PausedQueue,
    Retry,
    Expansion,
    Directory,
    Verification,
    Automation,
    Provider,
    Scope,
    Profile,
    Previous,
    TeamBusy,
    TeamScope,
}

#[derive(Serialize)]
struct Clash {
    id: u32,
    here: usize,
    there: usize,
}

struct Card<'a> {
    task: &'a Task,
    omp: bool,
    gate: Option<Gate>,
    conflicts: Vec<Clash>,
    estimate: Estimate,
}

impl Card<'_> {
    fn view(&self, ready: bool, now: i64) -> Value {
        let task = self.task;
        let attempt = task.attempts.last();
        let running = attempt.filter(|_| task.lane == Lane::Running);
        json!({
            "id":task.id, "title":task.spec.title, "lane":task.lane, "gate":self.gate,
            "cwd":task.cwd, "ready":ready, "queued":task.lane == Lane::Backlog && task.wave.is_some(),
            "depends":task.spec.depends, "scopes":task.spec.scopes, "conflicts":self.conflicts,
            "provider":task.spec.provider, "model":task.spec.model, "omp":self.omp,
            "tries":task.tries, "outcome":attempt.map(|a|a.outcome), "reported":running.and_then(|a|a.reported_model.as_ref()),
            "approvals":running.map_or(0, |a|a.approvals), "elapsed":running.map(|a|now.saturating_sub(a.started_at).max(0)),
            "estimate":self.estimate,
        })
    }
}

// Keep one actual pair of overlapping scope indices per peer. A repeated directory
// prefix may collide with every file; never expand the Cartesian product on the wire.
fn conflicts(task: &Task, board: &Board) -> Vec<Clash> {
    if task.lane == Lane::Done {
        return Vec::new();
    }
    board
        .tasks
        .iter()
        .filter(|other| other.id != task.id && other.lane != Lane::Done)
        .filter_map(|other| {
            task.spec
                .scopes
                .iter()
                .enumerate()
                .find_map(|(here, path)| {
                    let there = other
                        .spec
                        .scopes
                        .iter()
                        .position(|peer| overlap((&task.cwd, path), (&other.cwd, peer)))?;
                    Some(Clash {
                        id: other.id,
                        here,
                        there,
                    })
                })
        })
        .collect()
}

struct Preflight<'a> {
    app: &'a AppState,
    project: &'a str,
    workspace: &'a Value,
    cwd: &'a str,
    profile: Option<profiles::Profile>,
    limits: Limits,
    owners: Vec<(String, profiles::Worker)>,
    sealed: bool,
}

fn barrier(task: &Task, goal: &str, local: bool, paused: bool, sealed: bool) -> Option<Gate> {
    match task.lane {
        Lane::Done | Lane::Running => None,
        _ if task.held => Some(Gate::Held),
        _ if task.paused => Some(Gate::Paused),
        _ if !local && task.wave.is_none() => Some(Gate::Directory),
        Lane::Review => None,
        Lane::Blocked if expansion::pending(task, goal).is_some() => Some(Gate::Expansion),
        Lane::Blocked => Some(Gate::Retry),
        Lane::Backlog if paused && task.wave.is_none() => Some(Gate::PausedQueue),
        Lane::Backlog if sealed => Some(Gate::Verification),
        Lane::Backlog => None,
    }
}

impl Preflight<'_> {
    async fn assess<'a>(
        &self,
        board: &'a Board,
        history: &History<'_>,
        providers: &HashSet<&str>,
        now: i64,
    ) -> Result<Vec<Card<'a>>> {
        let workspace_id = required(self.workspace, "workspaceId")?;
        let paused = board
            .tasks
            .iter()
            .any(|task| task.belongs(workspace_id, self.cwd) && task.paused);
        let mut cards = Vec::with_capacity(board.tasks.len());
        for task in &board.tasks {
            let omp = providers.contains(task.spec.provider.as_str());
            let local = task.belongs(workspace_id, self.cwd);
            let gate = self.gate(task, &board.goal, local, paused, omp).await?;
            cards.push(Card {
                task,
                omp,
                gate,
                conflicts: conflicts(task, board),
                estimate: history.estimate(task, omp, now),
            });
        }
        Ok(cards)
    }

    async fn gate(
        &self,
        task: &Task,
        goal: &str,
        local: bool,
        paused: bool,
        omp: bool,
    ) -> Result<Option<Gate>> {
        let gate = barrier(task, goal, local, paused, self.sealed);
        if gate.is_some() || task.lane != Lane::Backlog {
            return Ok(gate);
        }
        let other;
        let workspace = if local {
            self.workspace
        } else {
            // An existing project queue may run in another workspace. Do not
            // inspect old paths until the host confirms that binding still exists.
            let Some(row) = self.app.projects.workspace(&task.workspace_id).await? else {
                return Ok(Some(Gate::Directory));
            };
            if row["projectId"] != self.project
                || !row["archivedAt"].is_null()
                || !desk::in_directory(&row, &task.cwd).await
            {
                return Ok(Some(Gate::Directory));
            }
            other = row;
            &other
        };
        if !workspace["untrustedSource"].is_null() {
            return Ok(Some(Gate::Automation));
        }
        let Ok(provider) = self.app.providers.entry(&task.spec.provider) else {
            return Ok(Some(Gate::Provider));
        };
        if !provider.enabled
            || expansion::check_provider(task, &provider.spec.family).is_err()
            || !(teams::native_supported(&provider.spec)
                || matches!(provider.spec.family.as_str(), "codex" | "claude"))
        {
            return Ok(Some(Gate::Provider));
        }
        if task.check_previous(&self.app.agents, None).await.is_err() {
            return Ok(Some(Gate::Previous));
        }
        if !omp {
            return Ok(None);
        }
        if task.spec.check_omp_files(&task.cwd).await.is_err() {
            return Ok(Some(Gate::Scope));
        }
        let files = &task.spec.scopes;
        if check_profile(files, self.profile.as_ref()).is_err() {
            return Ok(Some(Gate::Profile));
        }
        if !files.is_empty()
            && self
                .owners
                .iter()
                .any(|(cwd, owner)| teams::overlaps_at(&task.cwd, files, cwd, owner))
        {
            return Ok(Some(Gate::TeamScope));
        }
        Ok((self.limits.available() == 0).then_some(Gate::TeamBusy))
    }
}

#[derive(Default, Serialize)]
struct Stage {
    ids: Vec<u32>,
    estimate: Estimate,
}

impl Stage {
    fn push(&mut self, card: &Card) {
        self.ids.push(card.task.id);
        self.estimate.parallel(&card.estimate);
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Schedule {
    limit: usize,
    parallel: usize,
    mixed: usize,
    omp_slots: usize,
    waves: Vec<Stage>,
    stalled: Vec<u32>,
    count: usize,
    estimate: Estimate,
}

// Project all successful waves through their manual review boundaries. Running
// workers occupy the first wave even if a rule was tightened after they started.
// An existing queue owns its prepared OMP limit until drained; newly ready cards
// form a new batch, as with another explicit Start ready in this directory.
fn schedule(cards: &[Card], limits: &Limits, limit: usize) -> Schedule {
    let parallel = if limits.project == 0 {
        limit
    } else {
        limit.min(usize::from(limits.project))
    };
    let mixed = parallel.min(limits.managed());
    let omp_slots = mixed.min(limits.available());
    let mut result = Schedule {
        limit,
        parallel,
        mixed,
        omp_slots,
        waves: Vec::new(),
        stalled: Vec::new(),
        count: 0,
        estimate: Estimate::default(),
    };
    let mut done = HashSet::new();
    let mut stage = Stage::default();
    let mut managed = 0;
    let mut pending = Vec::new();
    for card in cards {
        if card.gate.is_some() {
            continue;
        }
        let task = card.task;
        match task.lane {
            Lane::Done | Lane::Review => {
                done.insert(task.id);
            }
            Lane::Running => {
                stage.push(card);
                managed += usize::from(card.omp);
            }
            Lane::Backlog => {
                let cap = task.wave.as_ref().map(|wave| {
                    if cards
                        .iter()
                        .any(|other| other.omp && other.task.wave.as_ref() == Some(wave))
                    {
                        mixed
                    } else {
                        parallel
                    }
                });
                pending.push((card, cap));
            }
            Lane::Blocked => unreachable!("blocked cards need an explicit retry"),
        }
    }
    loop {
        let ready = |card: &Card| card.task.spec.depends.iter().all(|id| done.contains(id));
        let has_omp = pending
            .iter()
            .any(|(card, cap)| cap.is_none() && card.omp && ready(card));
        for (card, cap) in &mut pending {
            if cap.is_none() && ready(card) {
                *cap = Some(if has_omp { mixed } else { parallel });
            }
        }
        // Preserve board order for ties; live queues take priority over proposed starts.
        for queued in [true, false] {
            for &(card, cap) in &pending {
                let Some(cap) = cap else { continue };
                if card.task.wave.is_some() != queued
                    || stage.ids.len() >= cap
                    || (card.omp && managed >= omp_slots)
                    || card
                        .conflicts
                        .iter()
                        .any(|clash| stage.ids.contains(&clash.id))
                {
                    continue;
                }
                stage.push(card);
                managed += usize::from(card.omp);
            }
        }
        if stage.ids.is_empty() {
            break;
        }
        done.extend(stage.ids.iter().copied());
        pending.retain(|(card, _)| !done.contains(&card.task.id));
        result.estimate.append(&stage.estimate);
        result.count += stage.ids.len();
        result.waves.push(stage);
        stage = Stage::default();
        managed = 0;
    }
    result.stalled.extend(
        cards
            .iter()
            .filter(|card| !done.contains(&card.task.id))
            .map(|card| card.task.id),
    );
    result
}

struct Projection<'a> {
    now: i64,
    limits: Limits,
    active: usize,
    before: Vec<Card<'a>>,
    after: Vec<Card<'a>>,
}

// A revised plan may remove a running worker. Use the *original* set to
// distinguish external capacity, then project the proposed board without it.
async fn project_boards<'a>(
    app: &AppState,
    project: &str,
    workspace: &Value,
    cwd: &str,
    board: &'a Board,
    after: Option<&'a Board>,
) -> Result<Projection<'a>> {
    let manager = &app.agents;
    let workspace_id = required(workspace, "workspaceId")?;
    let entries = app.providers.entries();
    let omp = entries
        .iter()
        .filter(|e| e.spec.family == "omp")
        .map(|e| e.spec.id.as_str())
        .collect::<HashSet<_>>();
    let added = after.map_or(&[][..], |b| b.tasks.as_slice());
    let has_cards = !board.tasks.is_empty() || !added.is_empty();
    let snapshots = if has_cards {
        manager.list_workspace_snapshots(workspace_id).await?
    } else {
        Vec::new()
    };
    let profile = profiles::active(&app.home, project).await?;
    let mut limits = Limits {
        project: rules::load(&app.home, project).await?.max_parallel,
        team: teams::max_concurrent(&app.home, project).await?,
        profile: profile.as_ref().map_or(0, |p| p.concurrency),
        external: 0,
    };
    let active = board
        .tasks
        .iter()
        .filter(|t| t.lane == Lane::Running)
        .filter_map(|t| t.attempts.last().map(|a| a.agent_id.as_str()))
        .collect::<HashSet<_>>();
    let mut owners = Vec::new();
    if has_cards {
        let needs_scope = board.tasks.iter().chain(added).any(|t| {
            t.lane == Lane::Backlog
                && !t.spec.scopes.is_empty()
                && omp.contains(t.spec.provider.as_str())
        });
        for (id, owner_cwd) in teams::busy_workers(manager, project).await? {
            if active.contains(id.as_str()) {
                continue;
            }
            limits.external += 1;
            if needs_scope && let Some(owner) = teams::worker_scope(manager, project, &id).await? {
                owners.push((owner_cwd, owner));
            }
        }
    }
    let history = History::collect(board, added, &snapshots, workspace_id, &omp);
    let sealed = verification::ensure_launch_allowed(manager, project).is_err();
    let preflight = Preflight {
        app,
        project,
        workspace,
        cwd,
        profile,
        limits,
        owners,
        sealed,
    };
    let now = timestamp();
    let before = preflight.assess(board, &history, &omp, now).await?;
    let after = match after {
        Some(updated) => preflight.assess(updated, &history, &omp, now).await?,
        None => Vec::new(),
    };
    Ok(Projection {
        now,
        limits: preflight.limits,
        active: active.len(),
        before,
        after,
    })
}

pub(super) async fn forecasts(
    app: &AppState,
    project: &str,
    workspace: &Value,
    cwd: &str,
    before: &Board,
    after: &Board,
) -> Result<[Value; 2]> {
    let projection = project_boards(app, project, workspace, cwd, before, Some(after)).await?;
    Ok([
        (&projection.before, before.limit),
        (&projection.after, after.limit),
    ]
    .map(|(cards, limit)| {
        let result = schedule(cards, &projection.limits, limit);
        result
            .estimate
            .forecast(result.count + result.stalled.len())
    }))
}

pub(in crate::agent) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let project = required(workspace, "projectId")?;
    ensure!(
        input["action"] == "preview" && input["projectId"] == project,
        "Session or directory changed"
    );
    let app = manager.app()?;
    let cancel = context.cancellation();
    tokio::select! {
        _ = cancel.cancelled() => bail!("Session tool not permitted"),
        _ = app.cancel.cancelled() => bail!("Session tool not permitted"),
        result = preview(&app, context, agent, workspace, project) => result,
    }
}

async fn preview(
    app: &AppState,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    project: &str,
) -> Result<Value> {
    let manager = &app.agents;
    let cwd = required(agent, "cwd")?;
    let path = file(&app.home, project);
    let mut board = {
        let _gate = lock(&path).await;
        let mut board = load(&path).await?;
        board.observe_running(manager, false).await?;
        board
    };
    // A just-finished OMP attempt may be asking for more files rather than
    // presenting work for acceptance. Inspect retained evidence in memory only.
    for task in board
        .tasks
        .iter_mut()
        .filter(|task| task.lane == Lane::Review)
    {
        expansion::finish(app, task).await;
    }
    let Projection {
        now,
        limits,
        active,
        before: cards,
        ..
    } = project_boards(app, project, workspace, cwd, &board, None).await?;
    let scenarios = (active.max(1)..=MAX_PARALLEL)
        .map(|limit| schedule(&cards, &limits, limit))
        .collect::<Vec<_>>();
    let rows = cards
        .iter()
        .enumerate()
        .map(|(i, card)| card.view(board.ready(i), now))
        .collect::<Vec<_>>();
    desk::reauthorize(manager, context, agent, workspace).await?;
    ensure!(
        context.allows("automation.manage"),
        "Session tool not permitted"
    );
    {
        let _gate = lock(&path).await;
        ensure!(
            load(&path).await?.revision == board.revision,
            "Mission board changed. Refresh before applying changes."
        );
    }
    Ok(
        json!({"projectId":project,"revision":board.revision,"goal":board.goal,"limit":board.limit,"limits":limits,"active":active,"cards":rows,"scenarios":scenarios}),
    )
}
