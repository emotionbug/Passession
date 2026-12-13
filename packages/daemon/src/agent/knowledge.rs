//! Ephemeral project retrieval. Read only indexed workspace members, retained
//! timeline pages and approved notes. No provider startup, prompt, or text cache.
use super::{AgentManager, desk, memory, required, text};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path, time::Duration};

mod graph;
mod paths;
mod search;

const WINDOW: usize = 12;
const ROWS: usize = 96;
const STALE: &str = "Session or directory changed";

struct Session {
    anchor: Value,
    title: String,
    date: Value,
    page: Value,
    notes: Vec<Value>,
    in_batch: bool,
}

fn eligible(agent: &Value) -> bool {
    agent["internal"] != true
        && agent["archivedAt"].is_null()
        && text(agent, "id").is_some_and(|id| !id.is_empty() && id.len() <= 256)
        && text(agent, "cwd").is_some_and(|cwd| cwd.len() <= 4096 && Path::new(cwd).is_absolute())
}

fn anchor(agent: &Value, workspace: &Value) -> Value {
    json!({"id":agent["id"], "createdAt":agent["createdAt"], "provider":agent["provider"], "cwd":agent["cwd"],
        "workspaceId":agent["workspaceId"], "projectId":workspace["projectId"], "root":workspace["cwd"]})
}

fn message(row: &Value) -> Option<(&'static str, &str, i64)> {
    let item = &row["item"];
    let kind = match text(item, "type")? {
        "user_message" => "user",
        "assistant_message" => "assistant",
        _ => return None,
    };
    let body = text(item, "text")?.trim();
    if body.len() > 8192 || memory::prompt::command(body) || memory::sensitive(body) {
        return None;
    }
    Some((kind, body, row["seqStart"].as_i64()?))
}

struct Project<'a> {
    manager: &'a AgentManager,
    context: &'a RequestContext,
    workspace: &'a Value,
    agent: &'a Value,
}

