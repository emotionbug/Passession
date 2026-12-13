//! Session tools resolve the target again on the host. The client-supplied cwd is
//! a precondition, never the authority for reading or writing a project.
use super::{AgentManager, required};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

pub(super) async fn handle(
    manager: &AgentManager,
    context: &RequestContext,
    message: &Value,
) -> Result<bool> {
    if message["type"] != "agent.desk.execute.request" {
        return Ok(false);
    }
    let mut payload = json!({
        "requestId": message["requestId"], "agentId": message["agentId"],
        "workspaceId": message["workspaceId"], "cwd": message["cwd"],
        "success": false, "data": null, "error": null
    });
    match execute(manager, context, message).await {
        Ok(data) => {
            payload["success"] = Value::Bool(true);
            payload["data"] = data;
        }
        Err(error) => payload["error"] = Value::String(error.to_string()),
    }
    let mut reply = json!({"type":"agent.desk.execute.response"});
    reply["payload"] = payload;
    context.send(reply).await?;
    Ok(true)
}

fn check_target(request: &Value, agent: &Value) -> Result<()> {
    ensure!(
        agent["archivedAt"].is_null()
            && agent["internal"] != true
            && agent["id"] == request["agentId"]
            && agent["workspaceId"] == request["workspaceId"]
            && agent["cwd"] == request["cwd"],
        "Session moved or was archived; reopen session tools"
    );
    Ok(())
}

/// A session can be rooted in a subdirectory. For nested paths, resolve both
/// sides on the host rather than trusting a string prefix or a symlink.
pub(super) async fn in_directory(workspace: &Value, cwd: &str) -> bool {
    let Some(root) = workspace["cwd"].as_str() else {
        return false;
    };
    if root.is_empty() || cwd.is_empty() {
        return false;
    }
    if root == cwd {
        return true;
    }
    let Ok((root, path)) =
        tokio::try_join!(tokio::fs::canonicalize(root), tokio::fs::canonicalize(cwd))
    else {
        return false;
    };
    path.starts_with(root)
}

// Host and device preflight can take several round trips. Revalidate the
// original destination and owner immediately before committing side effects.
pub(super) async fn reauthorize(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
) -> Result<()> {
    let target =
        json!({"agentId":agent["id"], "workspaceId":agent["workspaceId"], "cwd":agent["cwd"]});
    let (_, current) = resolve(manager, context, &target).await?;
    ensure!(
        current["cwd"] == workspace["cwd"] && current["projectId"] == workspace["projectId"],
        "Session or directory changed"
    );
    ensure!(
        owner(context) && context.allows("workspace.write") && context.allows("daemon.manage"),
        "Session tool not permitted"
    );
    Ok(())
}

fn owner(context: &RequestContext) -> bool {
    context.is_live()
        && !context.is_host_channel()
        && !context.is_routed()
        && context.principal()["kind"] == "owner"
        && context.allows("workspace.read")
}

