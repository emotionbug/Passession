//! Host-owned project team configuration and explicit managed assignments.
use super::{AgentManager, is_busy, missions, profiles, required, routing, rules, storage, text};
use crate::{providers::api::ProviderSpec, transport::RequestContext};
use anyhow::{Context, Result, ensure};
use psess_protocol::agent_team::{MAX_DOCUMENT_BYTES, Role, Team};
use psess_protocol::providers::valid_omp_effort;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write as _,
    fs,
    io::{BufReader, Read},
    path::{Path, PathBuf},
};

pub const GET: &str = "agent.team.get_config.request";
pub const SAVE: &str = "agent.team.save_config.request";
pub const ASSIGN: &str = "agent.team.assign_role.request";
// Carried inside the launch context, stripped before starting the provider process.
pub const PROJECT_CONTEXT: &str = "PSESS_INTERNAL_OMP_TEAM_PROJECT";
pub(super) const PROJECT_LABEL: &str = "passession.team-project";

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Saved {
    team: Team,
    native_enabled: bool,
    revision: String,
}

pub(super) fn project_key(project: &str) -> String {
    hex::encode(Sha256::digest(project.as_bytes()))
}

fn path(home: &Path, project: &str) -> PathBuf {
    home.join("agent-teams")
        .join(format!("{}.json", project_key(project)))
}

fn read(home: &Path, project: &str) -> Result<Saved> {
    let file = match fs::File::open(path(home, project)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.len() <= MAX_DOCUMENT_BYTES as u64,
        "Saved agent team is too large"
    );
    let input = BufReader::new(file).take(MAX_DOCUMENT_BYTES as u64 + 1);
    let saved: Saved = serde_json::from_reader(input).context("Saved agent team is unreadable")?;
    saved.team.validate()?;
    Ok(saved)
}

/// The editor's initial team is a draft, not an implicit cap on project work.
pub(super) async fn max_concurrent(home: &Path, project: &str) -> Result<u8> {
    let home = home.to_owned();
    let project = project.to_owned();
    let saved = tokio::task::spawn_blocking(move || read(&home, &project)).await??;
    Ok(if saved.revision.is_empty() {
        0
    } else {
        saved.team.max_concurrent
    })
}

pub(super) fn native_supported(spec: &ProviderSpec) -> bool {
    spec.family == "omp"
        && !spec.command.iter().skip(1).any(|arg| {
            let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
            matches!(
                flag,
                "--trusted-extension" | "--no-extensions" | "--no-ui" | "--no-tools" | "--"
            )
        })
}

pub(crate) fn role_name(project: &str, role: Role) -> String {
    format!("passession-{}-{}", &project_key(project)[..12], role.id())
}

fn native_team(team: &Team) -> Result<()> {
    for role in Role::ALL {
        let model = &team.role(role).model;
        ensure!(
            model.is_empty()
                || model.strip_prefix('@').is_some_and(|role| !role.is_empty())
                || model
                    .split_once('/')
                    .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty()),
            "OMP requires provider/model or @role for the {} model",
            role.id()
        );
    }
    Ok(())
}

fn matches_proposal(saved: &Team, submitted: &Team, report: &Value) -> bool {
    if saved.max_concurrent != submitted.max_concurrent {
        return false;
    }
    Role::ALL.into_iter().all(|role| {
        let before = saved.role(role);
        let after = submitted.role(role);
        let Some(id) = text(&report["routes"][role.id()], "model") else {
            return before == after;
        };
        let Some(target) = report["catalog"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id))
        else {
            return false;
        };
        let effort = before.effort.selection().filter(|&effort| {
            target["efforts"]
                .as_array()
                .is_some_and(|options| options.iter().any(|option| option == effort))
        });
        after.model == id
            && after.effort.selection() == effort
            && after.instructions == before.instructions
    })
}

// COMPAT(teamEfforts): added in v0.13.74, remove after 2027-06-16 once clients accept provider IDs.
// Older editors decode a closed enum. Never show them a different, editable team.
fn readable_by_client(team: &Team, message: &Value) -> bool {
    message["providerEfforts"] == true
        || Role::ALL.into_iter().all(|role| {
            matches!(
                team.role(role).effort.selection(),
                None | Some("low" | "medium" | "high" | "xhigh")
            )
        })
}