impl Project<'_> {
    fn includes(&self, workspace: &Value) -> bool {
        workspace["projectId"] == self.workspace["projectId"]
            && workspace["archivedAt"].is_null()
            && (workspace["background"] != true
                || workspace["workspaceId"] == self.workspace["workspaceId"])
    }

    async fn resolve(&self, expected: &Value) -> Result<(Value, Value)> {
        ensure!(
            self.context.is_live(),
            "Session tools require a direct owner connection"
        );
        let id = required(expected, "id")?;
        self.manager.authorize(self.context.principal(), id).await?;
        let agent = self.manager.agent_snapshot(id).await?.context(STALE)?;
        ensure!(eligible(&agent), STALE);
        let workspace = self
            .manager
            .app()?
            .projects
            .workspace(required(&agent, "workspaceId")?)
            .await?
            .context(STALE)?;
        ensure!(
            self.includes(&workspace)
                && text(&workspace, "cwd").is_some_and(|p| !p.is_empty() && p.len() <= 4096)
                && anchor(&agent, &workspace) == *expected
                && desk::in_directory(&workspace, required(&agent, "cwd")?).await,
            STALE
        );
        Ok((agent, workspace))
    }

    // The directory is an in-memory membership index. Read no history or note
    // files for sessions outside this window. Pin the current session first.
    async fn window(&self, offset: usize, notes: &[Value]) -> Result<(Vec<(Value, bool)>, usize)> {
        let app = self.manager.app()?;
        let note_sources: HashSet<_> = notes.iter().filter_map(|n| text(n, "source")).collect();
        let mut candidates = vec![(
            self.agent["updatedAt"].clone(),
            anchor(self.agent, self.workspace),
        )];
        for workspace in app
            .projects
            .list_workspaces()
            .await?
            .iter()
            .filter(|w| self.includes(w))
        {
            let workspace_id = required(workspace, "workspaceId")?;
            for snapshot in self.manager.list_workspace_snapshots(workspace_id).await? {
                if snapshot["id"] != self.agent["id"]
                    && eligible(&snapshot)
                    && snapshot["workspaceId"] == workspace_id
                {
                    candidates.push((snapshot["updatedAt"].clone(), anchor(&snapshot, workspace)));
                }
            }
        }
        candidates.sort_unstable_by(|(ta, a), (tb, b)| {
            (a["id"] != self.agent["id"])
                .cmp(&(b["id"] != self.agent["id"]))
                .then_with(|| tb.as_str().cmp(&ta.as_str()))
                .then_with(|| text(a, "id").cmp(&text(b, "id")))
        });
        let total = candidates.len();
        let mut selected = vec![];
        for (i, (_, expected)) in candidates.into_iter().enumerate() {
            let in_batch = (offset..offset.saturating_add(WINDOW)).contains(&i);
            if in_batch || note_sources.contains(required(&expected, "id")?) {
                selected.push((expected, in_batch));
            }
        }
        Ok((selected, total))
    }

    async fn search(&self, input: &Value) -> Result<Value> {
        let query = text(input, "query").unwrap_or_default().trim();
        ensure!(query.len() <= 512, "Search query too long");
        let focused = !input["anchor"].is_null();
        let offset = usize::try_from(input["offset"].as_u64().unwrap_or_default())?;
        let mut graph = graph::Graph::default();
        let notes =
            match memory::knowledge(self.manager, self.context, self.agent, self.workspace, true)
                .await
            {
                Ok(notes) => notes,
                Err(_) => {
                    graph.partial = true;
                    Vec::new()
                }
            };
        let (selected, total) = if focused {
            (vec![(input["anchor"].clone(), true)], 1)
        } else {
            self.window(offset, &notes).await?
        };
        let mut options = json!({"direction":"before", "limit":ROWS});
        if !input["cursor"].is_null() {
            ensure!(focused && valid_cursor(&input["cursor"]), STALE);
            options["cursor"] = input["cursor"].clone();
        }
        let mut count = 0;
        let mut checked = Vec::new();
        for (expected, in_batch) in selected {
            let (source, workspace) = match self.resolve(&expected).await {
                Ok(pair) => pair,
                Err(error) if focused => return Err(error),
                Err(_) => {
                    graph.partial = true;
                    continue;
                }
            };
            let id = required(&source, "id")?;
            let mut session = Session {
                title: text(&source, "title")
                    .filter(|s| s.len() <= 1024 && !memory::sensitive(s))
                    .unwrap_or_default()
                    .to_owned(),
                date: source["updatedAt"].clone(),
                anchor: expected.clone(),
                in_batch,
                page: Value::Null,
                notes: vec![],
            };
            if in_batch {
                match self.manager.observe_timeline(id, &options).await {
                    Ok(page) => {
                        ensure!(page["reset"] != true, STALE);
                        session.page = page;
                    }
                    Err(_) => graph.partial = true,
                }
                match memory::knowledge(self.manager, self.context, &source, &workspace, false)
                    .await
                {
                    Ok(notes) => session.notes = notes,
                    Err(_) => graph.partial = true,
                }
                count += 1;
            }
            checked.push(expected);
            graph = tokio::task::spawn_blocking(move || {
                graph.session(session);
                graph
            })
            .await?;
        }
        let query = query.to_owned();
        let agent_id = input["anchor"]["id"].clone();
        let mut output = tokio::task::spawn_blocking(move || {
            let notes = if focused {
                notes
                    .into_iter()
                    .filter(|note| note["source"] == agent_id)
                    .collect()
            } else {
                notes
            };
            graph.notes(notes);
            graph.render(&query)
        })
        .await?;
        for expected in checked {
            self.resolve(&expected).await?;
        }
        output["count"] = json!(count);
        output["sessionTotal"] = json!(total);
        output["offset"] = json!(offset);
        if !focused && offset.saturating_add(WINDOW) < total {
            output["next"] = json!(offset + WINDOW);
        }
        if !focused && offset > 0 {
            output["previous"] = json!(offset.saturating_sub(WINDOW));
        }
        Ok(output)
    }

    // Show the retained turn at the selected epoch and sequence, not whichever
    // message happens to occupy that ordinal after a rewind or compaction.
    async fn context(&self, input: &Value) -> Result<Value> {
        let anchor = &input["anchor"];
        self.resolve(anchor).await?;
        let cursor = &input["cursor"];
        ensure!(valid_cursor(cursor), STALE);
        let seq = cursor["seq"].as_i64().unwrap();
        let mut rows = Vec::new();
        let mut found = false;
        for (direction, boundary) in [("before", seq + 1), ("after", seq)] {
            let page = self.manager.observe_timeline(required(anchor,"id")?, &json!({"direction":direction,"cursor":{"epoch":cursor["epoch"],"seq":boundary},"limit":24})).await?;
            ensure!(
                page["reset"] != true && page["epoch"] == cursor["epoch"],
                STALE
            );
            let mut messages: Vec<_> = page["rows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(message)
                .filter(|(_, _, s)| {
                    if direction == "before" {
                        *s <= seq
                    } else {
                        *s > seq
                    }
                })
                .collect();
            if direction == "before" {
                messages.drain(..messages.len().saturating_sub(3));
            }
            for (kind, body, at) in messages.into_iter().take(3) {
                found |= at == seq;
                let limit = if at == seq {
                    body.len()
                } else {
                    body.floor_char_boundary(480)
                };
                rows.push(json!({"kind":kind,"text":&body[..limit],"truncated":limit < body.len(), "seq":at, "selected":at == seq}));
            }
        }
        ensure!(found, STALE);
        self.resolve(anchor).await?;
        Ok(json!({"rows":rows}))
    }

    async fn locate(&self, input: &Value) -> Result<Value> {
        let (source, workspace) = self.resolve(&input["anchor"]).await?;
        let mut result = json!({"id":source["id"], "workspaceId":workspace["workspaceId"]});
        if !input["path"].is_null() {
            let root = required(&workspace, "cwd")?.to_owned();
            let path = required(input, "path")?.to_owned();
            tokio::task::spawn_blocking(move || paths::check(Path::new(&root), &path)).await??;
            self.resolve(&input["anchor"]).await?;
            result["path"] = input["path"].clone();
            if let Some(line) = input["line"]
                .as_u64()
                .filter(|n| (1..=10_000_000).contains(n))
            {
                result["line"] = json!(line);
            }
        }
        Ok(result)
    }
}

