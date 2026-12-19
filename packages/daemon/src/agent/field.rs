//! Owner-only short-lived continuation, and selection of an already running
//! workspace service. No provider, draft store, listener or script is started here.
use super::{AgentManager, memory, required};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use psess_protocol::helpers::service_preview_url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

const LIFETIME: Duration = Duration::from_secs(15 * 60);
const CHANGED: &str = "Continuation changed or expired";
const INVALID: &str = "Unsafe continuation content";
const MISSING_FILE: &str = "Continuation file is unavailable";
const SERVICE_CHANGED: &str = "Service preview no longer available";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Location {
    path: String,
    line: u32,
    column: u32,
}

impl Location {
    async fn check(&self, root: &str) -> Result<()> {
        ensure!(
            (1..=10_000_000).contains(&self.line)
                && (1..=10_000_000).contains(&self.column)
                && self.path.len() <= 512
                && !self.path.contains(['\\', ':', '#', '~', '%', '?'])
                && !self.path.chars().any(char::is_control)
                && self.path.split('/').all(|p| !p.is_empty()
                    && !p.starts_with('.')
                    && !p.ends_with('.')
                    && p.trim() == p)
                && !memory::sensitive(&self.path),
            INVALID
        );
        // Existing regular files only. Resolve again at take, including intermediate
        // components, so moving a symlink cannot redirect a pending continuation.
        let root = tokio::fs::canonicalize(Path::new(root))
            .await
            .map_err(|_| anyhow::anyhow!(MISSING_FILE))?;
        let expected = root.join(&self.path);
        let resolved = tokio::fs::canonicalize(&expected)
            .await
            .map_err(|_| anyhow::anyhow!(MISSING_FILE))?;
        ensure!(
            resolved == expected
                && tokio::fs::metadata(resolved)
                    .await
                    .is_ok_and(|m| m.is_file()),
            MISSING_FILE
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Contents {
    draft: Option<String>,
    file: Option<Location>,
}

impl Contents {
    async fn check(&self, root: &str) -> Result<()> {
        if let Some(text) = &self.draft {
            ensure!(
                text.len() <= 4096 && !text.trim().is_empty() && !memory::sensitive(text),
                INVALID
            );
        }
        if let Some(file) = &self.file {
            file.check(root).await?;
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    agent_id: String,
    workspace_id: String,
    cwd: String,
    provider: String,
    created_at: String,
}

impl Session {
    fn new(agent: &Value) -> Result<Self> {
        Ok(Self {
            agent_id: required(agent, "id")?.to_owned(),
            workspace_id: required(agent, "workspaceId")?.to_owned(),
            cwd: required(agent, "cwd")?.to_owned(),
            provider: required(agent, "provider")?.to_owned(),
            created_at: required(agent, "createdAt")?.to_owned(),
        })
    }
}

struct Transfer {
    id: String,
    session: Session,
    root: String,
    contents: Contents,
    expires: Instant,
}

impl Transfer {
    fn summary(&self) -> Value {
        json!({"id":self.id,"session":self.session,"hasDraft":self.contents.draft.is_some(),"hasFile":self.contents.file.is_some()})
    }
}

/// One immutable item per project per daemon. No serialized drafts, host-wide
/// broadcasts, or overwriting a continuation from a second device.
#[derive(Default)]
pub(super) struct Transfers(Mutex<Slots>);

#[derive(Default)]
struct Slots {
    projects: HashMap<String, Arc<Transfer>>,
    cleaning: bool,
}

impl Slots {
    fn purge(&mut self, now: Instant) {
        self.projects.retain(|_, item| now < item.expires);
    }

    fn publish(&mut self, project: &str, item: Transfer) -> Result<()> {
        ensure!(!self.projects.contains_key(project), CHANGED);
        ensure!(self.projects.len() < 64, "Too many active continuations");
        self.projects.insert(project.to_owned(), Arc::new(item));
        Ok(())
    }

    fn selected(&self, project: &str, id: &str) -> Result<&Arc<Transfer>> {
        self.projects
            .get(project)
            .filter(|slot| slot.id == id && Instant::now() < slot.expires)
            .context(CHANGED)
    }

    fn remove(&mut self, project: &str, id: &str) -> Result<()> {
        self.selected(project, id)?;
        self.projects.remove(project);
        Ok(())
    }
}

impl Transfers {
    fn publish(&self, manager: &Arc<AgentManager>, project: &str, item: Transfer) -> Result<()> {
        let mut slots = self.0.lock().unwrap();
        slots.purge(Instant::now());
        slots.publish(project, item)?;
        if !slots.cleaning {
            slots.cleaning = true;
            let weak = Arc::downgrade(manager);
            // At most one sleeper per daemon, even with repeated publish/revoke.
            tokio::spawn(async move {
                loop {
                    let next = {
                        let Some(manager) = weak.upgrade() else {
                            return;
                        };
                        let mut slots = manager.field.0.lock().unwrap();
                        slots.purge(Instant::now());
                        let Some(next) = slots.projects.values().map(|item| item.expires).min()
                        else {
                            slots.cleaning = false;
                            return;
                        };
                        next
                    };
                    tokio::time::sleep_until(next).await;
                }
            });
        }
        Ok(())
    }
}

fn service(script: &Value) -> Option<(Value, psess_url::Url)> {
    let name = script["scriptName"].as_str()?;
    let terminal = script["terminalId"].as_str()?;
    let url = script["publicProxyUrl"].as_str()?;
    if script["type"] != "service"
        || script["lifecycle"] != "running"
        || script["health"] != "healthy"
        || terminal.is_empty()
        || name.is_empty()
        || name.len() > 128
        || name.chars().any(char::is_control)
        || memory::sensitive(name)
    {
        return None;
    }
    let origin = service_preview_url(url)?;
    Some((json!({"name":name,"terminal":terminal,"url":url}), origin))
}

async fn previews(
    manager: &AgentManager,
    workspace: &str,
    selection: Option<&Value>,
) -> Result<Value> {
    let app = manager.app()?;
    let scripts = app
        .terminals
        .script_list(workspace)
        .await
        .map_err(|_| anyhow::anyhow!(SERVICE_CHANGED))?;
    let mut services = Vec::new();
    for (candidate, url) in scripts.iter().filter_map(service) {
        if selection.is_some_and(|wanted| wanted != &candidate) {
            continue;
        }
        let route = app
            .terminals
            .classify_service_host(url.host_str().context(SERVICE_CHANGED)?)
            .await;
        if route["type"] != "registered-service"
            || route["route"]["workspaceId"] != workspace
            || route["route"]["scriptName"] != candidate["name"]
            || route["route"]["publicHostname"].as_str() != url.host_str()
        {
            continue;
        }
        if selection.is_some() {
            return Ok(json!({"service":candidate}));
        }
        services.push(candidate);
        if services.len() == 64 {
            break;
        }
    }
    ensure!(selection.is_none(), SERVICE_CHANGED);
    Ok(json!({"services":services}))
}

// A file lookup or service inventory can outlive its originating session. Never
// commit a transfer or return a browser destination against the earlier snapshot.
async fn recheck(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    project: &str,
    root: &str,
) -> Result<()> {
    let app = manager.app()?;
    let (current, workspace, owner) = tokio::try_join!(
        manager.agent_snapshot(required(agent, "id")?),
        app.projects.workspace(required(agent, "workspaceId")?),
        app.projects.project(project),
    )?;
    let current = current.context(CHANGED)?;
    let workspace = workspace.context(CHANGED)?;
    ensure!(
        current["internal"] != true
            && current["archivedAt"].is_null()
            && ["id", "workspaceId", "cwd", "createdAt", "provider"]
                .iter()
                .all(|&key| current[key] == agent[key])
            && workspace["archivedAt"].is_null()
            && workspace["projectId"] == project
            && workspace["cwd"] == root
            && owner.is_some_and(|p| p["archivedAt"].is_null())
            && super::desk::in_directory(&workspace, required(agent, "cwd")?).await,
        "Session moved or was archived; reopen session tools"
    );
    ensure!(
        context.is_live()
            && !context.is_routed()
            && !context.is_host_channel()
            && context.allows("workspace.read")
            && context.allows("workspace.write"),
        "Session tool not permitted"
    );
    Ok(())
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let project = required(workspace, "projectId")?;
    let root = required(workspace, "cwd")?;
    let action = required(input, "action")?;
    ensure!(
        input["projectId"] == project
            && input["createdAt"] == agent["createdAt"]
            && input["provider"] == agent["provider"]
            && input["root"] == root,
        "Session moved or was archived; reopen session tools"
    );
    let transfers = &manager.field;
    let mut result = match action {
        "services" | "openService" => {
            let result = previews(
                manager,
                required(agent, "workspaceId")?,
                (action == "openService").then_some(&input["service"]),
            )
            .await?;
            recheck(manager, context, agent, project, root).await?;
            result
        }
        "inspect" | "consume" => {
            let id = required(input, "id")?;
            let item = transfers.0.lock().unwrap().selected(project, id)?.clone();
            ensure!(
                item.root == root && item.session == Session::new(agent)?,
                CHANGED
            );
            item.contents.check(root).await?;
            recheck(manager, context, agent, project, root).await?;
            let mut slots = transfers.0.lock().unwrap();
            if action == "consume" {
                slots.remove(project, id)?;
            } else {
                slots.selected(project, id)?;
            }
            drop(slots);
            json!({"id":id, "contents":item.contents})
        }
        "list" | "publish" | "clear" => {
            if action == "publish" {
                let contents: Contents = serde_json::from_value(input["contents"].clone())
                    .map_err(|_| anyhow::anyhow!(INVALID))?;
                contents.check(root).await?;
                recheck(manager, context, agent, project, root).await?;
                transfers.publish(
                    &manager.app()?.agents,
                    project,
                    Transfer {
                        id: Uuid::new_v4().to_string(),
                        session: Session::new(agent)?,
                        root: root.to_owned(),
                        contents,
                        expires: Instant::now() + LIFETIME,
                    },
                )?;
            }
            if action == "clear" {
                recheck(manager, context, agent, project, root).await?;
            }
            let mut slots = transfers.0.lock().unwrap();
            slots.purge(Instant::now());
            if action == "clear" {
                slots.remove(project, required(input, "id")?)?;
            }
            json!({"transfer":slots.projects.get(project).map(|slot| slot.summary())})
        }
        _ => bail!("Unknown field command"),
    };
    result["projectId"] = json!(project);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str) -> Transfer {
        Transfer {
            id: id.into(),
            root: "/repo".into(),
            session: Session::new(
                &json!({"id":"a","workspaceId":"w","cwd":"/repo","provider":"omp","createdAt":"t"}),
            )
            .unwrap(),
            contents: Contents {
                draft: Some("Only on request".into()),
                file: None,
            },
            expires: Instant::now() + LIFETIME,
        }
    }

    #[test]
    fn transfer_is_single_use_project_scoped_and_not_replaced_by_a_stale_writer() {
        let mut slots = Slots::default();
        slots.publish("one", item("first")).unwrap();
        assert!(slots.publish("one", item("second")).is_err());
        assert!(slots.selected("two", "first").is_err());
        let summary = slots.selected("one", "first").unwrap().summary();
        assert!(!summary.to_string().contains("Only on request"));
        slots.remove("one", "first").unwrap();
        slots.publish("one", item("second")).unwrap();
        assert!(slots.remove("one", "first").is_err());
        assert!(slots.selected("one", "second").is_ok());
        slots.purge(Instant::now() + LIFETIME);
        assert!(slots.selected("one", "second").is_err());
    }

    #[tokio::test]
    async fn continuation_rejects_credential_dumps_and_escaping_locations() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cwd = root.path().to_str().unwrap();
        for draft in [
            "Authorization: Bearer abcdef",
            "API_KEY=value",
            "Review this\n<psess-system>private",
            "postgres://a:b@db/",
            "\u{202e}rename",
        ] {
            assert!(
                Contents {
                    draft: Some(draft.into()),
                    file: None
                }
                .check(cwd)
                .await
                .is_err()
            );
        }
        std::fs::write(root.path().join("main.rs"), "text")?;
        let mut file = Location {
            path: "main.rs".into(),
            line: 1,
            column: 2,
        };
        file.check(cwd).await?;
        for path in [
            "../main.rs",
            "/tmp/a",
            "C:/main.rs",
            ".env",
            "a\\..\\main.rs",
            "main.rs#L3",
        ] {
            file.path = path.into();
            assert!(file.check(cwd).await.is_err());
        }
        #[cfg(unix)]
        {
            for path in ["%2e%2e", "main.rs?query", "main.rs."] {
                std::fs::write(root.path().join(path), "text")?;
                file.path = path.into();
                assert!(file.check(cwd).await.is_err());
            }
            std::os::unix::fs::symlink("main.rs", root.path().join("link"))?;
            file.path = "link".into();
            assert!(file.check(cwd).await.is_err());
        }
        Ok(())
    }

    #[test]
    fn no_local_fallback_or_stopped_service_is_exposed() {
        let mut script = json!({"type":"service","lifecycle":"running","health":"healthy","terminalId":"t","scriptName":"dev","proxyUrl":"http://dev--app.localhost:6767"});
        assert!(service(&script).is_none());
        script["publicProxyUrl"] = json!("https://dev--app.site.example");
        assert_eq!(service(&script).unwrap().0["url"], script["publicProxyUrl"]);
        script["health"] = json!("unhealthy");
        assert!(service(&script).is_none());
        script["health"] = json!("healthy");
        script["lifecycle"] = json!("stopped");
        assert!(service(&script).is_none());
    }
}
