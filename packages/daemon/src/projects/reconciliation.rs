use super::*;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::watch, time::Interval};
use tokio_util::sync::CancellationToken;

const RECONCILE_FALLBACK: Duration = Duration::from_secs(300);
const RECONCILE_DEBOUNCE: Duration = Duration::from_millis(100);

async fn next_reconciliation(
    cancel: &CancellationToken,
    timer: &mut Interval,
    changes: &mut watch::Receiver<u64>,
) -> Option<bool> {
    let full = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        _ = timer.tick() => true,
        result = changes.changed() => {
            result.ok()?;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                _ = timer.tick() => true,
                _ = tokio::time::sleep(RECONCILE_DEBOUNCE) => false,
            }
        }
    };
    // Events before the scan starts belong to this pass, not a duplicate pass
    // after it. Events arriving during the scan still schedule another pass.
    changes.borrow_and_update();
    Some(full)
}

pub(super) struct Reconciliation {
    started: AtomicBool,
    cancel: CancellationToken,
    changes: watch::Sender<u64>,
    watchers: StdMutex<HashMap<PathBuf, RecommendedWatcher>>,
}
impl Default for Reconciliation {
    fn default() -> Self {
        Self {
            started: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            changes: watch::channel(0).0,
            watchers: StdMutex::new(HashMap::new()),
        }
    }
}
#[derive(PartialEq, Eq)]
enum DirectoryObservation {
    Present,
    Missing,
    Unreadable,
}
async fn inspect(path: &Path) -> DirectoryObservation {
    match tokio::fs::metadata(path).await {
        Ok(m) if m.is_dir() => DirectoryObservation::Present,
        Ok(_) => DirectoryObservation::Missing,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            DirectoryObservation::Missing
        }
        Err(_) => DirectoryObservation::Unreadable,
    }
}

