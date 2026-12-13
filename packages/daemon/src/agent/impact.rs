//! Session-scoped change previews and explicitly saved diagnosis drafts.
pub(super) mod scan;

use super::{AgentManager, missions, required, text};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path, sync::LazyLock};

fn private(value: &str) -> bool {
    static KEYS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r"(?i)-----BEGIN .*PRIVATE KEY|://[^/\s]+:[^/\s]+@|\bbearer\s+\S+|",
        r#"(?:secret|token|pass(?:word|wd)|authorization|api[_-]?key|cookie|credential)\\?['"]?\s*[:=]|"#,
        r"--(?:token|password|api-key|secret)\s|\b(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|ASIA|AIza)[a-z0-9_-]{8,}"
    )).unwrap()
    });
    KEYS.is_match(value)
}

fn failures(page: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    for row in page["rows"].as_array().into_iter().flatten().rev() {
        let item = &row["item"];
        let detail = &item["detail"];
        let exit = detail["exitCode"].as_i64();
        if item["type"] != "tool_call"
            || detail["type"] != "shell"
            || !(item["status"] == "failed"
                || (item["status"] == "completed" && exit.is_some_and(|v| v != 0)))
        {
            continue;
        }
        let command = text(detail, "command").unwrap_or_default();
        let output = text(detail, "output")
            .filter(|s| !s.is_empty())
            .or_else(|| text(item, "error"))
            .unwrap_or_default();
        // Never slice through credential blocks or store a partial command as a reproduction step.
        let hidden_command = command.len() > 512 || private(command);
        let hidden_output = output.len() > 256 * 1024 || private(output);
        let output = if hidden_output { "" } else { output };
        let start = output.ceil_char_boundary(output.len().saturating_sub(3584));
        rows.push(json!({"exit":exit, "command":if hidden_command {""} else {command},
            "output":&output[start..], "partial":start>0 || hidden_output || hidden_command,
            "time":text(row,"timestamp").filter(|v|v.len()<=48), "cwd":text(detail,"cwd").filter(|v|v.len()<=384 && !private(v))}));
        if rows.len() == 8 {
            break;
        }
    }
    rows
}

fn edited<'a>(cwd: &Path, paths: &BTreeSet<&'a Path>, item: &Value) -> Option<&'a Path> {
    if item["type"] != "tool_call" || item["status"] != "completed" {
        return None;
    }
    let select = |value: &Value| {
        let path = Path::new(value.as_str()?);
        let relative = if path.is_absolute() {
            path.strip_prefix(cwd).ok()?
        } else {
            path
        };
        paths.get(relative).copied()
    };
    let detail = &item["detail"];
    if matches!(text(detail, "type"), Some("write" | "edit")) {
        return select(&detail["filePath"]).or_else(|| {
            item["metadata"]["additionalEditPaths"]
                .as_array()?
                .iter()
                .take(64)
                .find_map(select)
        });
    }
    if item["name"] == "apply_patch" && detail["type"] == "unknown" {
        return detail["output"]["files"]
            .as_array()?
            .iter()
            .take(64)
            .find_map(|file| select(&file["path"]));
    }
    None
}