fn status(
    saved: Saved,
    project: &Value,
    project_id: &str,
    provider: &str,
    native_supported: bool,
) -> Value {
    let roles = Role::ALL.map(|role| (role.id(), json!(role_name(project_id, role))));
    let names: serde_json::Map<String, Value> =
        roles.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    json!({"team": saved.team, "revision": saved.revision, "projectId": project_id, "nativeEnabled": saved.native_enabled,
        "nativeSupported": native_supported, "nativeNames": names, "provider": provider,
        "project": project["rootPath"]})
}

pub(super) async fn handle(
    manager: &AgentManager,
    context: &RequestContext,
    message: &Value,
) -> Result<bool> {
    let kind = text(message, "type").unwrap_or_default();
    let reply = match kind {
        GET => "agent.team.get_config.response",
        SAVE => "agent.team.save_config.response",
        ASSIGN => "agent.team.assign_role.response",
        _ => return Ok(false),
    };
    let permission = if kind == GET {
        "workspace.read"
    } else {
        "workspace.write"
    };
    ensure!(
        context.allows(permission),
        "Team operation is not permitted"
    );
    let result = operate(manager, context, message, kind).await;
    let mut payload = match result {
        Ok(mut payload) => {
            payload["success"] = json!(true);
            payload["error"] = Value::Null;
            payload
        }
        Err(error) => json!({"success": false, "error": error.to_string()}),
    };
    payload["requestId"] = message["requestId"].clone();
    context
        .send(json!({"type": reply, "payload": payload}))
        .await?;
    Ok(true)
}