impl ProjectService {
    pub(super) async fn start_reconciliation(&self) -> Result<()> {
        if self.reconciliation.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.sync_project_watches().await?;
        self.reconcile_projects(true).await?;
        let weak = self.app.clone();
        let cancel = self.reconciliation.cancel.clone();
        let mut changes = self.reconciliation.changes.subscribe();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval_at(
                tokio::time::Instant::now() + RECONCILE_FALLBACK,
                RECONCILE_FALLBACK,
            );
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while let Some(full) = next_reconciliation(&cancel, &mut timer, &mut changes).await {
                let Some(app) = weak.upgrade() else { break };
                let service = app.projects.clone();
                drop(app);
                if let Err(error) = service.sync_project_watches().await {
                    tracing::warn!(%error,"Failed to refresh project watches");
                }
                if let Err(error) = service.reconcile_projects(full).await {
                    tracing::warn!(%error,"Workspace reconciliation failed");
                }
            }
        });
        Ok(())
    }
    pub async fn shutdown(&self) -> Result<()> {
        self.reconciliation.cancel.cancel();
        self.reconciliation
            .watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }
    pub(super) async fn sync_project_watches(&self) -> Result<()> {
        if !self.reconciliation.started.load(Ordering::Acquire) {
            return Ok(());
        }
        let desired: HashSet<_> = self
            .list_projects()
            .await?
            .into_iter()
            .filter(|p| p["archivedAt"].is_null())
            .filter_map(|p| p["rootPath"].as_str().map(PathBuf::from))
            .collect();
        let mut watches = self
            .reconciliation
            .watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        watches.retain(|path, _| desired.contains(path));
        for root in desired {
            if watches.contains_key(&root) {
                continue;
            }
            let tx = self.reconciliation.changes.clone();
            let watcher = notify::recommended_watcher(
                move |event: notify::Result<notify::Event>| match event {
                    Ok(event)
                        if !matches!(event.kind, EventKind::Access(_))
                            && (event.paths.is_empty()
                                || event.paths.iter().any(|path| {
                                    path.file_name().is_some_and(|name| name == ".git")
                                })) =>
                    {
                        tx.send_modify(|seq| *seq = seq.wrapping_add(1));
                    }
                    Err(error) => {
                        tracing::warn!(%error,"Project root watch failed");
                        tx.send_modify(|seq| *seq = seq.wrapping_add(1));
                    }
                    _ => {}
                },
            );
            match watcher {
                Ok(mut watcher) => match watcher.watch(&root, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        watches.insert(root, watcher);
                    }
                    Err(error) => tracing::debug!(%error,"Project root is not watchable yet"),
                },
                Err(error) => tracing::warn!(%error,"Unable to initialize project watcher"),
            }
        }
        Ok(())
    }
    pub async fn reconcile_projects(&self, full: bool) -> Result<()> {
        let app = self.app()?;
        let projects = self.list_projects().await?;
        let workspaces = self.list_workspaces().await?;
        let mut present = HashMap::<&str, Vec<&Value>>::new();
        let mut missing = Vec::new();
        for workspace in workspaces.iter().filter(|w| w["archivedAt"].is_null()) {
            match inspect(Path::new(text(workspace, "cwd")?)).await {
                DirectoryObservation::Present => {
                    present
                        .entry(text(workspace, "projectId")?)
                        .or_default()
                        .push(workspace);
                }
                DirectoryObservation::Missing if full => missing.push(workspace),
                _ => {}
            }
        }
        // Observe project reachability after its workspaces. A volume disappearing mid-pass can only suppress archival.
        let mut reachable = HashSet::new();
        for project in &projects {
            if project["archivedAt"].is_null()
                && inspect(Path::new(text(project, "rootPath")?)).await
                    == DirectoryObservation::Present
            {
                reachable.insert(text(project, "projectId")?.to_owned());
            }
        }
        for workspace in missing {
            if reachable.contains(text(workspace, "projectId")?) {
                let id = text(workspace, "workspaceId")?;
                self.storage()
                    .await?
                    .archive_workspace(id, &now(), None)
                    .await?;
                if let Some(archived) = self.workspace(id).await? {
                    self.emit_workspace_hook("workspace.archived", &archived)
                        .await;
                }
                app.terminals.remove_workspace_runtime(id);
                self.runtime_ports.release_plan(id);
                self.publish_workspace(id).await?;
            }
        }
        let identity = app.transport.identity();
        let mut checkouts: HashMap<String, Value> = HashMap::new();
        for project in &projects {
            let project_id = text(project, "projectId")?;
            if !reachable.contains(project_id) {
                continue;
            }
            let root = text(project, "rootPath")?;
            if !checkouts.contains_key(root) {
                match app.git.placement_facts(Path::new(root)).await {
                    Ok(checkout) => {
                        checkouts.insert(root.into(), checkout);
                    }
                    Err(error) => {
                        tracing::warn!(%error,"Skipped project reconciliation after metadata read failed");
                        continue;
                    }
                }
            }
            let checkout = &checkouts[root];
            if checkout["isGit"] != true
                && inspect(Path::new(root)).await != DirectoryObservation::Present
            {
                continue;
            }
            let kind = if checkout["isGit"] == true {
                "git"
            } else {
                "non_git"
            };
            let key = if checkout["isGit"] == true
                && checkout["remoteConfigComplete"] != true
                && let Some(key) = project["projectKey"].as_str()
            {
                key.to_owned()
            } else {
                store::derive_project_key(
                    root,
                    checkout["remoteUrl"].as_str(),
                    checkout["worktreeRoot"].as_str(),
                    checkout["mainRepoRoot"].as_str(),
                    identity["serverId"].as_str(),
                )
                .await?
            };
            let project_changed = project["kind"] != kind || project["projectKey"] != key;
            if project_changed
                && let Some(updated) = self
                    .storage()
                    .await?
                    .update_project(project_id, |current| {
                        let mut p = current.clone();
                        p["kind"] = json!(kind);
                        p["projectKey"] = json!(key);
                        p["updatedAt"] = json!(now());
                        Ok(p)
                    })
                    .await?
            {
                self.publish_project(&updated).await?;
            }
            for workspace in present.remove(project_id).into_iter().flatten() {
                let id = text(workspace, "workspaceId")?;
                let cwd = text(workspace, "cwd")?;
                if !checkouts.contains_key(cwd) {
                    match app.git.placement_facts(Path::new(cwd)).await {
                        Ok(checkout) => {
                            checkouts.insert(cwd.into(), checkout);
                        }
                        Err(error) => {
                            tracing::warn!(%error,"Skipped workspace reconciliation after metadata read failed");
                            continue;
                        }
                    }
                }
                let mut observed = checkouts[cwd].clone();
                if observed["isPaseoOwnedWorktree"].is_null() {
                    observed["isPaseoOwnedWorktree"] = workspace["isPaseoOwnedWorktree"].clone();
                }
                if observed["isGit"] != true
                    && inspect(Path::new(cwd)).await != DirectoryObservation::Present
                {
                    continue;
                }
                let update =
                    store::reconcile_workspace_placement(workspace, Some(&observed), &now());
                if let Some(update) = &update {
                    self.storage()
                        .await?
                        .update_workspace(id, |current| {
                            let mut next = current.clone();
                            if let Some(fields) = update["fields"].as_object() {
                                for (key, value) in fields {
                                    next[key] = value.clone();
                                }
                            }
                            next["updatedAt"] = json!(now());
                            Ok(next)
                        })
                        .await?;
                    if update["fields"].get("branch").is_some() {
                        app.terminals.refresh_routes(id).await?;
                    }
                }
                if update.is_some() || project_changed {
                    self.publish_workspace(id).await?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn reconciliation_coalesces_notifications_before_scan_but_keeps_fallback() {
        let start = tokio::time::Instant::now();
        let mut timer = tokio::time::interval_at(start + RECONCILE_FALLBACK, RECONCILE_FALLBACK);
        let cancel = CancellationToken::new();
        let (sender, mut changes) = watch::channel(0);
        sender.send_replace(1);
        let extra = tokio::spawn(async move {
            tokio::time::sleep(RECONCILE_DEBOUNCE / 2).await;
            sender.send_replace(2);
            sender
        });
        assert_eq!(
            next_reconciliation(&cancel, &mut timer, &mut changes).await,
            Some(false),
        );
        assert_eq!(start.elapsed(), RECONCILE_DEBOUNCE);
        let _sender = extra.await.unwrap();
        assert_eq!(
            next_reconciliation(&cancel, &mut timer, &mut changes).await,
            Some(true),
        );
        assert_eq!(start.elapsed(), RECONCILE_FALLBACK);
        cancel.cancel();
        assert_eq!(
            next_reconciliation(&cancel, &mut timer, &mut changes).await,
            None
        );
    }
    #[tokio::test]
    async fn missing_observation_differs_from_present_file() {
        let temp = tempfile::tempdir().unwrap();
        assert!(inspect(temp.path()).await == DirectoryObservation::Present);
        let path = temp.path().join("removed");
        assert!(inspect(&path).await == DirectoryObservation::Missing);
        tokio::fs::write(&path, b"not a directory").await.unwrap();
        assert!(inspect(&path).await == DirectoryObservation::Missing);
    }
}
