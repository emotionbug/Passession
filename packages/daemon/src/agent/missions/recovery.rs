//! A checkpoint is the pre-run evidence, not a copy of the checkout or a launch
//! permit. Commit it in the same board write as the new wave. The existing
//! mission attempts and review decisions are the progress journal after that.
use super::super::{changes, desk};
use super::*;
use std::{collections::VecDeque, time::Instant};

#[cfg(test)]
mod tests;

const HISTORY: usize = 8;
const CHANGED: &str = "Mission board changed. Refresh before applying changes.";
const EXPIRED: &str = "Recovery preview changed or expired";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Checkpoint {
    id: String,
    at: String,
    revision: String,
    workspace_id: String,
    cwd: String,
    root: u32,
    graph: String,
    before: Vec<Step>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Step {
    id: u32,
    title: String,
    lane: Lane,
    tries: u32,
    worker: Option<String>,
    outcome: Option<Outcome>,
    capture: Option<Capture>,
}

#[derive(Serialize, Deserialize)]
struct Capture {
    id: String,
    changed: usize,
    partial: bool,
}

fn capture<'a>(task: &Task, sets: &'a Value) -> Option<&'a Value> {
    let worker = &task.attempts.last()?.agent_id;
    sets.as_array()?.iter().find(|set| set["agent"] == *worker)
}

impl Step {
    fn record(task: &Task, sets: &Value) -> Self {
        let attempt = task.attempts.last();
        let capture = capture(task, sets).map(|set| {
            let files = set["files"].as_array().unwrap();
            Capture {
                id: set["id"].as_str().unwrap().to_owned(),
                changed: files.iter().filter(|f| f["changed"] == true).count(),
                partial: set["omitted"] != 0 || files.iter().any(|f| f["conflict"] == true),
            }
        });
        Self {
            id: task.id,
            title: task.spec.title.clone(),
            lane: task.lane,
            tries: task.tries,
            worker: attempt.map(|a| a.agent_id.clone()),
            outcome: attempt.map(|a| a.outcome),
            capture,
        }
    }

    // Moving an old result through Backlog → Review → Done must not release
    // children of an interrupted recovery without a fresh, completed attempt.
    fn fresh_result(&self, task: &Task) -> bool {
        task.tries > self.tries
            && task.attempts.last().is_some_and(|attempt| {
                self.worker.as_ref() != Some(&attempt.agent_id)
                    && attempt.turn_id.is_some()
                    && attempt.outcome == Outcome::Completed
            })
    }
}

impl Checkpoint {
    fn local(&self, workspace: &str, cwd: &str) -> bool {
        self.workspace_id == workspace && self.cwd == cwd
    }

    fn summary(&self) -> Value {
        let root = self.before.iter().find(|step| step.id == self.root);
        json!({"id":self.id,"at":self.at,"root":self.root,"title":root.map(|step| &step.title),"count":self.before.len()})
    }
}

struct Plan {
    affected: BTreeSet<u32>,
    reset: Vec<u32>,
    run: Vec<u32>,
    shared: BTreeSet<u32>,
    graph: String,
    reason: Option<&'static str>,
}

// Expand in both directions separately. A sibling sharing a prerequisite is
// never a dependent. Board order is user-editable, not topological order.
fn descendants(board: &Board, root: u32) -> BTreeSet<u32> {
    let mut ids = BTreeSet::from([root]);
    loop {
        let count = ids.len();
        for task in &board.tasks {
            if task.spec.depends.iter().any(|id| ids.contains(id)) {
                ids.insert(task.id);
            }
        }
        if count == ids.len() {
            return ids;
        }
    }
}

fn prerequisites(board: &Board, affected: &BTreeSet<u32>) -> BTreeSet<u32> {
    let mut all = affected.clone();
    loop {
        let count = all.len();
        for task in &board.tasks {
            if all.contains(&task.id) {
                all.extend(&task.spec.depends);
            }
        }
        if count == all.len() {
            return all;
        }
    }
}

fn fingerprint(board: &Board, relevant: &BTreeSet<u32>) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(&board.goal, &board.final_checks))?);
    for &id in relevant {
        let task = &board.tasks[board.index(id)?];
        hash.update(serde_json::to_vec(&(
            id,
            &task.workspace_id,
            &task.cwd,
            &task.spec,
        ))?);
    }
    Ok(hex::encode(hash.finalize()))
}

