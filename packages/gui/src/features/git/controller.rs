//! Historical commit files and lazy per-file patches. Request generations
//! reject replies from a previous refresh or visibility lifetime.

use super::host;
use super::json::{array, flag, object, text};
use super::store::GitStore;
use super::text::t;
use super::wire;
use crate::common::{PanelTarget, UiContext};
use psess_gui_core::{CoreError, CoreEvent, RequestId};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const HOST_DISCONNECTED: &str = "workspace.git.diff.hostDisconnectedCached";

enum Pending {
    Status {
        generation: u64,
    },
    Commits {
        generation: u64,
    },
    CommitGet {
        generation: u64,
    },
    FileDiff {
        path: String,
        generation: u64,
        patch_generation: u64,
    },
}

pub struct DiffController {
    pub host: String,
    pub cwd: String,
    pub sha: String,
    pub subject: Option<String>,
    active: bool,
    stale: bool,
    patch_loads_deferred: bool,
    pub status: Option<Value>,
    pub files: Vec<Value>,
    pub files_revision: u64,
    pub patches: HashMap<String, Value>,
    pub loading_patches: HashSet<String>,
    pub patch_errors: HashMap<String, String>,
    pub selected_path: String,
    pub loading: bool,
    pub error: Option<String>,
    generation: u64,
    /// Changes when existing patches can be replaced.
    pub patch_generation: u64,
    /// Changes on every patch/cache mutation that affects document geometry.
    pub patch_revision: u64,
    pending: HashMap<RequestId, Pending>,
    pub dirty: bool,
}

