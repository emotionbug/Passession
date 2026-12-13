//! Read-only regression tracing. Compare the selected good commit through
//! HEAD and current files, then correlate the strongest evidence with local
//! captures, declared task scopes and completed tool calls.
mod history;
mod rank;
#[cfg(test)]
mod tests;

use super::{AgentManager, changes, desk, missions, required, text};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use history::Git;
use rank::{Query, Trace};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

fn array<'a>(row: &'a Value, key: &str) -> &'a [Value] {
    row[key].as_array().map_or(&[], Vec::as_slice)
}

fn task_matches(task: &Value, agent: &Value, path: &str) -> bool {
    task["workspaceId"] == agent["workspaceId"]
        && task["cwd"] == agent["cwd"]
        && !array(task, "attempts").is_empty()
        && array(&task["spec"], "scopes")
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s != "." && Path::new(path).starts_with(s))
}

fn edited(page: &Value, cwd: &Path, paths: &BTreeSet<String>) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut add = |path: &str| {
        let path = Path::new(path);
        let relative = path.strip_prefix(cwd).unwrap_or(path);
        if let Some(name) = relative.to_str() {
            let name = name.replace('\\', "/");
            if let Some(matched) = paths.get(name.strip_prefix("./").unwrap_or(&name)) {
                found.insert(matched.clone());
            }
        }
    };
    for row in array(page, "rows") {
        let item = &row["item"];
        if item["type"] != "tool_call" || item["status"] != "completed" || !item["error"].is_null()
        {
            continue;
        }
        let detail = &item["detail"];
        if matches!(
            text(detail, "type"),
            Some("write" | "edit" | "file_write" | "file_edit")
        ) {
            for path in text(detail, "filePath")
                .into_iter()
                .chain(
                    array(&item["metadata"], "additionalEditPaths")
                        .iter()
                        .filter_map(Value::as_str),
                )
                .take(32)
            {
                add(path);
            }
        }
        if matches!(text(item, "name"), Some("apply_patch" | "fileChange")) {
            for file in array(&item["input"], "files")
                .iter()
                .chain(array(&detail["output"], "files"))
                .take(32)
            {
                if let Some(path) = text(file, "path") {
                    add(path);
                }
            }
        }
    }
    found
}

async fn related(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    project: &str,
    trace: &mut Trace,
    cancel: &CancellationToken,
) -> Result<Value> {
    let paths: BTreeSet<_> = trace
        .candidates
        .iter()
        .flat_map(|c| c.hits.iter().map(|h| h.path.clone()))
        .collect();
    if paths.is_empty() {
        return Ok(json!({}));
    }
    let cwd = Path::new(required(agent, "cwd")?);
    let app = manager.app()?;
    let (blocks, partial) = changes::trace_blocks(
        &app.home,
        project,
        cwd.to_owned(),
        paths.clone(),
        cancel.clone(),
    )
    .await?;
    trace.partial |= partial;
    let mut selected = Vec::new();
    for candidate in &mut trace.candidates {
        for hit in &mut candidate.hits {
            for block in blocks.iter().filter(|b| b.path == hit.path) {
                // An exact commit event is stronger than identical text; the
                // same edit may have been made independently or reverted.
                let matched = match &block.sha {
                    Some(sha) => sha == &candidate.sha,
                    None => hit.digest == Some(block.digest),
                };
                if !matched {
                    continue;
                }
                if hit.blocks.len() == 4 {
                    trace.partial = true;
                    break;
                }
                hit.blocks.push(selected.len());
                selected.push(block);
            }
        }
    }
    let board = missions::snapshot(manager, project).await?;
    let mut tasks = BTreeMap::new();
    for path in &paths {
        let mut matches = Vec::new();
        for task in array(&board, "tasks")
            .iter()
            .rev()
            .filter(|task| task_matches(task, agent, path))
        {
            if matches.len() == 4 {
                trace.partial = true;
                break;
            }
            let attempt = array(task, "attempts").last().unwrap();
            matches.push(json!({"id":task["id"],"title":task["spec"]["title"],"agent":attempt["agentId"],"provider":attempt["provider"]}));
        }
        if !matches.is_empty() {
            tasks.insert(path, matches);
        }
    }
    let mut sessions = manager
        .list_workspace_snapshots(required(agent, "workspaceId")?)
        .await?;
    sessions.retain(|s| {
        s["workspaceId"] == agent["workspaceId"]
            && s["cwd"] == agent["cwd"]
            && s["internal"] != true
            && s["archivedAt"].is_null()
    });
    sessions.sort_by(|a, b| {
        (a["id"] != agent["id"])
            .cmp(&(b["id"] != agent["id"]))
            .then_with(|| text(b, "updatedAt").cmp(&text(a, "updatedAt")))
    });
    let mut agents: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut limited = sessions.len() > 8;
    let options = json!({"direction":"tail","limit":100});
    for session in sessions.iter().take(8) {
        ensure!(
            context.is_live() && !context.cancellation().is_cancelled(),
            "Request cancelled"
        );
        let id = required(session, "id")?;
        if manager.authorize(context.principal(), id).await.is_err() {
            limited = true;
            continue;
        }
        let Ok(page) = manager.observe_timeline(id, &options).await else {
            limited = true;
            continue;
        };
        limited |= page["hasOlder"] == true;
        for path in edited(&page, cwd, &paths) {
            let title = text(session, "title").unwrap_or_default();
            agents.entry(path).or_default().push(json!({"id":id,"provider":session["provider"],"title":&title[..title.floor_char_boundary(title.len().min(144))]}));
        }
    }
    Ok(json!({"blocks":selected,"tasks":tasks,"agents":agents,"limited":limited}))
}

async fn run(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    let project = required(workspace, "projectId")?;
    ensure!(
        input["projectId"] == project,
        "Session or directory changed"
    );
    let cwd = required(agent, "cwd")?;
    let root = tokio::fs::canonicalize(cwd).await?;
    ensure!(
        root.starts_with(tokio::fs::canonicalize(required(workspace, "cwd")?).await?),
        "Session or directory changed"
    );
    let git = Git::new(&root, cancel)?;
    let head = git.head().await?;
    let result = match required(input, "action")? {
        "list" => json!({"projectId":project,"head":head,"recent":git.recent(&head).await?}),
        "trace" => {
            ensure!(
                input.get("head").is_none_or(|v| v == head.as_str()),
                "HEAD changed; choose a good revision again"
            );
            let query = Query::parse(input, Path::new(cwd))?;
            let good = git.resolve(required(input, "good")?, &head).await?;
            let mut trace = git.trace(&query, &good, &head).await?;
            let links = related(manager, context, agent, project, &mut trace, cancel).await?;
            json!({"projectId":project,"good":good,"head":head,"scanned":trace.scanned,"matched":trace.matched,"partial":trace.partial,
                "path":trace.query.path,"line":trace.query.line,"literal":!trace.query.literal.is_empty(),"candidates":trace.candidates,"links":links})
        }
        _ => bail!("Unknown regression action"),
    };
    ensure!(
        git.head().await? == head && tokio::fs::canonicalize(cwd).await? == root,
        "HEAD or directory changed during trace"
    );
    desk::reauthorize(manager, context, agent, workspace).await?;
    Ok(result)
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let cancel = context.cancellation().child_token();
    let _stop = cancel.clone().drop_guard();
    tokio::select! {
        _ = cancel.cancelled() => bail!("Request cancelled"),
        result = tokio::time::timeout(Duration::from_secs(40),run(manager,context,agent,workspace,input,&cancel)) => {
            result.context("Trace timed out; narrow the range or file")?
        }
    }
}