async fn operate(
    manager: &AgentManager,
    context: &RequestContext,
    message: &Value,
    kind: &str,
) -> Result<Value> {
    let actor = context.principal();
    let app = manager.app()?;
    let parent_id = required(message, "agentId")?;
    manager.authorize(actor, parent_id).await?;
    let agent = manager
        .agent_snapshot(parent_id)
        .await?
        .context("Session no longer exists")?;
    ensure!(
        agent["archivedAt"].is_null(),
        "The parent session is archived"
    );
    let workspace_id = required(&agent, "workspaceId")?;
    let workspace = app
        .projects
        .workspace(workspace_id)
        .await?
        .filter(|workspace| workspace["archivedAt"].is_null())
        .context("Session directory no longer exists")?;
    let project_id = required(&workspace, "projectId")?;
    let project = app
        .projects
        .project(project_id)
        .await?
        .context("Project no longer exists")?;
    ensure!(project["archivedAt"].is_null(), "The project is archived");
    let provider = required(&agent, "provider")?;
    let entry = app.providers.entry(provider)?;
    let native_supported = entry.enabled && native_supported(&entry.spec);
    let _gate = if kind == GET {
        None
    } else {
        Some(manager.team_locks.lock(project_id).await)
    };
    let (home, key) = (app.home.clone(), project_id.to_owned());
    let mut saved = tokio::task::spawn_blocking(move || read(&home, &key)).await??;
    if kind == GET {
        ensure!(
            readable_by_client(&saved.team, message),
            "Update the client to read this team's provider-specific effort IDs."
        );
        return Ok(status(
            saved,
            &project,
            project_id,
            provider,
            native_supported,
        ));
    }
    ensure!(
        text(message, "projectId") == Some(project_id)
            && text(message, "provider") == Some(provider)
            && text(message, "revision") == Some(saved.revision.as_str()),
        "Team, project or provider changed on the host; reopen the editor before applying changes"
    );
    if kind == SAVE {
        let team: Team = serde_json::from_value(message["team"].clone())?;
        team.validate()?;
        let active = message["nativeEnabled"]
            .as_bool()
            .context("Native activation status is required")?;
        if active {
            ensure!(
                native_supported,
                "Use an OMP session with extension support to update the enabled native team"
            );
            app.projects.assert_automation_allowed(workspace_id).await?;
            native_team(&team)?;
        }
        if let Some(proposal) = message.get("routingProposal") {
            ensure!(
                !context.is_host_channel()
                    && !context.is_routed()
                    && actor["kind"] == "owner"
                    && context.allows("workspace.read"),
                "Applying routing requires a direct owner connection"
            );
            // Keep the project lock through the policy re-read and the team
            // write. A new suggestion must never replace the one reviewed.
            let current = routing::execute(
                manager,
                context,
                &agent,
                &workspace,
                &json!({"action":"load"}),
            )
            .await?;
            ensure!(
                current["proposal"] == *proposal
                    && active == saved.native_enabled
                    && matches_proposal(&saved.team, &team, &current),
                "Routing changed. Refresh the team and review the new proposal."
            );
        }
        if active
            && Role::ALL.into_iter().any(|role| {
                let id = &team.role(role).model;
                !id.is_empty() && !id.starts_with('@')
            })
        {
            let catalog = app
                .providers
                .catalog(provider, Some(Path::new(required(&agent, "cwd")?)), true)
                .await?;
            for role in Role::ALL {
                let assignment = team.role(role);
                if !assignment.model.is_empty() && !assignment.model.starts_with('@') {
                    let model = select_model(&catalog, &assignment.model, None)?;
                    validate_effort(model, assignment.effort.selection())?;
                }
            }
        }
        ensure!(
            context.is_live()
                && context.allows("workspace.write")
                && std::sync::Arc::ptr_eq(&entry, &app.providers.entry(provider)?)
                && manager
                    .agent_snapshot(parent_id)
                    .await?
                    .is_some_and(|current| {
                        current["archivedAt"].is_null()
                            && current["provider"] == provider
                            && current["workspaceId"] == workspace_id
                            && current["cwd"] == agent["cwd"]
                    })
                && app
                    .projects
                    .workspace(workspace_id)
                    .await?
                    .is_some_and(|current| {
                        current["archivedAt"].is_null()
                            && current["projectId"] == project_id
                            && current["cwd"] == workspace["cwd"]
                    }),
            "Team save canceled or destination changed"
        );
        saved = Saved {
            team,
            native_enabled: active,
            revision: uuid::Uuid::new_v4().to_string(),
        };
        storage::atomic_json(&path(&app.home, project_id), &serde_json::to_value(&saved)?).await?;
        return Ok(status(
            saved,
            &project,
            project_id,
            provider,
            native_supported,
        ));
    }
    ensure!(
        !saved.revision.is_empty(),
        "Save the team before starting an assignment"
    );
    app.projects.assert_automation_allowed(workspace_id).await?;
    ensure!(
        message["cwd"] == agent["cwd"]
            && super::desk::in_directory(&workspace, required(&agent, "cwd")?).await,
        "Session directory changed or is outside the workspace"
    );
    let role: Role = serde_json::from_value(message["role"].clone())?;
    let task = required(message, "task")?.trim();
    ensure!(
        !task.is_empty() && task.len() <= 16 * 1024,
        "Assignment must be between 1 and 16384 bytes"
    );
    let delegation = manager.notifications.delegation_id(parent_id).await;
    let assignment = saved.team.role(role);
    let title = required(message, "title")?;
    ensure!(
        !title.trim().is_empty() && title.len() <= 256 && !title.chars().any(char::is_control),
        "Invalid assignment title"
    );
    ensure!(entry.enabled, "The assignment provider is disabled");
    let family = entry.spec.family.as_str();
    let catalog = app
        .providers
        .catalog(provider, Some(Path::new(required(&agent, "cwd")?)), true)
        .await?;
    let model = select_model(&catalog, &assignment.model, parent_model(&agent, family))?;
    let selected = required(model, "id")?;
    ensure!(
        message.get("expectedModel").is_none_or(|id| id == selected),
        "The assignment model changed. Review it again before starting."
    );
    if family == "omp" {
        ensure!(
            selected
                .split_once('/')
                .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty()),
            "Choose an OMP catalog model with a provider/model ID"
        );
    }
    let config = assignment_config(
        provider,
        required(&agent, "cwd")?,
        title,
        model,
        assignment.effort.selection(),
    )?;
    let mut files: Vec<String> = message
        .get("files")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    ensure!(
        files.is_empty() || (native_supported && role == Role::Implement),
        "File assignments require an OMP implementation worker with extension support"
    );
    let mut limit = saved.team.max_concurrent;
    if native_supported && let Some(profile) = profiles::active(&app.home, project_id).await? {
        if profile.concurrency != 0 {
            limit = limit.min(profile.concurrency);
        }
        if role == Role::Implement {
            ensure!(
                profile.role != profiles::Mode::Review,
                "Disable Review before assigning implementation work"
            );
            if files.is_empty() {
                files = profile.files;
            } else {
                ensure!(
                    profile.files.is_empty()
                        || files.iter().all(|file| profile.files.contains(file)),
                    "Choose files within the active OMP profile"
                );
            }
        }
    }
    let cwd = required(&agent, "cwd")?;
    if !files.is_empty() {
        missions::check_omp_scope(&app.home, project_id, cwd, &files).await?;
    }
    let parallel = rules::load(&app.home, project_id).await?.max_parallel;
    if parallel != 0 {
        limit = limit.min(parallel);
    }
    routing::check_assignment(manager, context, &agent, family, selected).await?;
    check_capacity(manager, project_id, workspace_id, cwd, role, &files, limit).await?;
    let agent_id = required(message, "assignmentId")?
        .parse::<uuid::Uuid>()?
        .to_string();
    ensure!(
        manager.agent_snapshot(&agent_id).await?.is_none(),
        "Assignment already has a linked session"
    );
    ensure!(
        context.is_live()
            && context.allows("workspace.write")
            && std::sync::Arc::ptr_eq(&entry, &app.providers.entry(provider)?)
            && manager
                .agent_snapshot(parent_id)
                .await?
                .is_some_and(|current| {
                    current["archivedAt"].is_null()
                        && current["workspaceId"] == workspace_id
                        && current["cwd"] == agent["cwd"]
                        && current["provider"] == provider
                        && (!assignment.model.is_empty()
                            || model["isDefault"] == true
                            || parent_model(&current, family) == parent_model(&agent, family))
                }),
        "Assignment canceled or session changed. Review the assignment before starting."
    );
    if native_supported {
        profiles::Worker { role, files }
            .save(&app.home, project_id, &agent_id)
            .await?;
    }
    let result = manager.create(actor, json!({
        "kind": "mcp", "agentId": agent_id, "promptFailure": "return-error", "delegationId":delegation,
        "workspaceId": workspace_id, "cwd": agent["cwd"], "provider":provider, "config": config,
        "labels": { (PROJECT_LABEL): project_id, "passession.team-role": role.id(),
            "paseo.parent-agent-id": parent_id },
        "initialPrompt": format!("{}\n\n{}\n\nAssignment:\n{task}", role.brief(), assignment.instructions),
    })).await;
    if native_supported && result.is_err() {
        profiles::Worker::discard_failed(manager, project_id, &agent_id).await?;
    }
    let result = result?;
    let created = &result["liveSnapshot"];
    Ok(
        json!({"agentId": created["id"], "initialPromptStarted": result["initialPromptStarted"],
        "assignmentError": result["initialPromptError"], "selectedModel": model["id"], "selectedEffort": assignment.effort.selection(),
        "reportedModel": created["runtimeInfo"]["model"].as_str(),
        "reportedEffort": created["runtimeInfo"]["thinkingOptionId"].as_str()}),
    )
}

