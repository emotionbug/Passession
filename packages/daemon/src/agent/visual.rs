//! Read-only, owner-selected screenshot comparison. PNGs never enter the session
//! timeline; only the two previews and a heatmap go back to the requesting client.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod pixels;

use super::{AgentManager, desk, devices, required};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{path::Path, sync::Mutex, time::Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(PartialEq)]
enum Source {
    Project {
        path: String,
    },
    Device {
        revision: String,
        index: usize,
        sha256: String,
    },
}

impl Source {
    fn parse(value: &Value) -> Result<Self> {
        match value["type"].as_str() {
            Some("project") => {
                let path = required(value, "path")?;
                ensure!((1..=512).contains(&path.len()), "devices.invalidPath");
                Ok(Self::Project { path: path.into() })
            }
            Some("device") => {
                let revision = required(value, "revision")?;
                let index = value["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .context("visual.invalid")?;
                let sha256 = required(value, "sha256")?;
                ensure!(revision.len() <= 64 && sha256.len() == 64, "devices.stale");
                Ok(Self::Device {
                    revision: revision.into(),
                    index,
                    sha256: sha256.into(),
                })
            }
            _ => bail!("visual.invalid"),
        }
    }

    fn read(&self, root: &Path, screens: Option<&devices::Screens>) -> Result<Vec<u8>> {
        match self {
            Self::Project { path } => devices::read_png(root, path),
            Self::Device {
                revision,
                index,
                sha256,
            } => screens
                .context("devices.stale")?
                .read(revision, *index, sha256),
        }
    }
}

// A 24 MP comparison can require two large frame buffers (Adam7). Keep the
// reservation in the worker even if its caller disconnects during decompression.
static ACTIVE: Mutex<Option<(Value, CancellationToken)>> = Mutex::new(None);
struct Reservation;
impl Drop for Reservation {
    fn drop(&mut self) {
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn compare(_: [Vec<u8>; 2], _: u8, _: &CancellationToken) -> Result<Value> {
    bail!("visual.unsupported")
}
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use pixels::compare;

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let project = required(workspace, "projectId")?;
    ensure!(input["projectId"] == project, "visual.stale");
    let app = manager.app()?;
    let action = required(input, "action")?;
    if action == "list" {
        let mut result = devices::Screens::load(&app.home, project).await?.catalog();
        desk::reauthorize(manager, context, agent, workspace).await?;
        result["projectId"] = json!(project);
        return Ok(result);
    }
    let operation = Uuid::parse_str(required(input, "operation")?).context("visual.invalid")?;
    let key = json!([
        context.source_id(),
        context.session_id(),
        project,
        agent["id"],
        agent["workspaceId"],
        agent["cwd"],
        operation
    ]);
    if action == "cancel" {
        let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((owner, token)) = &*active
            && owner == &key
        {
            token.cancel();
        }
        return Ok(Value::Null);
    }
    ensure!(action == "compare", "visual.invalid");
    let tolerance = input["tolerance"]
        .as_u64()
        .and_then(|v| u8::try_from(v).ok())
        .context("visual.range")?;
    let before = Source::parse(&input["before"])?;
    let after = Source::parse(&input["after"])?;
    ensure!(before != after, "visual.same");
    let uses_device =
        matches!(before, Source::Device { .. }) || matches!(after, Source::Device { .. });
    let cancel = context.cancellation().child_token();
    let _drop = cancel.clone().drop_guard();
    let reservation = {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(active.is_none(), "visual.busy");
        *active = Some((key, cancel.clone()));
        Reservation
    };
    let worker_cancel = cancel.clone();
    let work = async {
        let cwd = required(agent, "cwd")?;
        let root = tokio::fs::canonicalize(cwd)
            .await
            .context("devices.invalidPath")?;
        let checkout = tokio::fs::canonicalize(required(workspace, "cwd")?)
            .await
            .context("devices.invalidPath")?;
        ensure!(root.starts_with(checkout), "devices.invalidPath");
        let screens = if uses_device {
            Some(devices::Screens::load(&app.home, project).await?)
        } else {
            None
        };
        let revision = screens.as_ref().map(|s| s.revision().to_owned());
        let source_root = root.clone();
        let mut result = tokio::task::spawn_blocking(move || {
            let _reservation = reservation;
            let a = before.read(&source_root, screens.as_ref())?;
            ensure!(!worker_cancel.is_cancelled(), "visual.cancelled");
            let b = after.read(&source_root, screens.as_ref())?;
            compare([a, b], tolerance, &worker_cancel)
        })
        .await
        .context("visual.invalid")??;
        if let Some(expected) = revision {
            let current = devices::Screens::load(&app.home, project).await?;
            ensure!(current.revision() == expected, "devices.stale");
        }
        desk::reauthorize(manager, context, agent, workspace).await?;
        ensure!(tokio::fs::canonicalize(cwd).await? == root, "visual.stale");
        result["projectId"] = json!(project);
        result["operation"] = json!(operation);
        Ok(result)
    };
    tokio::select! {
        _ = cancel.cancelled() => bail!("visual.cancelled"),
        _ = app.cancel.cancelled() => bail!("visual.cancelled"),
        result = tokio::time::timeout(Duration::from_secs(50), work) => result.context("visual.timeout")?,
    }
}