impl DiffController {
    pub fn new(target: &PanelTarget, _store: &GitStore) -> Self {
        let selected_path = target
            .data
            .get("focusPath")
            .or_else(|| target.data.get("path"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let sha = target
            .data
            .get("sha")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| target.id.clone().unwrap_or_default());
        Self {
            host: target.server_id.clone(),
            cwd: target.cwd.clone(),
            sha,
            subject: None,
            active: true,
            stale: false,
            patch_loads_deferred: false,
            status: None,
            files: Vec::new(),
            patches: HashMap::new(),
            files_revision: 0,
            loading_patches: HashSet::new(),
            patch_errors: HashMap::new(),
            selected_path,
            loading: false,
            error: None,
            generation: 0,
            patch_generation: 0,
            patch_revision: 0,
            pending: HashMap::new(),
            dirty: true,
        }
    }

    pub fn dispose(&mut self, core: &psess_gui_core::CoreHandle, _store: &mut GitStore) {
        self.generation += 1;
        for (request, _) in self.pending.drain() {
            core.cancel_request(&request);
        }
    }

    pub(super) fn suspend(&mut self, core: &psess_gui_core::CoreHandle, store: &mut GitStore) {
        self.active = false;
        self.stale |= self.loading || self.error.is_some();
        self.patch_loads_deferred |= !self.loading_patches.is_empty();
        self.dispose(core, store);
        self.loading_patches.clear();
        self.loading = false;
    }

    pub(super) fn resume(&mut self, ui: &UiContext, store: &mut GitStore) {
        self.active = true;
        self.dirty = true;
        let deferred = std::mem::take(&mut self.patch_loads_deferred);
        if std::mem::take(&mut self.stale) {
            self.refresh(ui, store, true);
        } else if deferred {
            self.invalidate_patches();
        }
    }

    fn invalidate_patches(&mut self) {
        self.patch_generation += 1;
        self.patch_revision += 1;
    }

    /// A resumed immutable commit keeps already loaded patches.
    pub fn refresh(&mut self, ui: &UiContext, store: &mut GitStore, resume: bool) {
        if !self.active {
            self.stale = true;
            return;
        }
        self.dispose(&ui.core, store);
        self.loading = true;
        self.error = None;
        self.stale = false;
        self.invalidate_patches();
        if !resume {
            self.patches.clear();
            self.patch_errors.clear();
        }
        self.loading_patches.clear();
        self.dirty = true;
        let request = wire::send(
            &ui.core,
            &self.host,
            "checkout_status_request",
            json!({ "cwd": self.cwd }),
        );
        self.pending.insert(
            request,
            Pending::Status {
                generation: self.generation,
            },
        );
    }

    fn finish_commit(&mut self, ui: &UiContext, subject: Option<String>, files: Vec<Value>) {
        self.subject = subject.filter(|s| !s.is_empty());
        self.files = files;
        if self.files.is_empty() && !self.selected_path.is_empty() {
            self.files = vec![json!({ "path": self.selected_path })];
        }
        self.files_revision += 1;
        if !self.selected_path.is_empty() {
            let path = self.selected_path.clone();
            self.select_file(ui, &path);
        }
        self.loading = false;
        self.dirty = true;
    }

    pub fn select_file(&mut self, ui: &UiContext, path: &str) {
        self.selected_path = path.to_owned();
        self.dirty = true;
        if !self.active {
            self.patch_loads_deferred = true;
            return;
        }
        if self.patches.contains_key(path) || self.loading_patches.contains(path) {
            return;
        }
        self.fetch(ui, path);
    }

    /// Loads a file scrolled near the viewport without selecting it.
    pub fn ensure_patch(&mut self, ui: &UiContext, path: &str) {
        if self.patches.contains_key(path) || self.loading_patches.contains(path) {
            return;
        }
        if !self.active {
            self.patch_loads_deferred = true;
            return;
        }
        self.fetch(ui, path);
    }

    fn fetch(&mut self, ui: &UiContext, path: &str) {
        self.loading_patches.insert(path.to_owned());
        if self.patch_errors.remove(path).is_some() {
            self.patch_revision += 1;
        }
        self.dirty = true;
        let request = wire::send(
            &ui.core,
            &self.host,
            "checkout.commits.file_diff.request",
            json!({ "cwd": self.cwd, "sha": self.sha, "path": path }),
        );
        self.pending.insert(
            request,
            Pending::FileDiff {
                path: path.to_owned(),
                generation: self.generation,
                patch_generation: self.patch_generation,
            },
        );
    }

    pub fn process(&mut self, ui: &UiContext, store: &mut GitStore) -> bool {
        for event in &ui.events {
            match event {
                CoreEvent::Connected { host_id, .. } if *host_id == self.host => {
                    self.refresh(ui, store, true);
                }
                CoreEvent::Disconnected { host_id, .. } if *host_id == self.host => {
                    self.dispose(&ui.core, store);
                    self.invalidate_patches();
                    self.loading_patches.clear();
                    self.loading = false;
                    self.stale = true;
                    self.error = Some(t(HOST_DISCONNECTED));
                    self.dirty = true;
                }
                CoreEvent::Response {
                    request_id, result, ..
                } => {
                    if let Some(pending) = self.pending.remove(request_id) {
                        self.on_response(ui, pending, result);
                    }
                }
                _ => {}
            }
        }
        std::mem::take(&mut self.dirty)
    }

    fn on_response(&mut self, ui: &UiContext, pending: Pending, result: &Result<Value, CoreError>) {
        match pending {
            Pending::Status { generation } => {
                if generation != self.generation {
                    return;
                }
                self.dirty = true;
                let status = match wire::git_result(result) {
                    Ok(status) => status,
                    Err(failure) => {
                        self.error = Some(failure.message);
                        self.loading = false;
                        return;
                    }
                };
                let is_git = flag(&status, "isGit");
                self.status = Some(status);
                if !is_git {
                    self.loading = false;
                    return;
                }
                let request = wire::send(
                    &ui.core,
                    &self.host,
                    "checkout.commits.list.request",
                    json!({ "cwd": self.cwd }),
                );
                self.pending
                    .insert(request, Pending::Commits { generation });
            }
            Pending::Commits { generation } => {
                if generation != self.generation {
                    return;
                }
                self.dirty = true;
                match wire::git_result(result) {
                    Ok(payload) => {
                        if let Some(commit) = array(&payload, "commits")
                            .iter()
                            .find(|c| text(c, "sha") == self.sha)
                        {
                            self.finish_commit(
                                ui,
                                Some(text(commit, "subject").to_owned()),
                                array(commit, "files").to_vec(),
                            );
                            return;
                        }
                    }
                    Err(failure) => self.error = Some(failure.message),
                }
                if host::supports(ui, &self.host, "gitLog") {
                    let request = wire::send(
                        &ui.core,
                        &self.host,
                        "checkout.commit.get.request",
                        json!({ "cwd": self.cwd, "sha": self.sha }),
                    );
                    self.pending
                        .insert(request, Pending::CommitGet { generation });
                } else if self.error.is_none() || self.files.is_empty() {
                    self.finish_commit(ui, None, Vec::new());
                } else {
                    self.loading = false;
                }
            }
            Pending::CommitGet { generation } => {
                if generation != self.generation {
                    return;
                }
                self.dirty = true;
                match wire::git_result(result) {
                    Ok(payload) => {
                        let commit = object(&payload, "commit");
                        self.finish_commit(
                            ui,
                            Some(text(commit, "subject").to_owned()),
                            array(commit, "files").to_vec(),
                        );
                    }
                    Err(failure) => {
                        if let Some(error) = self.error.as_mut() {
                            error.push('\n');
                            error.push_str(&failure.message);
                        } else {
                            self.error = Some(failure.message);
                        }
                        if self.files.is_empty() {
                            self.finish_commit(ui, None, Vec::new());
                        } else {
                            self.loading = false;
                        }
                    }
                }
            }
            Pending::FileDiff {
                path,
                generation,
                patch_generation,
            } => self.on_file_diff_response(path, generation, patch_generation, result),
        }
    }

    fn on_file_diff_response(
        &mut self,
        path: String,
        generation: u64,
        patch_generation: u64,
        result: &Result<Value, CoreError>,
    ) {
        if generation != self.generation || patch_generation != self.patch_generation {
            return;
        }
        self.loading_patches.remove(&path);
        match wire::git_result(result) {
            Ok(payload) => {
                let file = object(&payload, "file");
                let patch = if file.is_null() {
                    json!({ "path": path, "hunks": [], "status": "binary" })
                } else {
                    file.clone()
                };
                self.patches.insert(path, patch);
            }
            Err(failure) => {
                self.patch_errors.insert(path, failure.message);
            }
        }
        self.patch_revision += 1;
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_core() -> (psess_gui_core::GuiCore, std::path::PathBuf) {
        use psess_gui_core::{CoreConfig, GuiCore};
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("psess-commit-patch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let core = GuiCore::start(
            CoreConfig {
                state_dir: dir.join("state"),
                daemon_home: Some(dir.join("daemon")),
                default_endpoint: None,
                tailnet_key_store: None,
            },
            Arc::new(|| {}),
        )
        .unwrap();
        (core, dir)
    }

    #[test]
    fn commit_metadata_failure_keeps_the_focused_patch_and_reports_the_error() {
        use std::rc::Rc;

        let (core, dir) = test_core();
        let mut ui = UiContext::new(core.handle());
        let target = PanelTarget::new("commit_diff", "host", "workspace", "/repo")
            .with_id("abcdef")
            .with_data(json!({"focusPath": "working.rs"}));
        for pending in [
            Pending::Commits { generation: 0 },
            Pending::CommitGet { generation: 0 },
        ] {
            let mut controller = DiffController::new(&target, &GitStore::default());
            controller.loading = true;
            controller.on_response(
                &ui,
                pending,
                &Ok(json!({"error": "Commit metadata unavailable"})),
            );
            assert_eq!(
                controller.error.as_deref(),
                Some("Commit metadata unavailable")
            );
            assert!(!controller.loading);
            assert_eq!(controller.files, vec![json!({"path": "working.rs"})]);
            let (_, request) = controller.pending.drain().next().unwrap();
            let patch = json!({"path": "working.rs", "status": "modified", "hunks": []});
            controller.on_response(&ui, request, &Ok(json!({"file": patch.clone()})));
            assert_eq!(controller.patches.get("working.rs"), Some(&patch));
        }

        Rc::make_mut(&mut ui.server_infos)
            .insert("host".into(), json!({"features": {"gitLog": true}}));
        let mut controller = DiffController::new(&target, &GitStore::default());
        controller.on_response(
            &ui,
            Pending::Commits { generation: 0 },
            &Ok(json!({"error": "Commit list unavailable"})),
        );
        let (_, request) = controller.pending.drain().next().unwrap();
        let files = vec![json!({"path": "working.rs"}), json!({"path": "another.rs"})];
        controller.on_response(
            &ui,
            request,
            &Ok(json!({"commit": {"subject": "Valid commit", "files": files}})),
        );
        assert_eq!(controller.subject.as_deref(), Some("Valid commit"));
        assert_eq!(controller.files, files);
        assert_eq!(controller.error.as_deref(), Some("Commit list unavailable"));

        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_patch_from_before_hide_cannot_replace_a_resumed_request() {
        let target = PanelTarget::new("commit_diff", "host", "workspace", "/repo");
        let mut store = GitStore::default();
        let mut controller = DiffController::new(&target, &store);
        let (core, dir) = test_core();
        let mut ui = UiContext::new(core.handle());
        controller.select_file(&ui, "file.rs");
        let previous = controller.pending.keys().next().unwrap().clone();
        controller.suspend(&ui.core, &mut store);
        controller.ensure_patch(&ui, "other.rs");
        assert!(controller.pending.is_empty());
        controller.resume(&ui, &mut store);
        controller.ensure_patch(&ui, "file.rs");
        ui.events.push(CoreEvent::Response {
            host_id: "host".into(),
            request_id: previous,
            result: Ok(json!({"file":{"status":"binary"}})),
        });
        controller.process(&ui, &mut store);
        assert_eq!(controller.selected_path, "file.rs");
        assert!(controller.loading_patches.contains("file.rs"));
        assert!(!controller.patches.contains_key("file.rs"));
        controller.dispose(&ui.core, &mut store);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn patch_arrivals_and_errors_revise_layout_without_invalidating_other_pending_patches() {
        let target = PanelTarget::new("diff", "host", "workspace", "/repo");
        let mut controller = DiffController::new(&target, &GitStore::default());
        let generation = controller.generation;
        let patch_generation = controller.patch_generation;
        let patch = Ok(json!({ "file": { "status": "modified", "hunks": [] } }));

        controller.on_file_diff_response("a".into(), generation, patch_generation, &patch);
        assert_eq!(controller.patch_revision, 1);
        assert!(controller.patches.contains_key("a"));
        controller.on_file_diff_response(
            "b".into(),
            generation,
            patch_generation,
            &Ok(json!({ "error": "patch failed" })),
        );
        assert_eq!(controller.patch_revision, 2);
        assert_eq!(controller.patch_errors["b"], "patch failed");
        controller.on_file_diff_response("c".into(), generation, patch_generation, &patch);
        assert_eq!(controller.patch_revision, 3);
        assert!(controller.patches.contains_key("c"));

        controller.invalidate_patches();
        controller.on_file_diff_response("d".into(), generation, patch_generation, &patch);
        assert_eq!(controller.patch_revision, 4);
        assert!(!controller.patches.contains_key("d"));
    }
}