async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    request: &Value,
) -> Result<Value> {
    let area = required(request, "area")?;
    let input = &request["input"];
    // Read access at the transport only admits this envelope. Do not expose
    // project configuration or automation to a routed peer or a scoped grant.
    ensure!(
        owner(context),
        "Session tools require a direct owner connection"
    );
    let extra: &[&str] = match area {
        "inspector" | "attribution" | "routing" | "library" | "impact" => &[],
        "constellation" if input["action"] == "get" => &[],
        "artifacts" | "field" | "constellation" | "changes" => &["workspace.write"],
        "signals" => &["automation.manage"],
        "missions" | "decisions" | "upkeep" => &["workspace.write", "automation.manage"],
        "verification" | "workhome" | "simulation" | "recovery" | "expansion" | "proof"
        | "symbols" | "selection" | "regression" | "visual" => {
            &["workspace.write", "automation.manage", "daemon.manage"]
        }
        "checks" => &["workspace.write", "daemon.manage"],
        "models" => &["daemon.read", "workspace.write", "automation.manage"],
        "memory" | "profiles" | "releases" | "devices" | "knowledge" | "rules" => {
            &["workspace.write", "daemon.manage"]
        }
        _ => bail!("Unknown session tool"),
    };
    ensure!(
        extra.iter().all(|p| context.allows(p)),
        "Session tool not permitted"
    );
    let (agent, workspace) = resolve(manager, context, request).await?;
    match area {
        "inspector" => super::inspector::execute(manager, context, &agent, &workspace, input).await,
        "profiles" => super::profiles::execute(manager, context, &agent, &workspace, input).await,
        "missions" => super::missions::execute(manager, context, &agent, &workspace, input).await,
        "expansion" => {
            super::missions::expansion::execute(manager, context, &agent, &workspace, input).await
        }
        "simulation" => {
            super::missions::simulation::execute(manager, context, &agent, &workspace, input).await
        }
        "recovery" => {
            super::missions::recovery::execute(manager, context, &agent, &workspace, input).await
        }
        "proof" => super::proof::execute(manager, context, &agent, &workspace, input).await,
        "symbols" => super::symbols::execute(manager, context, &agent, &workspace, input).await,
        "selection" => super::selection::execute(manager, context, &agent, &workspace, input).await,
        "regression" => {
            super::regression::execute(manager, context, &agent, &workspace, input).await
        }
        "visual" => super::visual::execute(manager, context, &agent, &workspace, input).await,
        "workhome" => super::workhome::execute(manager, context, &agent, &workspace, input).await,
        "memory" => super::memory::execute(manager, context, &agent, &workspace, input).await,
        "routing" => super::routing::execute(manager, context, &agent, &workspace, input).await,
        "releases" => super::releases::execute(manager, context, &agent, &workspace, input).await,
        "attribution" => {
            super::attribution::execute(manager, context, &agent, &workspace, input).await
        }
        "artifacts" => super::artifacts::execute(manager, context, &agent, &workspace, input).await,
        "decisions" => super::decisions::execute(manager, context, &agent, &workspace, input).await,
        "signals" => super::signals::execute(manager, context, &agent, &workspace, input).await,
        "library" => super::library::execute(manager, context, &agent, &workspace, input).await,
        "rules" => super::rules::execute(manager, context, &agent, &workspace, input).await,
        "models" => super::models::execute(manager, context, &agent, &workspace, input).await,
        "constellation" => {
            super::constellation::execute(manager, context, &agent, &workspace, input).await
        }
        "knowledge" => super::knowledge::execute(manager, context, &agent, &workspace, input).await,
        "upkeep" => super::upkeep::execute(manager, context, &agent, &workspace, input).await,
        "checks" => super::checks::execute(manager, context, &agent, &workspace, input).await,
        "verification" => {
            super::verification::execute(manager, context, &agent, &workspace, input).await
        }
        "impact" => super::impact::execute(manager, context, &agent, &workspace, input).await,
        "changes" => super::changes::execute(manager, context, &agent, &workspace, input).await,
        "field" => super::field::execute(manager, context, &agent, &workspace, input).await,
        "devices" => super::devices::execute(manager, context, &agent, &workspace, input).await,
        _ => unreachable!(),
    }
}

pub(super) async fn resolve(
    manager: &AgentManager,
    context: &RequestContext,
    request: &Value,
) -> Result<(Value, Value)> {
    let id = required(request, "agentId")?;
    manager.authorize(context.principal(), id).await?;
    let agent = manager
        .agent_snapshot(id)
        .await?
        .context("Session no longer exists")?;
    check_target(request, &agent)?;
    let app = manager.app()?;
    let workspace = app
        .projects
        .workspace(required(&agent, "workspaceId")?)
        .await?
        .filter(|w| w["archivedAt"].is_null())
        .context("Session directory no longer exists")?;
    let project_id = required(&workspace, "projectId")?;
    ensure!(
        in_directory(&workspace, required(&agent, "cwd")?).await,
        "Session is outside the selected project directory"
    );
    ensure!(
        app.projects
            .project(project_id)
            .await?
            .is_some_and(|p| p["archivedAt"].is_null()),
        "Session project no longer exists"
    );
    Ok((agent, workspace))
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::wire::{Direction, validate_session};

    #[tokio::test]
    async fn moved_directory_cannot_reuse_a_session_or_redirect_a_nested_tool() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let other = temp.path().join("repo-copy");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir(&other).unwrap();
        let workspace = json!({"cwd":root});
        assert!(in_directory(&workspace, root.join("src").to_str().unwrap()).await);
        assert!(!in_directory(&workspace, other.to_str().unwrap()).await);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(other, root.join("link")).unwrap();
            assert!(!in_directory(&workspace, root.join("link").to_str().unwrap()).await);
        }
    }

    #[test]
    fn desk_rejects_a_reassigned_directory_and_a_reused_path() {
        let mut request = json!({"type":"agent.desk.execute.request","requestId":"r",
            "agentId":"one","workspaceId":"w","cwd":"/repo","area":"missions",
            "input":{"action":"start"}});
        let mut agent = json!({"id":"one","workspaceId":"w","cwd":"/repo"});
        validate_session(&request, Direction::Inbound).unwrap();
        check_target(&request, &agent).unwrap();
        for (key, change) in [
            ("id", json!("two")),
            ("internal", json!(true)),
            ("archivedAt", json!("now")),
            ("workspaceId", json!("w2")),
            ("cwd", json!("/other")),
        ] {
            let old = std::mem::replace(&mut agent[key], change);
            assert!(check_target(&request, &agent).is_err());
            agent[key] = old;
        }
        request["input"] = json!({"action":123});
        assert!(validate_session(&request, Direction::Inbound).is_err());
    }
}
