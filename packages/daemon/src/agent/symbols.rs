//! One consent, one source snapshot, one short-lived language server. No client
//! command line, LSP method, URI, server configuration or workspace edit crosses in.
mod project;
mod protocol;
mod query;
mod tools;

use super::{AgentManager, desk, impact::scan, required};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CHANGED: &str = "symbols.changed";
const INVALID: &str = "symbols.invalid";
const CANCELLED: &str = "symbols.cancelled";
const EXPIRED: &str = "symbols.expired";
const LIMIT: &str = "symbols.limit";

#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq)]
struct Point {
    line: u32,
    column: u32,
}

impl Point {
    // The GUI and file tabs use one-based lines. LSP uses zero-based UTF-16.
    fn position(self) -> Value {
        json!({"line":self.line - 1, "character":self.column - 1})
    }

    fn check(self, source: &str) -> Result<()> {
        let line = self
            .line
            .checked_sub(1)
            .and_then(|index| source.lines().nth(index as usize))
            .context("symbols.positionError")?;
        let offset = self
            .column
            .checked_sub(1)
            .context("symbols.positionError")?;
        let mut units = 0;
        for c in line.chars() {
            if units == offset {
                return Ok(());
            }
            units += c.len_utf16() as u32;
        }
        bail!("symbols.positionError")
    }
}

#[derive(PartialEq, Debug)]
struct Plan {
    root: PathBuf,
    checkout: PathBuf,
    path: String,
    revision: String,
    symbol: String,
    point: Option<Point>,
    tool: tools::Tool,
}

struct Preview {
    owner: [u8; 32],
    created: Instant,
    plan: Plan,
}

#[derive(Default)]
struct Registry {
    previews: HashMap<Uuid, Preview>,
    running: HashMap<Uuid, ([u8; 32], CancellationToken)>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

impl Registry {
    fn issue(&mut self, owner: [u8; 32], plan: Plan) -> Result<Uuid> {
        self.previews
            .retain(|_, p| p.owner != owner && p.created.elapsed() < Duration::from_secs(120));
        ensure!(self.previews.len() < 64, "symbols.busy");
        let token = Uuid::new_v4();
        self.previews.insert(
            token,
            Preview {
                owner,
                created: Instant::now(),
                plan,
            },
        );
        Ok(token)
    }

    fn start(&mut self, owner: [u8; 32], token: Uuid, cancel: CancellationToken) -> Result<Plan> {
        ensure!(self.running.len() < 3, "symbols.busy");
        ensure!(self.previews.get(&token).is_some_and(|p| p.owner == owner && p.created.elapsed() < Duration::from_secs(120)), EXPIRED);
        let preview = self.previews.remove(&token).context(EXPIRED)?;
        self.running.insert(token, (owner, cancel));
        Ok(preview.plan)
    }