impl Plan {
    fn build(board: &Board, root: u32, resume: Option<usize>) -> Result<Self> {
        let index = board.index(root)?;
        let selected = &board.tasks[index];
        let affected = descendants(board, root);
        let relevant = prerequisites(board, &affected);
        let graph = fingerprint(board, &relevant)?;
        let mut plan = Self {
            affected,
            reset: Vec::new(),
            run: Vec::new(),
            shared: BTreeSet::new(),
            graph,
            reason: None,
        };
        let mut reason = None;
        if let Some(i) = resume {
            let checkpoint = &board.recovery[i];
            let superseded = board.recovery[i + 1..].iter().any(|newer| {
                newer
                    .before
                    .iter()
                    .any(|step| plan.affected.contains(&step.id))
            });
            if superseded
                || checkpoint.graph != plan.graph
                || checkpoint
                    .before
                    .iter()
                    .map(|s| s.id)
                    .collect::<BTreeSet<_>>()
                    != plan.affected
            {
                plan.reason = Some("stale");
                return Ok(plan);
            }
            for step in &checkpoint.before {
                let task = &board.tasks[board.index(step.id)?];
                if matches!(task.lane, Lane::Done | Lane::Review) && !step.fresh_result(task) {
                    plan.reason = Some("oldResult");
                    return Ok(plan);
                }
            }
        } else if selected.held {
            reason = Some("held");
        } else if !board.ready(index) {
            reason = Some("waiting");
        }
        let local = |task: &Task| task.belongs(&selected.workspace_id, &selected.cwd);
        if board.tasks.iter().any(|t| local(t) && t.paused) {
            reason = Some("paused");
        }
        let mut complete = true;
        for (i, task) in board
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| plan.affected.contains(&t.id))
        {
            complete &= task.lane == Lane::Done;
            if !local(task) {
                reason = Some("foreign");
                continue;
            }
            if resume.is_none() && matches!(task.lane, Lane::Done | Lane::Review) {
                plan.reset.push(task.id);
            }
            if task.locked() {
                reason.get_or_insert("active");
                continue;
            }
            if resume.is_none() {
                if task.id == root {
                    plan.run.push(root);
                }
            } else if plan.run.len() < MAX_PARALLEL
                && matches!(task.lane, Lane::Backlog | Lane::Blocked)
                && !task.held
                && board.ready(i)
            {
                plan.run.push(task.id);
            }
            // Other accepted work (including an input to a join) may share a
            // path without appearing in this downstream closure.
            if resume.is_none() || plan.run.contains(&task.id) {
                for other in &board.tasks {
                    let protected =
                        other.locked() || matches!(other.lane, Lane::Done | Lane::Review);
                    if protected && !plan.affected.contains(&other.id) && task.conflicts(other) {
                        plan.shared.insert(other.id);
                    }
                }
            }
        }
        if !plan.shared.is_empty() {
            reason.get_or_insert("shared");
        }
        if plan.run.is_empty() {
            reason.get_or_insert(if complete { "complete" } else { "waiting" });
        }
        if reason.is_some() {
            plan.run.clear();
        }
        plan.reason = reason;
        Ok(plan)
    }

    fn checkpoint(&self, board: &mut Board, root: u32, sets: &Value) -> Result<String> {
        let selected = &board.tasks[board.index(root)?];
        let id = Uuid::new_v4().to_string();
        let checkpoint = Checkpoint {
            id: id.clone(),
            at: chrono::Utc::now()
                .format("%Y-%m-%d %H:%M:%S UTC")
                .to_string(),
            revision: board.revision.clone(),
            workspace_id: selected.workspace_id.clone(),
            cwd: selected.cwd.clone(),
            root,
            graph: self.graph.clone(),
            before: board
                .tasks
                .iter()
                .filter(|t| self.affected.contains(&t.id))
                .map(|t| Step::record(t, sets))
                .collect(),
        };
        // Invalidate the entire reviewed subgraph together; move_to() would
        // reject resetting a parent first. Never clear attempt history or holds.
        for task in &mut board.tasks {
            if self.reset.contains(&task.id) {
                task.lane = Lane::Blocked;
            }
        }
        if board.recovery.len() >= HISTORY {
            board.recovery.remove(0);
        }
        board.recovery.push(checkpoint);
        board.validate()?;
        Ok(id)
    }
}