pub(super) fn overlaps(files: &[String], owner: &profiles::Worker) -> bool {
    overlaps_at("", files, "", owner)
}

pub(super) fn overlaps_at(
    cwd: &str,
    files: &[String],
    owner_cwd: &str,
    owner: &profiles::Worker,
) -> bool {
    if owner.role != Role::Implement {
        return false;
    }
    // A worker without a reservation can edit anything below its cwd. If
    // neither worker reserved files, only the team's concurrency cap applies.
    match (files, owner.files.as_slice()) {
        ([], []) => false,
        ([], held) => held
            .iter()
            .any(|h| missions::overlap((cwd, ""), (owner_cwd, h))),
        (files, []) => files
            .iter()
            .any(|f| missions::overlap((cwd, f), (owner_cwd, ""))),
        (files, held) => held.iter().any(|h| {
            files
                .iter()
                .any(|f| missions::overlap((cwd, f), (owner_cwd, h)))
        }),
    }
}

// Only resident cells can own work. A directory listing can substitute
// an idle persisted row while a worker is committing its busy transition.
pub(super) async fn busy_workers(
    manager: &AgentManager,
    project: &str,
) -> Result<Vec<(String, String)>> {
    let cells: Vec<_> = manager.agents.read().await.values().cloned().collect();
    let mut workers = Vec::new();
    for cell in cells {
        let data = cell.data.lock().await;
        let agent = &data.snapshot;
        if agent["labels"][PROJECT_LABEL] == project
            && agent["archivedAt"].is_null()
            && is_busy(agent)
        {
            workers.push((
                required(agent, "id")?.to_owned(),
                required(agent, "cwd")?.to_owned(),
            ));
        }
    }
    Ok(workers)
}

