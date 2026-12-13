//! Session-scoped, opt-in automation. Only static event kinds leave the daemon;
//! GitHub text never enters a provider prompt, notification, or stored task.
mod delivery;
mod github;

use super::{AgentManager, required, storage};
use crate::{state::AppState, transport::RequestContext};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use delivery::{Channel, Destinations};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, Notify, mpsc};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Finished,
    Error,
    Permission,
    Issue,
    FailedCi,
    Comment,
}

impl Kind {
    fn github(self) -> bool {
        matches!(self, Self::Issue | Self::FailedCi | Self::Comment)
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Scope {
    server: String,
    #[serde(default)]
    created_at: String,
    workspace: String,
    project: String,
    cwd: String,
}

impl Scope {
    fn new(app: &AppState, agent: &Value, workspace: &Value) -> Result<Self> {
        ensure!(
            agent["archivedAt"].is_null()
                && agent["internal"] != true
                && workspace["archivedAt"].is_null()
                && workspace["workspaceId"] == agent["workspaceId"],
            "Session unavailable"
        );
        Ok(Self {
            server: required(&app.transport.identity(), "serverId")?.into(),
            created_at: required(agent, "createdAt")?.into(),
            workspace: required(agent, "workspaceId")?.into(),
            project: required(workspace, "projectId")?.into(),
            cwd: required(agent, "cwd")?.into(),
        })
    }

    async fn active(&self, app: &AppState, id: &str) -> Result<bool> {
        let Some(agent) = app.agents.agent_snapshot(id).await? else {
            return Ok(false);
        };
        let Some(workspace) = app.projects.workspace(&self.workspace).await? else {
            return Ok(false);
        };
        Ok(
            Self::new(app, &agent, &workspace).is_ok_and(|scope| scope == *self)
                && super::desk::in_directory(&workspace, &self.cwd).await
                && app
                    .projects
                    .project(&self.project)
                    .await?
                    .is_some_and(|project| project["archivedAt"].is_null()),
        )
    }
}

#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Choices {
    repository: Option<String>,
    watch: BTreeSet<Kind>,
    notify: BTreeSet<Kind>,
    channels: BTreeMap<Channel, String>,
}

impl Choices {
    fn validate(&self, origin: Option<&str>, destinations: &Destinations) -> Result<()> {
        ensure!(
            self.watch.iter().all(|kind| kind.github())
                && self
                    .notify
                    .iter()
                    .all(|kind| !kind.github() || self.watch.contains(kind)),
            "Select a matching GitHub watch first"
        );
        ensure!(
            self.watch.is_empty() == self.repository.is_none()
                && (self.watch.is_empty() || self.repository.as_deref() == origin),
            "GitHub origin changed; reload signals"
        );
        ensure!(
            self.notify.is_empty() == self.channels.is_empty(),
            "Select both events and delivery channels"
        );
        let available = destinations.available();
        ensure!(
            self.channels
                .iter()
                .all(|(key, value)| available.get(key) == Some(value)),
            "Destination changed or unavailable; reload signals"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Rule {
    scope: Scope,
    revision: String,
    choices: Choices,
    enabled: i64,
    github: github::Inbox,
    delivery: BTreeMap<Channel, delivery::Receipt>,
}

impl Rule {
    fn configure(&mut self, choices: Choices, now: i64) {
        self.github.configure(&self.choices, &choices, now);
        // A queued alert carries its session, not the repository. Never let
        // authorizing a replacement origin release the former origin's alerts.
        if self.choices.channels != choices.channels
            || self.choices.notify != choices.notify
            || self.choices.repository != choices.repository
        {
            self.enabled = now;
            self.delivery.clear();
        }
        self.choices = choices;
        self.revision = uuid::Uuid::new_v4().to_string();
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    rules: BTreeMap<String, Rule>,
    // Host-wide per destination/event, including across restarts and rule changes.
    last: BTreeMap<Channel, BTreeMap<Kind, i64>>,
}

impl Store {
    fn path(app: &AppState) -> PathBuf {
        app.home.join("signals").join("rules.json")
    }

    async fn load(app: &AppState) -> Result<Self> {
        let store = match storage::read_optional(&Self::path(app)).await? {
            Some(bytes) => serde_json::from_slice(&bytes).context("Cannot read signal rules")?,
            None => Self::default(),
        };
        store.update_attention(app);
        Ok(store)
    }

    async fn save(&self, app: &AppState) -> Result<()> {
        storage::atomic_bytes(&Self::path(app), &serde_json::to_vec(self)?).await?;
        self.update_attention(app);
        Ok(())
    }

    fn update_attention(&self, app: &AppState) {
        let muted = self
            .rules
            .values()
            .all(|r| r.choices.notify.iter().all(|kind| kind.github()));
        app.agents
            .notifications
            .signals
            .muted
            .store(muted, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Runtime {
    gate: Mutex<()>,
    muted: AtomicBool,
    changed: Notify,
    queue: OnceLock<mpsc::Sender<Alert>>,
}

struct Alert {
    agent: String,
    workspace: String,
    kind: Kind,
    at: i64,
}

impl Runtime {
    pub(super) fn attention(&self, id: &str, workspace: &str, reason: &str, timestamp: &str) {
        if self.muted.load(Ordering::Relaxed) {
            return;
        }
        let kind = match reason {
            "finished" => Kind::Finished,
            "error" => Kind::Error,
            "permission" => Kind::Permission,
            _ => return,
        };
        if let Ok(time) = DateTime::parse_from_rfc3339(timestamp) {
            self.enqueue(id, workspace, kind, time.timestamp_millis());
        }
    }

    fn enqueue(&self, id: &str, workspace: &str, kind: Kind, at: i64) {
        // Provider attention must never wait for a notification service.
        if let Some(sender) = self.queue.get()
            && sender
                .try_send(Alert {
                    agent: id.into(),
                    workspace: workspace.into(),
                    kind,
                    at,
                })
                .is_err()
        {
            tracing::warn!("External notification queue full or stopped");
        }
    }
}

pub(crate) fn start(app: &Arc<AppState>) {
    let runtime = &app.agents.notifications.signals;
    let (tx, mut rx) = mpsc::channel(64);
    if runtime.queue.set(tx).is_err() {
        return;
    }
    let weak = Arc::downgrade(app);
    let cancel = app.cancel.clone();
    tokio::spawn(async move {
        loop {
            let alert = tokio::select! {
                _ = cancel.cancelled() => return,
                alert = rx.recv() => match alert {
                    Some(alert) => alert,
                    None => return,
                },
            };
            let Some(app) = weak.upgrade() else { return };
            tokio::select! {
                _ = cancel.cancelled() => return,
                result = delivery::deliver(&app, alert) => if result.is_err() {
                    tracing::warn!("External notification could not be processed");
                },
            }
        }
    });
    let weak = Arc::downgrade(app);
    let runtime = runtime.clone();
    let cancel = app.cancel.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = runtime.changed.notified() => (),
                _ = tick.tick() => (),
            }
            {
                let Some(app) = weak.upgrade() else { return };
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    result = github::poll(&app) => if result.is_err() {
                        tracing::warn!("Signal watches could not be processed");
                    },
                }
            }
        }
    });
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(
        context.allows("automation.manage") && context.allows("workspace.read"),
        "Permission denied"
    );
    let app = manager.app()?;
    let id = required(agent, "id")?;
    let scope = Scope::new(&app, agent, workspace)?;
    let runtime = &manager.notifications.signals;
    let (origin, destinations) =
        tokio::join!(github::origin(&app, &scope.cwd), Destinations::read(&app));
    let _guard = runtime.gate.lock().await;
    let mut store = Store::load(&app).await?;
    ensure!(
        scope.active(&app, id).await?
            && context.is_live()
            && !context.is_routed()
            && !context.is_host_channel()
            && context.allows("automation.manage")
            && context.allows("workspace.read"),
        "Session unavailable"
    );
    let can_deliver = context.allows("daemon.manage");
    // Never inherit alerts, external delivery grants or inbox items when a
    // session ID is reused. Old records require fresh opt-in on this session.
    if store
        .rules
        .get(id)
        .is_some_and(|rule| rule.scope.created_at != scope.created_at)
    {
        store.rules.remove(id);
    }
    if let Some(rule) = store.rules.get(id) {
        ensure!(rule.scope == scope, "Signal session scope changed");
    }
    let mut fresh = Rule {
        scope,
        revision: String::new(),
        choices: Choices::default(),
        enabled: 0,
        github: github::Inbox::default(),
        delivery: BTreeMap::new(),
    };
    let action = required(input, "action")?;
    if action != "list" {
        let rule = store.rules.get_mut(id).unwrap_or(&mut fresh);
        ensure!(
            required(input, "revision")? == rule.revision,
            "Signal settings changed; reload before saving"
        );
        ensure!(context.is_live(), "Session unavailable");
        match action {
            "save" => {
                let choices: Choices = serde_json::from_value(input["choices"].clone())
                    .map_err(|_| anyhow::anyhow!("Invalid signal choices"))?;
                choices.validate(origin.as_deref(), &destinations)?;
                ensure!(
                    choices.channels.is_empty() && rule.choices.channels.is_empty()
                        || (can_deliver && input["approveDelivery"] == true),
                    "Delivery requires explicit host administrator approval"
                );
                rule.configure(choices, Utc::now().timestamp_millis());
            }
            "dismiss" => rule.github.dismiss(required(input, "task")?)?,
            _ => bail!("Unknown signal action"),
        }
        let remove = rule.choices == Choices::default() && rule.github.tasks.is_empty();
        if remove {
            store.rules.remove(id);
        } else if !store.rules.contains_key(id) {
            ensure!(store.rules.len() < 32, "Host signal watch limit reached");
            store.rules.insert(id.to_owned(), fresh);
        }
        store.save(&app).await?;
        if action == "save" {
            runtime.changed.notify_one();
        }
    }
    let rule = store.rules.get(id);
    Ok(json!({
        "revision": rule.map_or("", |rule| &rule.revision),
        "origin": origin,
        "canDeliver": can_deliver,
        "available": destinations.available(),
        "choices": rule.map(|rule| &rule.choices),
        "tasks": rule.map(|rule| &rule.github.tasks),
        "poll": rule.map(|rule| &rule.github.last),
        "delivery": rule.map(|rule| &rule.delivery),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_origin_invalidates_queued_alerts_even_with_the_same_channel() {
        let mut rule = Rule {
            scope: Scope {
                server: "server".into(),
                workspace: "w".into(),
                project: "p".into(),
                cwd: "/repo".into(),
                created_at: "first".into(),
            },
            revision: String::new(),
            enabled: 0,
            choices: Choices::default(),
            github: github::Inbox::default(),
            delivery: BTreeMap::new(),
        };
        let choices = |repo: &str| Choices {
            repository: Some(repo.into()),
            watch: BTreeSet::from([Kind::Issue]),
            notify: BTreeSet::from([Kind::Issue]),
            channels: BTreeMap::from([(Channel::Ntfy, "approved".into())]),
        };
        rule.configure(choices("org/old"), 10);
        rule.configure(choices("org/new"), 20);
        assert_eq!(rule.enabled, 20);
        rule.configure(choices("org/new"), 30);
        assert_eq!(rule.enabled, 20);
    }

    #[test]
    fn event_subscription_is_bound_to_origin_and_destination_consent() {
        let destinations: Destinations = serde_json::from_value(json!({
            "ntfyTopic": "unique_project_topic_123456"
        }))
        .unwrap();
        let mut choices = Choices {
            repository: Some("org/project".into()),
            watch: BTreeSet::from([Kind::Issue]),
            notify: BTreeSet::from([Kind::Issue]),
            channels: destinations.available(),
        };
        assert!(
            choices
                .validate(Some("other/project"), &destinations)
                .is_err()
        );
        let origin = Some("org/project");
        choices.validate(origin, &destinations).unwrap();
        let replaced: Destinations = serde_json::from_value(json!({
            "ntfyTopic": "replacement_topic_12345678"
        }))
        .unwrap();
        assert!(choices.validate(origin, &replaced).is_err());
        choices.notify.insert(Kind::Comment);
        assert!(choices.validate(origin, &destinations).is_err());
    }
}