struct Permit {
    owner: String,
    token: String,
    digest: String,
    at: Instant,
}

static PREVIEWS: Mutex<VecDeque<Permit>> = Mutex::new(VecDeque::new());

impl Permit {
    fn issue(owner: String, digest: String) -> String {
        let token = Uuid::new_v4().to_string();
        let mut previews = PREVIEWS.lock().unwrap();
        previews.retain(|p| p.owner != owner);
        previews.truncate(63);
        previews.push_front(Permit {
            owner,
            token: token.clone(),
            digest,
            at: Instant::now(),
        });
        token
    }

    fn consume(owner: &str, token: &str, digest: &str) -> Result<()> {
        let mut previews = PREVIEWS.lock().unwrap();
        let i = previews
            .iter()
            .position(|p| p.owner == owner && p.token == token)
            .context(EXPIRED)?;
        let permit = previews.remove(i).unwrap();
        ensure!(
            permit.digest == digest && permit.at.elapsed() < Duration::from_secs(180),
            EXPIRED
        );
        Ok(())
    }
}

// Hash only exact work inputs. Directory scopes, large files and private files
// cannot be compared by the capture reader; report that limitation in preview.
async fn work_inputs(
    context: &RequestContext,
    cwd: &str,
    board: &Board,
    plan: &Plan,
) -> Result<(String, usize)> {
    let paths: BTreeSet<_> = board
        .tasks
        .iter()
        .filter(|t| plan.run.contains(&t.id))
        .flat_map(|t| t.spec.scopes.iter().cloned())
        .collect();
    let cwd = tokio::fs::canonicalize(cwd).await?;
    let cancel = context.cancellation();
    tokio::task::spawn_blocking(move || {
        let mut hash = Sha256::new();
        let mut unchecked = 0;
        hash.update(cwd.as_os_str().as_encoded_bytes());
        for path in paths {
            ensure!(!cancel.is_cancelled(), "Request cancelled");
            let image = match changes::proof_hash(&cwd, &path) {
                Ok(Some(digest)) => digest,
                Ok(None) => "absent".into(),
                Err(_) => {
                    unchecked += 1;
                    "unverified".into()
                }
            };
            hash.update(serde_json::to_vec(&(path, image))?);
        }
        Ok((hex::encode(hash.finalize()), unchecked))
    })
    .await?
}

fn card(task: &Task, board: &Board, index: usize) -> Value {
    let attempt = task.attempts.last();
    json!({"id":task.id,"title":task.spec.title,"lane":task.lane,"tries":task.tries,
        "worker":attempt.map(|a| &a.agent_id),"outcome":attempt.map(|a| a.outcome),
        "held":task.held,"paused":task.paused,"queued":task.wave.is_some() && task.lane==Lane::Backlog,
        "ready":board.ready(index)})
}

