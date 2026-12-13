//! Static test impact over the session's part of a Git checkout. Selection is
//! advisory: only the test explorer can issue and consume a command approval.
mod checkout;
mod graph;
mod imports;
#[cfg(test)]
mod tests;

use super::{
    AgentManager,
    checks::{self, Filter, Focus, Target},
    required,
};
use crate::transport::RequestContext;
use anyhow::{Result, ensure};
pub(super) use checkout::{Checkout, checkout};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use tokio_util::sync::CancellationToken;

#[derive(Serialize)]
pub(super) struct Plan {
    #[serde(skip)]
    pub revision: String,
    pub selected: Vec<Choice>,
    pub partial: bool,
    changed: usize,
    candidates: usize,
    gaps: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct Choice {
    #[serde(skip)]
    pub test: Focus,
    command: String,
    reasons: Vec<Reason>,
}

#[derive(Serialize)]
struct Reason {
    chain: Vec<String>,
    inferred: bool,
}

pub(super) async fn analyze(
    root: &Path,
    cancel: CancellationToken,
    python: bool,
    scripts: Vec<String>,
    limit: usize,
) -> Result<Plan> {
    let tree = checkout::capture(root, &cancel, true).await?;
    tokio::task::spawn_blocking(move || graph::select(tree, python, &scripts, limit, &cancel))
        .await?
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(
        matches!(required(input, "action")?, "scan" | "preview" | "confirm"),
        "Unknown test action"
    );
    ensure!(
        context.allows("automation.manage"),
        "Session tool not permitted"
    );
    checks::perform(manager, context, agent, workspace, input, true).await
}
