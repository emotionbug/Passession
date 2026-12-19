use super::fs;
use anyhow::Result;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const FALLBACK_MIN: Duration = Duration::from_secs(5);
const FALLBACK_MAX: Duration = Duration::from_secs(30);

async fn wait_for_fallback(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn next_fallback(current: Duration, polled: bool, changed: bool) -> Duration {
    if changed || !polled {
        FALLBACK_MIN
    } else {
        (current * 2).min(FALLBACK_MAX)
    }
}

pub struct Observers {
    targets: Mutex<HashMap<PathBuf, Weak<Target>>>,
    cancel: CancellationToken,
}
struct Target {
    sender: watch::Sender<Value>,
}
pub struct Observation {
    _target: Arc<Target>,
    pub receiver: watch::Receiver<Value>,
}
impl Observers {
    pub fn new() -> Self {
        Self {
            targets: Mutex::new(HashMap::new()),
            cancel: CancellationToken::new(),
        }
    }
    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
    pub async fn subscribe(&self, cwd: String, path: String, home: PathBuf) -> Result<Observation> {
        let (c, p, h) = (cwd.clone(), path.clone(), home.clone());
        let target =
            tokio::task::spawn_blocking(move || fs::scoped(&c, &p, &h).map(|s| s.resolved))
                .await??;
        let mut targets = self.targets.lock().await;
        targets.retain(|_, value| value.strong_count() > 0);
        if let Some(shared) = targets.get(&target).and_then(Weak::upgrade) {
            let initial =
                tokio::task::spawn_blocking(move || fs::version(&cwd, &path, &home)).await?;
            // The source refreshes the shared fingerprint for a joining subscriber
            // without notifying the subscribers that are already listening.
            shared.sender.send_if_modified(|current| {
                *current = initial;
                false
            });
            return Ok(Observation {
                _target: shared.clone(),
                receiver: shared.sender.subscribe(),
            });
        }
        let (events, mut event_rx) = mpsc::channel::<()>(1);
        let watched = target.clone();
        let parent = watched.parent().unwrap_or(&watched).to_owned();
        let failed = Arc::new(AtomicBool::new(false));
        let failure = failed.clone();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                match event {
                    Ok(event) => {
                        if event.need_rescan()
                            || (matches!(
                                event.kind,
                                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                            ) && event.paths.contains(&parent))
                        {
                            failure.store(true, Ordering::Release);
                        } else if matches!(event.kind, EventKind::Access(_))
                            || (!event.paths.is_empty() && !event.paths.contains(&watched))
                        {
                            return;
                        }
                    }
                    Err(_) => failure.store(true, Ordering::Release),
                }
                let _ = events.try_send(());
            })
            .ok();
        if watcher.as_mut().is_some_and(|watcher| {
            watcher
                .watch(
                    target.parent().unwrap_or(&target),
                    RecursiveMode::NonRecursive,
                )
                .is_err()
        }) {
            watcher = None;
        }
        let (c, p, h) = (cwd.clone(), path.clone(), home.clone());
        let initial = tokio::task::spawn_blocking(move || fs::version(&c, &p, &h)).await?;
        let (sender, receiver) = watch::channel(initial);
        let shared = Arc::new(Target {
            sender: sender.clone(),
        });
        targets.insert(target, Arc::downgrade(&shared));
        let cancel = self.cancel.child_token();
        tokio::spawn(async move {
            let mut watcher: Option<RecommendedWatcher> = watcher;
            let mut delay = FALLBACK_MIN;
            let mut fallback = watcher.is_none().then(|| Instant::now() + delay);
            loop {
                let polled = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = sender.closed() => break,
                    event = event_rx.recv(), if watcher.is_some() => {
                        if event.is_none() || failed.load(Ordering::Acquire) {
                            watcher = None;
                        } else {
                            loop {
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => return,
                                    _ = sender.closed() => return,
                                    event = event_rx.recv() => {
                                        if event.is_none() || failed.load(Ordering::Acquire) {
                                            watcher = None;
                                            break;
                                        }
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(50)) => break,
                                }
                            }
                        }
                        false
                    }
                    _ = wait_for_fallback(fallback) => true,
                };
                let (c, p, h) = (cwd.clone(), path.clone(), home.clone());
                let version =
                    match tokio::task::spawn_blocking(move || fs::version(&c, &p, &h)).await {
                        Ok(value) => value,
                        Err(_) => break,
                    };
                let changed = {
                    let prior = sender.borrow();
                    !same_version(&prior, &version)
                };
                if changed && sender.send(version).is_err() {
                    break;
                }
                if watcher.is_none() {
                    delay = next_fallback(delay, polled, changed);
                    fallback = Some(Instant::now() + delay);
                }
            }
        });
        Ok(Observation {
            _target: shared,
            receiver,
        })
    }
}
fn same_version(left: &Value, right: &Value) -> bool {
    left["status"] == right["status"]
        && (left["status"] != "ready" || left["revision"] == right["revision"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn file_watch_fallback_never_catches_up_and_backs_off_only_when_unchanged() {
        assert!(
            tokio::time::timeout(FALLBACK_MAX, wait_for_fallback(None))
                .await
                .is_err()
        );
        let mut delay = next_fallback(FALLBACK_MAX, false, false);
        for expected in [5, 10, 20, 30, 30] {
            let now = Instant::now();
            wait_for_fallback(Some(now + delay)).await;
            assert_eq!(now.elapsed(), Duration::from_secs(expected));
            delay = next_fallback(delay, true, false);
        }
        assert_eq!(next_fallback(delay, true, true), FALLBACK_MIN);
    }
    #[tokio::test]
    async fn replacement_missing_and_last_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        tokio::fs::write(&path, "first").await.unwrap();
        let observers = Observers::new();
        let mut observed = observers
            .subscribe(
                dir.path().to_string_lossy().into_owned(),
                "notes.md".into(),
                dir.path().to_owned(),
            )
            .await
            .unwrap();
        let original = observed.receiver.borrow_and_update()["revision"].clone();
        let replacement = dir.path().join("replacement");
        tokio::fs::write(&replacement, "second version")
            .await
            .unwrap();
        tokio::fs::rename(&replacement, &path).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), observed.receiver.changed())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(observed.receiver.borrow_and_update()["revision"], original);
        tokio::fs::remove_file(&path).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), observed.receiver.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.receiver.borrow_and_update()["status"], "missing");
        drop(observed);
        assert!(
            observers
                .targets
                .lock()
                .await
                .values()
                .all(|target| target.strong_count() == 0)
        );
        observers.shutdown();
    }
    #[tokio::test]
    async fn external_missing_file_keeps_its_identity_once_created() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let external = dir.path().join("external");
        tokio::fs::create_dir(&workspace).await.unwrap();
        tokio::fs::create_dir(&external).await.unwrap();
        let cwd = workspace.to_string_lossy().into_owned();
        let observers = Observers::new();
        let mut early = observers
            .subscribe(
                cwd.clone(),
                "../external/notes.md".into(),
                dir.path().to_owned(),
            )
            .await
            .unwrap();
        assert_eq!(early.receiver.borrow_and_update()["status"], "missing");
        tokio::fs::write(external.join("notes.md"), "created")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(8), early.receiver.changed())
            .await
            .unwrap()
            .unwrap();
        let ready = early.receiver.borrow_and_update().clone();
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["path"], external.join("notes.md").to_str().unwrap());
        // An absolute subscriber after creation joins the same canonical target.
        let late = observers
            .subscribe(
                cwd,
                external.join("notes.md").to_string_lossy().into_owned(),
                dir.path().to_owned(),
            )
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&early._target, &late._target));
        observers.shutdown();
    }
}