// Non-native providers can also run a linked implementation. They have no
// immutable OMP policy, so they cannot promise to stay off any reserved file.
pub(super) async fn worker_scope(
    manager: &AgentManager,
    project: &str,
    id: &str,
) -> Result<Option<profiles::Worker>> {
    if let Some(worker) = profiles::Worker::load(&manager.app()?.home, project, id).await? {
        return Ok(Some(worker));
    }
    let Some(cell) = manager.agents.read().await.get(id).cloned() else {
        return Ok(None);
    };
    let data = cell.data.lock().await;
    let labels = &data.snapshot["labels"];
    Ok(
        (labels[PROJECT_LABEL] == project
            && labels["passession.team-role"] == Role::Implement.id())
        .then(|| profiles::Worker {
            role: Role::Implement,
            files: Vec::new(),
        }),
    )
}

// Called under the project team lock by both linked and mission launches.
pub(super) async fn check_capacity(
    manager: &AgentManager,
    project_id: &str,
    workspace_id: &str,
    cwd: &str,
    role: Role,
    files: &[String],
    limit: u8,
) -> Result<()> {
    let app = manager.app()?;
    let workspace = app
        .projects
        .workspace(workspace_id)
        .await?
        .context("Workspace removed")?;
    ensure!(
        workspace["projectId"] == project_id
            && workspace["archivedAt"].is_null()
            && super::desk::in_directory(&workspace, cwd).await,
        "Workspace changed"
    );
    let workers = busy_workers(manager, project_id).await?;
    ensure!(
        workers.len() < usize::from(limit),
        "The project's managed team is at its concurrency limit"
    );
    if role == Role::Implement {
        for (id, root) in workers {
            if let Some(owner) = worker_scope(manager, project_id, &id).await? {
                let conflict = if root == cwd {
                    overlaps(files, &owner)
                } else {
                    overlaps_at(cwd, files, &root, &owner)
                };
                ensure!(!conflict, "A busy worker already owns one of these files");
            }
        }
    }
    Ok(())
}

pub(super) fn parent_model<'a>(agent: &'a Value, family: &str) -> Option<&'a str> {
    // Unlike Codex and Claude, OMP does not mark a default in get_available_models.
    if family == "omp" {
        text(&agent["runtimeInfo"], "model").filter(|model| !model.is_empty())
    } else {
        None
    }
}

pub(super) fn select_model<'a>(
    catalog: &'a Value,
    requested: &str,
    parent: Option<&str>,
) -> Result<&'a Value> {
    ensure!(
        catalog["status"] == "ready" && catalog["enabled"] != false,
        "Provider catalog is unavailable"
    );
    let rows = catalog["models"].as_array().context("Missing catalog")?;
    let exact = |id: &str| rows.iter().find(|row| row["id"] == id);
    // Resolve identity before availability: a disabled default, stale parent or
    // missing explicit selection is not permission to run a different model.
    let model = if !requested.is_empty() {
        exact(requested)
    } else if let Some(default) = rows.iter().find(|row| row["isDefault"] == true) {
        Some(default)
    } else if let Some(parent) = parent {
        exact(parent)
    } else if let [only] = rows.as_slice() {
        Some(only)
    } else {
        None
    }
    .context("Choose an available model ID from this provider's catalog")?;
    ensure!(
        model["isSelectable"] != false
            && text(model, "id").is_some_and(|id| id != "default" && routing::valid_model(id)),
        "The selected model is unavailable. Choose another catalog model."
    );
    Ok(model)
}