    fn cancel(&mut self, owner: [u8; 32], token: Uuid) {
        if self.previews.get(&token).is_some_and(|p| p.owner == owner) {
            self.previews.remove(&token);
        }
        if let Some((caller, cancel)) = self.running.get(&token)
            && *caller == owner
        {
            cancel.cancel();
        }
    }
}

struct Running(Uuid);
impl Drop for Running {
    fn drop(&mut self) {
        registry().running.remove(&self.0);
    }
}

async fn handle(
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
    let owner: [u8; 32] = Sha256::digest(serde_json::to_vec(&(
        context.source_id(),
        context.session_id(),
        &agent["id"],
        &agent["workspaceId"],
        &agent["cwd"],
        &workspace["cwd"],
        project,
    ))?)
    .into();
    let token = || Uuid::parse_str(required(input, "token")?).context(EXPIRED);
    let action = required(input, "action")?;
    if action == "cancel" {
        registry().cancel(owner, token()?);
        return Ok(Value::Null);
    }
    let checkout = tokio::fs::canonicalize(required(workspace, "cwd")?)
        .await
        .context(CHANGED)?;
    let root = tokio::fs::canonicalize(required(agent, "cwd")?)
        .await
        .context(CHANGED)?;
    ensure!(root.starts_with(&checkout), CHANGED);
    let path = input["path"].as_str().unwrap_or("");
    ensure!(path.len() <= 384, INVALID);
    let path = path.to_owned();
    match action {
        "files" => {
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let (files, partial) = scan::inventory(&root, &path, 2400, &cancel)?;
                let mut choices = files
                    .into_iter()
                    .filter(|p| tools::Language::for_path(p).is_some());
                let paths: Vec<_> = choices.by_ref().take(64).collect();
                Ok(json!({"paths":paths,"partial":partial || choices.next().is_some()}))
            })
            .await?
        }
        "locate" => {
            let line = input["line"].as_u64().context(INVALID)?;
            let revision = required(input, "revision")?.to_owned();
            let origin = required(input, "origin")?.to_owned();
            let expected = required(input, "originRevision")?.to_owned();
            tokio::task::spawn_blocking(move || {
                if path != origin {
                    scan::locate(&root, &origin, 1, &expected).context(CHANGED)?;
                } else {
                    ensure!(revision == expected, CHANGED);
                }
                scan::locate(&root, &path, line, &revision).context(CHANGED)
            })
            .await?
        }
        "preview" => {
            let symbol = input["symbol"].as_str().unwrap_or("");
            ensure!(
                symbol.len() <= 192 && !symbol.chars().any(char::is_control),
                INVALID
            );
            let symbol = symbol.to_owned();
            let point: Option<Point> =
                serde_json::from_value(input["point"].clone()).context("symbols.positionError")?;
            let plan = tokio::task::spawn_blocking(move || {
                let language = tools::Language::for_path(&path).context("symbols.language")?;
                let mut remaining = usize::MAX;
                let (source, revision) =
                    scan::read(&root, &path, &mut remaining).context("symbols.source")?;
                if let Some(point) = point {
                    point.check(&source)?;
                }
                let tool = tools::Tool::resolve(language, &checkout)?;
                Ok::<_, anyhow::Error>(Plan {
                    root,
                    checkout,
                    path,
                    revision,
                    symbol,
                    point,
                    tool,
                })
            })
            .await??;
            if let Some(revision) = input.get("revision") {
                ensure!(*revision == plan.revision, CHANGED);
            }
            let mut reply = json!({"server":plan.tool.language.server(), "executable":plan.tool.entry(),
                "path":plan.path,"revision":plan.revision,"symbol":plan.symbol,"point":plan.point,"projectId":project});
            reply["token"] = json!(registry().issue(owner, plan)?);
            Ok(reply)
        }
        "query" => {
            ensure!(
                input["confirmed"] == true && input["trustedWorkspace"] == true,
                "symbols.consent"
            );
            let token = token()?;
            let plan = registry().start(owner, token, cancel.clone())?;
            let _guard = Running(token);
            ensure!(root == plan.root && checkout == plan.checkout, CHANGED);
            let stop = cancel.clone();
            let snapshot =
                tokio::task::spawn_blocking(move || project::Snapshot::prepare(plan, &stop))
                    .await??;
            ensure!(
                tokio::fs::canonicalize(required(agent, "cwd")?)
                    .await
                    .context(CHANGED)?
                    == root,
                CHANGED
            );
            desk::reauthorize(manager, context, agent, workspace).await?;
            ensure!(
                !cancel.is_cancelled() && context.allows("automation.manage"),
                CANCELLED
            );
            let mut report = query::run(&snapshot).await?;
            let stop = cancel.clone();
            tokio::task::spawn_blocking(move || snapshot.verify(&stop)).await??;
            ensure!(
                tokio::fs::canonicalize(required(agent, "cwd")?)
                    .await
                    .context(CHANGED)?
                    == root,
                CHANGED
            );
            desk::reauthorize(manager, context, agent, workspace).await?;
            report["projectId"] = json!(project);
            Ok(report)
        }
        _ => bail!(INVALID),
    }
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(serde_json::to_vec(input)?.len() <= 8192, INVALID);
    let app = manager.app()?;
    let cancel = context.cancellation().child_token();
    let _drop = cancel.clone().drop_guard();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!(CANCELLED),
        _ = app.cancel.cancelled() => bail!(CANCELLED),
        result = tokio::time::timeout(Duration::from_secs(46), handle(manager,context,agent,workspace,input,&cancel)) => result.context("symbols.timeout")?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_columns_reject_surrogate_interiors_and_out_of_range_points() {
        let s = "first\r\n𐐀value\n";
        assert!(Point { line: 2, column: 3 }.check(s).is_ok());
        for (line, column) in [(0, 1), (1, 0), (2, 2), (2, 8), (3, 1)] {
            assert!(Point { line, column }.check(s).is_err());
        }
    }
}