pub(in crate::agent) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let app = manager.app()?;
    let project = required(workspace, "projectId")?;
    let cwd = required(agent, "cwd")?;
    let workspace_id = required(agent, "workspaceId")?;
    let action = required(input, "action")?;
    ensure!(
        input["projectId"] == project,
        "Session or directory changed"
    );
    ensure!(
        matches!(action, "get" | "preview" | "confirm"),
        "Unknown recovery action"
    );
    let path = file(&app.home, project);
    let board = {
        let _gate = lock(&path).await;
        reconciled(manager, &path).await?
    };
    ensure!(
        context.is_live() && context.allows("automation.manage"),
        "Session tool not permitted"
    );
    let mut data = json!({"projectId":project,"revision":board.revision});
    if action == "get" {
        let mut cards: Vec<_> = board
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| task.belongs(workspace_id, cwd))
            .map(|(i, task)| card(task, &board, i))
            .collect();
        cards.sort_by_key(|t| t["lane"] != "blocked");
        data["cards"] = Value::Array(cards);
        data["checkpoints"] = Value::Array(
            board
                .recovery
                .iter()
                .rev()
                .filter(|cp| cp.local(workspace_id, cwd))
                .map(Checkpoint::summary)
                .collect(),
        );
        return Ok(data);
    }
    if action == "confirm" || input.get("revision").is_some() {
        ensure!(input["revision"] == board.revision, CHANGED);
    }
    let resume = if let Some(id) = input.get("checkpointId").filter(|v| !v.is_null()) {
        Some(
            board
                .recovery
                .iter()
                .position(|cp| *id == cp.id && cp.local(workspace_id, cwd))
                .context(CHANGED)?,
        )
    } else {
        None
    };
    let root = match resume {
        Some(i) => {
            let cp = &board.recovery[i];
            data["checkpoint"] = cp.summary();
            data["before"] = serde_json::to_value(&cp.before)?;
            if board.index(cp.root).is_err() {
                ensure!(action == "preview", CHANGED);
                data["reason"] = json!("stale");
                return Ok(data);
            }
            cp.root
        }
        None => task_id(&input["id"])?,
    };
    let selected = &board.tasks[board.index(root)?];
    ensure!(selected.belongs(workspace_id, cwd), CHANGED);
    let plan = Plan::build(&board, root, resume)?;
    data["id"] = json!(root);
    data["reason"] = json!(plan.reason);
    if plan.reason == Some("stale") {
        ensure!(action == "preview", CHANGED);
        return Ok(data);
    }
    let sets = changes::proof_sets(&app.home, project, Path::new(cwd)).await?;
    let mut rows = Vec::new();
    let mut preserved = Vec::new();
    for (i, task) in board.tasks.iter().enumerate() {
        if !plan.affected.contains(&task.id) {
            if matches!(task.lane, Lane::Review | Lane::Done) {
                preserved.push(task.id);
            }
            continue;
        }
        if !task.belongs(workspace_id, cwd) {
            rows.push(json!({"id":task.id,"foreign":true,"lane":task.lane}));
            continue;
        }
        let mut row = card(task, &board, i);
        row["spec"] = serde_json::to_value(&task.spec)?;
        if let Some(set) = capture(task, &sets) {
            row["capture"] = set.clone();
        }
        rows.push(row);
    }
    data["cards"] = Value::Array(rows);
    data["preserved"] = json!(preserved);
    data["reset"] = json!(plan.reset);
    data["run"] = json!(plan.run);
    data["shared"] = json!(plan.shared);
    if plan.reason.is_some() {
        ensure!(action == "preview", CHANGED);
        return Ok(data);
    }
    let (inputs, unchecked) = work_inputs(context, cwd, &board, &plan).await?;
    data["unchecked"] = json!(unchecked);
    data["goal"] = json!(board.goal);
    let owner = json!([
        context.source_id(),
        context.session_id(),
        agent["id"],
        agent["createdAt"],
        agent["provider"],
        workspace_id,
        workspace["cwd"],
        cwd,
        project,
        path.to_string_lossy()
    ])
    .to_string();
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(&(&data, &inputs))?));
    if action == "preview" {
        data["token"] = json!(Permit::issue(owner, digest));
        return Ok(data);
    }
    Permit::consume(&owner, required(input, "token")?, &digest)?;
    // File/capture reads run outside the mission lock. Reconcile again before
    // applying the reviewed selection; a stale preview is never rebased.
    for task in board
        .tasks
        .iter()
        .filter(|t| plan.reset.contains(&t.id) && !plan.run.contains(&t.id))
    {
        ensure!(context.is_live(), "Session tool not permitted");
        task.check_previous(manager, None).await?;
    }
    let _gate = lock(&path).await;
    let mut current = reconciled(manager, &path).await?;
    ensure!(current.revision == board.revision, CHANGED);
    desk::reauthorize(manager, context, agent, workspace).await?;
    ensure!(
        context.allows("automation.manage"),
        "Session tool not permitted"
    );
    let checkpoint = match resume {
        Some(i) => current.recovery[i].id.clone(),
        None => plan.checkpoint(&mut current, root, &sets)?,
    };
    queue_selected(
        &app,
        context,
        agent,
        project,
        &path,
        &mut current,
        &plan.run,
    )
    .await?;
    Ok(
        json!({"projectId":project,"revision":current.revision,"checkpointId":checkpoint,"queued":plan.run}),
    )
}