pub(super) fn model_efforts(model: &Value) -> impl Iterator<Item = &str> {
    model["thinkingOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| text(option, "id"))
        .filter(|id| valid_omp_effort(id))
}

pub(super) fn validate_effort(model: &Value, effort: Option<&str>) -> Result<()> {
    if let Some(effort) = effort {
        ensure!(
            model_efforts(model).any(|id| id == effort),
            "The selected effort is not supported by this model; choose a supported effort or Provider default"
        );
    }
    Ok(())
}

fn assignment_config(
    provider: &str,
    cwd: &str,
    title: &str,
    model: &Value,
    effort: Option<&str>,
) -> Result<Value> {
    validate_effort(model, effort)?;
    let mut config =
        json!({"provider": provider, "cwd": cwd, "title": title, "model": required(model, "id")?});
    if let Some(effort) = effort {
        config["thinkingOptionId"] = json!(effort);
    }
    Ok(config)
}

/// Prepare an OMP extension package containing only declarative worker agents.
/// No checkout, user config, or account file is written.
/// Returns the optional team instruction block; the caller keeps the package alive with Assets.
pub(crate) fn prepare_omp(
    spec: &ProviderSpec,
    home: &Path,
    project: &str,
    assets: &Path,
    argv: &mut Vec<String>,
    concurrency: u8,
    roles: &[Role],
) -> Result<Option<String>> {
    if !native_supported(spec) {
        return Ok(None);
    }
    let saved = read(home, project)?;
    if !saved.native_enabled {
        return Ok(None);
    }
    native_team(&saved.team)?;
    let package = assets.join(format!("team-{}", uuid::Uuid::new_v4().simple()));
    let agents = package.join("agents");
    fs::create_dir_all(&agents)?;
    let overlay = package.join("team.yml");
    let limit = if concurrency == 0 {
        saved.team.max_concurrent
    } else {
        saved.team.max_concurrent.min(concurrency)
    };
    fs::write(&overlay, format!("task:\n  maxConcurrency: {limit}\n"))?;
    let mut prompt = String::from(
        "This project has a user-configured Passession team. When delegating to this team, call the native task tool using the listed `agent` names. Do not override their model or effort. Never claim the worker ran on a selected target without the runtime result.\n",
    );
    for &role in roles {
        let name = role_name(project, role);
        let assignment = saved.team.role(role);
        fs::write(
            agents.join(format!("{name}.md")),
            role_markdown(&name, role, assignment)?,
        )?;
        writeln!(&mut prompt, "- `{name}`: {}", role.brief())?;
    }
    argv.extend([
        "--config".into(),
        overlay
            .to_str()
            .context("Invalid OMP team overlay path")?
            .into(),
    ]);
    argv.extend([
        "--extension".into(),
        package
            .to_str()
            .context("Invalid OMP team package path")?
            .into(),
    ]);
    Ok(Some(prompt))
}

fn role_markdown(
    name: &str,
    role: Role,
    assignment: &psess_protocol::agent_team::Assignment,
) -> Result<String> {
    let description = serde_json::to_string(role.brief())?;
    let mut body = format!("---\nname: {name}\ndescription: {description}\n");
    if matches!(role, Role::Review | Role::Explore) {
        body.push_str("tools: [read, grep, glob]\nmcp: []\n");
    }
    if !assignment.model.is_empty() {
        writeln!(
            &mut body,
            "model: {}",
            serde_json::to_string(&assignment.model)?
        )?;
    }
    if let Some(effort) = assignment.effort.selection() {
        writeln!(
            &mut body,
            "thinking-level: {}",
            serde_json::to_string(effort)?
        )?;
    }
    write!(
        &mut body,
        "---\n\n{}\n\n{}\n",
        role.brief(),
        assignment.instructions
    )?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use psess_protocol::agent_team::{Assignment, Effort};

    #[tokio::test]
    async fn native_package_uses_only_the_selected_project_and_preserves_the_command() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let mut spec = ProviderSpec {
            id: "custom".into(),
            family: "omp".into(),
            command: vec!["omp".into()],
            env: Default::default(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: Vec::new(),
        };
        let mut saved = Saved {
            native_enabled: true,
            revision: "first".into(),
            ..Saved::default()
        };
        saved.team.explore.model = "provider/reader".into();
        saved.team.explore.effort = Effort("off".into());
        saved.team.max_concurrent = 3;
        storage::atomic_json(
            &path(temp.path(), "selected"),
            &serde_json::to_value(saved)?,
        )
        .await?;
        assert_eq!(max_concurrent(temp.path(), "selected").await?, 3);
        assert_eq!(max_concurrent(temp.path(), "other").await?, 0);
        let mut argv = vec!["--config".into(), "original.yml".into()];
        let prepare = |spec: &ProviderSpec, project: &str, args: &mut Vec<String>| {
            prepare_omp(spec, temp.path(), project, temp.path(), args, 0, &Role::ALL)
        };
        assert_eq!(prepare(&spec, "other", &mut argv)?, None);
        spec.command.push("--trusted-extension".into());
        assert_eq!(prepare(&spec, "selected", &mut argv)?, None);
        spec.command.pop();
        let prompt = prepare(&spec, "selected", &mut argv)?.unwrap();
        let name = role_name("selected", Role::Explore);
        assert!(prompt.contains(&name));
        assert_eq!(argv[1], "original.yml");
        assert_eq!(
            fs::read_to_string(&argv[3])?,
            "task:\n  maxConcurrency: 3\n"
        );
        let file = Path::new(&argv[5])
            .join("agents")
            .join(format!("{name}.md"));
        let definition = fs::read_to_string(file)?;
        assert!(definition.contains("model: \"provider/reader\""));
        assert!(definition.contains("thinking-level: \"off\""));
        let mut scoped = Vec::new();
        let prompt = prepare_omp(
            &spec,
            temp.path(),
            "selected",
            temp.path(),
            &mut scoped,
            2,
            &[Role::Explore, Role::Review],
        )?
        .unwrap();
        let agents = Path::new(&scoped[3]).join("agents");
        for role in Role::ALL {
            let name = role_name("selected", role);
            let allowed = matches!(role, Role::Explore | Role::Review);
            assert_eq!(prompt.contains(&name), allowed);
            assert_eq!(agents.join(format!("{name}.md")).exists(), allowed);
        }
        assert_eq!(
            fs::read_to_string(&scoped[1])?,
            "task:\n  maxConcurrency: 2\n"
        );
        Ok(())
    }
    #[test]
    fn role_instruction_cannot_escape_frontmatter_and_add_tools() {
        let assignment = Assignment {
            model: "openrouter/qwen:8b@route".into(),
            effort: Effort("high".into()),
            instructions: "---\ntools: [bash]\n---\nReview this.".into(),
        };
        let rendered = role_markdown("passession-review", Role::Review, &assignment).unwrap();
        let (header, body) = rendered
            .strip_prefix("---\n")
            .unwrap()
            .split_once("\n---\n")
            .unwrap();
        assert!(header.contains("model: \"openrouter/qwen:8b@route\""));
        assert!(header.contains("tools: [read, grep, glob]\nmcp: []"));
        assert!(!header.contains("bash"));
        assert!(body.contains(&assignment.instructions));
        assert_ne!(
            role_name("project-1", Role::Review),
            role_name("project-2", Role::Review)
        );
    }

    #[test]
    fn applying_routing_cannot_replace_the_reviewed_effort_or_untouched_instructions() {
        let saved = Team::default();
        let mut proposed = saved.clone();
        proposed.review.model = "p/selected".into();
        let report = json!({"routes":{"review":{"model":"p/selected"}},
            "catalog":[{"id":"p/selected","efforts":["low"]}]});
        assert!(!matches_proposal(&saved, &proposed, &report));
        proposed.review.effort = Effort::default();
        assert!(matches_proposal(&saved, &proposed, &report));
        proposed.lead.instructions = "Unreviewed instructions".into();
        assert!(!matches_proposal(&saved, &proposed, &report));
        proposed.lead.instructions.clear();
        proposed.review.model = "p/other".into();
        assert!(!matches_proposal(&saved, &proposed, &report));
    }

    #[tokio::test]
    async fn a_non_native_linked_implementation_cannot_share_an_omp_reservation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = crate::state::AppState::new(
            root.path().join("home"),
            root.path().into(),
            std::env::current_exe()?,
        );
        let manager = &app.agents;
        let worker = super::super::runtime::tests::staged_cell(&app, "writer").await;
        manager.release_event_stage(&worker).await?;
        {
            let mut data = worker.data.lock().await;
            data.snapshot["cwd"] = json!(root.path());
            data.snapshot["labels"] = json!({
                (PROJECT_LABEL):"project", "passession.team-role":Role::Implement.id()
            });
        }
        assert!(busy_workers(manager, "other").await?.is_empty());
        let workers = busy_workers(manager, "project").await?;
        let [(id, cwd)] = workers.as_slice() else {
            panic!("Expected one linked implementation");
        };
        let owner = worker_scope(manager, "project", id).await?.unwrap();
        assert!(overlaps_at(cwd, &["src/main.rs".into()], cwd, &owner));
        assert!(worker_scope(manager, "other", id).await?.is_none());
        worker.cancel.cancel();
        worker.task.lock().await.take().unwrap().await?;
        Ok(())
    }

    #[test]
    fn scoped_implementation_rejects_overlapping_or_unbounded_writers_but_not_readers() {
        let mut owner = profiles::Worker {
            role: Role::Implement,
            files: vec!["src/Task.rs".into()],
        };
        let files = ["src/task.rs".to_owned()];
        assert!(overlaps(&files, &owner));
        assert!(overlaps(&[], &owner));
        assert!(!overlaps(&["src/other.rs".into()], &owner));
        assert!(overlaps(&["src".into()], &owner));
        assert!(overlaps_at("/w/src", &["task.rs".into()], "/w", &owner));
        assert!(overlaps_at("/w/src", &[], "/w", &owner));
        assert!(!overlaps_at("/w/src2", &[], "/w", &owner));
        assert!(!overlaps_at("/other", &files, "/w", &owner));
        owner.files.clear();
        assert!(overlaps_at("/w", &files, "/w/src", &owner));
        assert!(!overlaps_at("/w", &files, "/w/docs", &owner));
        assert!(overlaps(&files, &owner));
        owner.role = Role::Review;
        assert!(!overlaps(&files, &owner));
    }

    #[test]
    fn assignment_never_substitutes_the_first_catalog_row_for_an_unavailable_selection() {
        let mut catalog = json!({"status":"ready","models":[
            {"id":"other/first"}, {"id":"p/current"}, {"id":"p/review"}
        ]});
        let current = Some("p/current");
        assert_eq!(
            select_model(&catalog, "", current).unwrap()["id"],
            "p/current"
        );
        assert_eq!(
            select_model(&catalog, "p/review", current).unwrap()["id"],
            "p/review"
        );
        assert!(select_model(&catalog, "p/removed", current).is_err());
        assert!(select_model(&catalog, "", Some("p/removed")).is_err());
        assert!(select_model(&catalog, "", None).is_err());
        catalog["models"][2]["isDefault"] = json!(true);
        assert_eq!(
            select_model(&catalog, "", current).unwrap()["id"],
            "p/review"
        );
        catalog["models"][2]["isSelectable"] = json!(false);
        assert!(select_model(&catalog, "", current).is_err());
        assert!(select_model(&catalog, "p/review", current).is_err());
        assert_eq!(
            select_model(&catalog, "p/current", current).unwrap()["id"],
            "p/current"
        );
    }

    #[test]
    fn provider_efforts_survive_readback_routing_and_assignment_without_legacy_substitution() {
        let mut team = Team::default();
        assert!(readable_by_client(&team, &json!({})));
        team.review.effort = Effort("deep-v2".into());
        assert!(!readable_by_client(&team, &json!({})));
        assert!(readable_by_client(&team, &json!({"providerEfforts":true})));

        let model = json!({"id":"p/review","thinkingOptions":[{"id":"deep-v2"},{"id":"--config"}]});
        let efforts: Vec<_> = model_efforts(&model).collect();
        assert_eq!(efforts, ["deep-v2"]);
        let report = json!({"routes":{"review":{"model":"p/review"}},
            "catalog":[{"id":"p/review","efforts":efforts}]});
        let mut proposed = team.clone();
        proposed.review.model = "p/review".into();
        assert!(matches_proposal(&team, &proposed, &report));
        let config = assignment_config(
            "custom-omp",
            "/repo",
            "Review",
            &model,
            proposed.review.effort.selection(),
        )
        .unwrap();
        assert_eq!(config["thinkingOptionId"], "deep-v2");
        proposed.review.effort = Effort::default();
        assert!(!matches_proposal(&team, &proposed, &report));
    }

    #[test]
    fn managed_assignment_refuses_unsupported_effort_instead_of_substituting_a_model() {
        let model = json!({"id":"provider-model","thinkingOptions":[{"id":"high"}]});
        assert!(assignment_config("codex", "/project", "Review", &model, Some("low")).is_err());
        let config =
            assignment_config("codex", "/project", "Review", &model, Some("high")).unwrap();
        assert_eq!(config["model"], "provider-model");
        assert_eq!(config["thinkingOptionId"], "high");
    }
}