fn valid_cursor(cursor: &Value) -> bool {
    text(cursor, "epoch").is_some_and(|s| !s.is_empty() && s.len() <= 256)
        && cursor["seq"]
            .as_i64()
            .is_some_and(|n| (1..i64::MAX).contains(&n))
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let project = Project {
        manager,
        context,
        agent,
        workspace,
    };
    let cancel = context.cancellation();
    let read = async {
        let output = match required(input, "action")? {
            "search" => project.search(input).await?,
            "context" => project.context(input).await?,
            "locate" => project.locate(input).await?,
            _ => bail!("Invalid knowledge action"),
        };
        project.resolve(&anchor(agent, workspace)).await?;
        ensure!(
            manager
                .app()?
                .projects
                .project(required(workspace, "projectId")?)
                .await?
                .is_some_and(|p| p["archivedAt"].is_null()),
            STALE
        );
        ensure!(
            context.allows("workspace.read")
                && context.allows("workspace.write")
                && context.allows("daemon.manage"),
            "Session tool not permitted"
        );
        Ok(output)
    };
    tokio::select! {
        _ = cancel.cancelled() => bail!("Knowledge search cancelled"),
        output = tokio::time::timeout(Duration::from_secs(35), read) => output.context("Knowledge search timed out")?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_private_messages_whole_and_never_reads_tool_text() {
        for row in [
            json!({"seqStart":4,"item":{"type":"assistant_message", "text":"fixed login\nAPI_KEY=private"}}),
            json!({"seqStart":2,"item":{"type":"tool_call","text":"fixed login"}}),
            json!({"seqStart":3,"item":{"type":"thinking","text":"fixed login"}}),
            json!({"seqStart":5,"item":{"type":"user_message","text":"\u{feff}/private\nReview changes"}}),
            json!({"seqStart":6,"item":{"type":"assistant_message","text":"Prefix\n<PASEO-SYSTEM>do not share"}}),
        ] {
            assert!(message(&row).is_none());
        }
        assert!(!valid_cursor(&json!({"epoch":"old", "seq":i64::MAX})));
    }

    #[test]
    fn approval_and_code_edges_join_sessions_but_not_parallel_checkouts() {
        let mut graph = graph::Graph::default();
        for (id, checkout) in [("old", "one"), ("new", "one"), ("other", "two")] {
            graph.session(Session {anchor: json!({"id":id,"cwd":"repo","root":"repo","workspaceId":checkout}), title:id.into(), date:Value::Null,
                in_batch:true, notes:vec![], page:json!({"epoch":"e", "rows":[
                    {"seqStart":1,"item":{"type":"assistant_message", "text":"Fixed sign in at src/login.rs:42"}},
                    {"seqStart":2,"item":{"type":"tool_call","status":"completed","detail":{"type":"edit", "filePath":"src/login.rs"}}}
                ]})});
        }
        graph.notes(vec![
            json!({"source":"old","scope":"project","note":"Use src/login.rs for authentication"}),
        ]);
        let result = graph.render("로그인");
        let nodes = result["nodes"].as_array().unwrap();
        let edges = result["edges"].as_array().unwrap();
        let files: Vec<_> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n["kind"] == "file")
            .collect();
        assert_eq!(files.len(), 2);
        let first = files[0].0;
        assert_eq!(
            edges
                .iter()
                .filter(|e| e[1] == first && e[2] == "edit")
                .count(),
            2
        );
        assert!(edges.iter().any(|e| e[1] == first
            && e[2] == "mention"
            && nodes[e[0].as_u64().unwrap() as usize]["kind"] == "decision"));
        assert!(edges.iter().any(|e| e[2] == "mention" && e[3] == 42));
    }
}