async fn sessions(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    report: &Value,
) -> Result<Vec<Value>> {
    let mut paths = BTreeSet::new();
    if let Some(path) = text(report, "path").filter(|p| !p.is_empty()) {
        paths.insert(Path::new(path));
    }
    for group in ["calls", "references", "tests"] {
        paths.extend(
            report[group]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|site| text(site, "path").map(Path::new)),
        );
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let cwd = Path::new(required(agent, "cwd")?);
    let mut sessions = manager
        .list_workspace_snapshots(required(agent, "workspaceId")?)
        .await?;
    sessions.retain(|s| {
        s["workspaceId"] == agent["workspaceId"]
            && s["cwd"] == agent["cwd"]
            && s["internal"] != true
            && s["archivedAt"].is_null()
    });
    sessions.sort_unstable_by(|a, b| text(b, "updatedAt").cmp(&text(a, "updatedAt")));
    let mut related = Vec::new();
    let options = json!({"direction":"tail","limit":64});
    for session in sessions.iter().take(8) {
        ensure!(
            context.is_live() && !context.cancellation().is_cancelled(),
            "Canceled"
        );
        let id = required(session, "id")?;
        if id.len() > 512 || manager.authorize(context.principal(), id).await.is_err() {
            continue;
        }
        let Ok(page) = manager.observe_timeline(id, &options).await else {
            continue;
        };
        if let Some(path) = page["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .find_map(|row| edited(cwd, &paths, &row["item"]))
        {
            let title = text(session, "title")
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            related.push(
                json!({"id":id, "title":title.chars().take(96).collect::<String>(),"path":path}),
            );
        }
    }
    Ok(related)
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let cancel = context.cancellation();
    ensure!(context.is_live() && !cancel.is_cancelled(), "Canceled");
    let action = required(input, "action")?;
    match action {
        "diagnosis" => {
            ensure!(
                context.allows("workspace.write") && context.allows("automation.manage"),
                "Session tool not permitted"
            );
            ensure!(
                input["confirmed"] == true && input["project"] == workspace["projectId"],
                "Session or directory changed"
            );
            let title = required(input, "title")?;
            let brief = required(input, "brief")?;
            ensure!(
                title.len() <= 192 && brief.len() <= 8192 && !brief.trim().is_empty(),
                "Diagnosis is too long or empty"
            );
            ensure!(
                !private(title) && !private(brief),
                "Remove credentials from the diagnosis"
            );
            let id = missions::add_draft(
                manager,
                agent,
                workspace,
                title,
                brief,
                required(input, "provider")?,
                required(input, "model")?,
            )
            .await?;
            return Ok(json!({"id":id}));
        }
        "failures" => {
            let page = manager
                .observe_timeline(
                    required(agent, "id")?,
                    &json!({"direction":"tail","limit":100}),
                )
                .await?;
            return Ok(json!({"failures":failures(&page)}));
        }
        "files" | "symbols" | "analyze" | "review" | "locate" => (),
        _ => bail!("Unknown impact action"),
    }
    let cwd = required(agent, "cwd")?.to_owned();
    let workspace = required(workspace, "cwd")?.to_owned();
    let get = |key: &str, limit: usize| -> Result<String> {
        let s = match input.get(key) {
            Some(value) => value
                .as_str()
                .context("Expected text for the impact query")?,
            None => "",
        };
        ensure!(s.len() <= limit, "Impact query too long");
        Ok(s.to_owned())
    };
    let path = get("path", 384)?;
    let symbol = get("symbol", 96)?;
    let revision = get("revision", 64)?;
    let snapshot = get("snapshot", 64)?;
    let line = input["line"].as_u64();
    let op = action.to_owned();
    let mut report = tokio::task::spawn_blocking(move || {
        let root = scan::root(Path::new(&cwd), Path::new(&workspace))?;
        match op.as_str() {
            "files" => scan::files(&root, &path, &cancel),
            "symbols" => scan::symbols(&root, &path),
            "locate" => scan::locate(
                &root,
                &path,
                line.context("Missing source line")?,
                &revision,
            ),
            _ => {
                let report = scan::analyze(&root, &path, &symbol, &revision, &cancel)?;
                if op == "review" {
                    scan::require_snapshot(&report, &snapshot)?;
                    return Ok(json!({"snapshot":snapshot}));
                }
                Ok(report)
            }
        }
    })
    .await??;
    if action == "analyze" {
        let related = sessions(manager, context, agent, &report).await?;
        report["sessions"] = Value::Array(related);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impact_uses_structured_shell_failures_not_chat_or_canceled_calls() {
        let failed = |status: &str, exit: i64, output: &str| json!({"item":{"type":"tool_call","status":status,"detail":{"type":"shell","command":"cargo build","output":output,"exitCode":exit}}});
        let page = json!({"rows":[failed("completed",1,"compiler error"), failed("canceled",1,"canceled"), failed("completed",0,"success"),
            {"item":{"type":"assistant_message","text":"cargo build failed"}},failed("failed",1,"token=hidden\ncompiler error")]});
        let rows = failures(&page);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["partial"], true);
        assert_eq!(rows[0]["output"], "");
        assert_eq!(rows[1]["output"], "compiler error");
    }

    #[test]
    fn impact_navigation_requires_matching_completed_edit() {
        let root = Path::new("repo");
        let paths = BTreeSet::from([Path::new("src/main.rs")]);
        let item = |kind: &str, path: &str| json!({"type":"tool_call","status":"completed","detail":{"type":kind,"filePath":path}});
        assert!(edited(root, &paths, &item("read", "src/main.rs")).is_none());
        assert!(edited(root, &paths, &item("edit", "../src/main.rs")).is_none());
        assert!(edited(root, &paths, &item("write", "src/main.rs")).is_some());
    }
}
