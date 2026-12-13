use super::{Releases, Screen};
use crate::common::{json as j, paint::rect, tr, tr_args};
use crate::shell::{
    sheets::{Field, action_label, hint, separator},
    ui::Ui,
};
use makepad_widgets::{Cx2d, Scope};
use serde_json::Value;

pub(super) struct Body<'a, 'b, 'c, 'd> {
    pub(super) cx: &'a mut Cx2d<'c, 'd>,
    pub(super) ui: &'a mut Ui<'b>,
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) w: f64,
    pub(super) active: bool,
}

fn status(item: &Value) -> &str {
    j::text_or(item, "conclusion", j::text(item, "status"))
}

fn run_label(item: &Value) -> String {
    format!(
        "{} · {} · #{}\n{} · {}",
        j::text(item, "name"),
        status(item),
        item["id"],
        j::text(item, "branch"),
        j::text(item, "updated")
    )
}

impl Body<'_, '_, '_, '_> {
    fn note(&mut self, text: &str, error: bool) {
        self.y += hint(self.ui, self.cx, self.x, self.y, self.w, text, error);
    }

    fn divider(&mut self) {
        self.y += separator(self.ui, self.cx, self.x, self.y, self.w);
    }

    fn action(&mut self, id: &str, icon: &str, label: &str) {
        self.y += action_label(
            self.ui,
            self.cx,
            rect(self.x, self.y, self.w, 0.0),
            self.active.then_some(id),
            label,
            Some(icon),
            false,
            None,
        )
        .size
        .y;
    }

    fn field(&mut self, scope: &mut Scope, field: &mut Field, label: &str, multiline: bool) {
        self.note(label, false);
        let spec = self.ui.body();
        let line = self.ui.painter.line_height(self.cx, spec);
        let height = if multiline {
            (line * 6.0 + 20.0).max(136.0)
        } else {
            (line + 18.0).max(44.0)
        };
        field.set_read_only(self.cx, !self.active);
        field.draw(
            self.cx,
            scope,
            rect(self.x + 6.0, self.y, self.w - 12.0, height),
        );
        self.y += height + 4.0;
    }

    fn drafts(&mut self) {
        self.note(&tr("releaseDesk.draftScope"), false);
        for (id, provider) in [("omp", "OMP"), ("codex", "Codex"), ("claude", "Claude")] {
            self.action(
                id,
                "bot",
                &tr_args("releaseDesk.draft", &[("provider", provider)]),
            );
        }
    }

    fn home(&mut self, desk: &Releases) {
        let facts = &desk.checkout;
        self.note(&desk.location, false);
        self.action("inspect", "refresh-cw", &tr("releaseDesk.refresh"));
        if facts.is_null() {
            return;
        }
        let branch = j::text(facts, "branch");
        let dirty = facts["dirty"] == true;
        let version = j::text_or(facts, "version", "—");
        self.note(
            &format!(
                "{} · {}\n{}\n{} · {}",
                j::text(facts, "repo"),
                if branch.is_empty() { "HEAD" } else { branch },
                j::text(facts, "sha"),
                version,
                tr(if dirty {
                    "releaseDesk.dirty"
                } else {
                    "releaseDesk.clean"
                })
            ),
            false,
        );
        let remote = facts["repo"].is_string();
        if remote {
            self.action("runs", "activity", &tr("releaseDesk.runs"));
            self.action("history", "package", &tr("releaseDesk.versions"));
        } else {
            self.note(&tr("releaseDesk.noOrigin"), true);
        }
        self.divider();
        self.action("prepare", "file-text", &tr("releaseDesk.prepare"));
        self.action("commit", "check", &tr("releaseDesk.commit"));
        if remote {
            if !branch.is_empty() {
                self.action("push", "arrow-up", &tr("releaseDesk.push"));
            }
            self.action("workflows", "rocket", &tr("releaseDesk.workflows"));
        }
        self.note(&tr("releaseDesk.scope"), false);
    }

    fn run(&mut self, desk: &Releases) {
        let data = &desk.detail;
        let run = &data["run"];
        self.note(
            &format!(
                "{}\n{} · {}",
                run_label(run),
                j::text(run, "event"),
                j::text(run, "sha")
            ),
            false,
        );
        self.action("run", "refresh-cw", &tr("releaseDesk.refresh"));
        if run["status"] != "completed" {
            if desk.error.is_none() {
                self.note(&tr("releaseDesk.live"), false);
            }
        } else if run["conclusion"] == "failure" {
            self.action("retry", "rotate-ccw", &tr("releaseDesk.retry"));
        }
        let jobs = j::array(data, "jobs");
        let done = jobs
            .iter()
            .filter(|job| job["status"] == "completed")
            .count();
        self.note(
            &tr_args(
                "releaseDesk.progress",
                &[
                    ("done", &done.to_string()),
                    ("total", &data["count"].to_string()),
                ],
            ),
            false,
        );
        if jobs.len() < data["count"].as_u64().unwrap_or_default() as usize {
            self.note(&tr("releaseDesk.limit"), false);
        }
        for (i, job) in jobs.iter().enumerate() {
            let mut label = format!(
                "{} · {} · {}/{}",
                j::text(job, "name"),
                status(job),
                job["done"],
                job["total"]
            );
            if let Some(step) = job["step"].as_str() {
                label.push_str(&format!("\n{step}"));
            }
            if job["conclusion"] == "failure" {
                self.action(
                    &format!("job:{i}"),
                    "terminal",
                    &format!("{label}\n{}", tr("releaseDesk.logs")),
                );
            } else {
                self.note(&label, false);
            }
        }
        self.assets(data, &desk.verification);
    }

    fn assets(&mut self, data: &Value, verification: &Value) {
        self.divider();
        self.note(&tr("releaseDesk.assets"), false);
        let assets = j::array(data, "assets");
        if assets.is_empty() {
            self.note(&tr("releaseDesk.empty"), false);
            return;
        }
        self.note(&tr("releaseDesk.hashScope"), false);
        if !verification.is_null() {
            let matched = verification["verified"] == true;
            self.note(
                &format!(
                    "{} · {}\n{}\n{}",
                    tr(if matched {
                        "releaseDesk.verified"
                    } else {
                        "releaseDesk.mismatch"
                    }),
                    j::text(verification, "name"),
                    j::text(verification, "expected"),
                    j::text(verification, "actual")
                ),
                !matched,
            );
        }
        if data["assetCount"]
            .as_u64()
            .is_some_and(|n| n > assets.len() as u64)
        {
            self.note(&tr("releaseDesk.limit"), false);
        }
        for (i, asset) in assets.iter().enumerate() {
            let name = format!(
                "{} · #{} · {} B",
                j::text(asset, "name"),
                asset["id"],
                asset["bytes"]
            );
            if asset["verifiable"] == true {
                self.action(
                    &format!("asset:{i}"),
                    "check",
                    &format!("{}\n{name}", tr("releaseDesk.verify")),
                );
            } else {
                self.note(&format!("{name}\n{}", tr("releaseDesk.unavailable")), false);
            }
        }
    }

    fn versions(&mut self, desk: &Releases, comparing: Option<usize>) {
        let rows = j::array(&desk.versions, "releases");
        if rows.is_empty() {
            self.note(&tr("releaseDesk.empty"), false);
            return;
        }
        if let Some(i) = comparing {
            self.note(
                &tr_args("releaseDesk.base", &[("head", j::text(&rows[i], "tag"))]),
                false,
            );
        } else {
            self.action("history", "refresh-cw", &tr("releaseDesk.refresh"));
        }
        for (i, release) in rows.iter().enumerate() {
            if comparing == Some(i) {
                continue;
            }
            let key = if comparing.is_some() {
                "base"
            } else {
                "release"
            };
            let status = if release["draft"] == true {
                tr("releaseDesk.unpublished")
            } else if release["pre"] == true {
                tr("releaseDesk.prerelease")
            } else {
                tr("releaseDesk.stable")
            };
            self.action(
                &format!("{key}:{i}"),
                "package",
                &format!(
                    "{} · {status}\n{}",
                    j::text(release, "tag"),
                    j::text(release, "published")
                ),
            );
        }
    }

    fn prepare(&mut self, desk: &mut Releases, scope: &mut Scope) {
        self.field(scope, &mut desk.version, &tr("releaseDesk.version"), false);
        if let Some(v) = desk.checkout["version"].as_str() {
            self.action(
                "current",
                "history",
                &tr_args("releaseDesk.current", &[("version", v)]),
            );
        }
        self.action("generate", "file-text", &tr("releaseDesk.generate"));
        if desk.generated.is_null() {
            return;
        }
        self.note(
            &tr_args(
                "releaseDesk.noteScope",
                &[("tag", j::text_or(&desk.generated, "base", "—"))],
            ),
            false,
        );
        self.field(scope, &mut desk.notes, &tr("releaseDesk.notes"), true);
        self.drafts();
        if desk.checkout["repo"].is_string() {
            self.divider();
            self.note(&tr("releaseDesk.tagScope"), false);
            self.action("tag", "arrow-up", &tr("releaseDesk.tag"));
            if desk.checkout["native"] == true {
                self.note(&tr("releaseDesk.native"), false);
                self.action("workflows", "rocket", &tr("releaseDesk.workflows"));
            } else {
                self.action("publish", "rocket", &tr("releaseDesk.publishPreview"));
            }
        }
    }

    fn commit(&mut self, desk: &mut Releases, scope: &mut Scope) {
        self.note(&tr("releaseDesk.commitScope"), false);
        let paths = j::array(&desk.checkout, "files");
        if paths.is_empty() {
            self.note(&tr("releaseDesk.noFiles"), false);
            return;
        }
        self.field(scope, &mut desk.message, &tr("releaseDesk.message"), false);
        if !desk.selected.is_empty() {
            self.action(
                "commitSelected",
                "check",
                &tr_args(
                    "releaseDesk.commitCount",
                    &[("count", &desk.selected.len().to_string())],
                ),
            );
        }
        for (i, path) in paths.iter().enumerate() {
            let icon = if desk.selected.contains(&i) {
                "check"
            } else {
                "file-text"
            };
            self.action(
                &format!("file:{i}"),
                icon,
                path.as_str().unwrap_or_default(),
            );
        }
        if j::int(&desk.checkout, "eligible", 0) > paths.len() as i64 {
            self.note(&tr("releaseDesk.fileLimit"), false);
        }
    }

    fn dispatch(&mut self, desk: &mut Releases, scope: &mut Scope) {
        self.note(j::text(&desk.workflow, "workflow"), false);
        let native = desk.workflow["native"] == true;
        self.note(
            &tr(if native {
                "releaseDesk.native"
            } else {
                "releaseDesk.dispatchScope"
            }),
            false,
        );
        let mut publish = false;
        for (i, field) in desk.inputs.iter_mut().enumerate() {
            if field.name == "publish" {
                publish = true;
                continue;
            }
            let label = format!("{}{}", field.name, if field.required { " *" } else { "" });
            if field.choices.is_empty() {
                self.field(scope, &mut field.value, &label, false);
            } else {
                self.action(
                    &format!("choose:{i}"),
                    "chevron-right",
                    &format!("{label} · {}", field.value.text()),
                );
            }
        }
        self.divider();
        self.action(
            "dispatch",
            "play",
            &tr(if publish {
                "releaseDesk.buildPreview"
            } else {
                "releaseDesk.dispatchPreview"
            }),
        );
        if publish {
            self.action(
                "dispatchPublish",
                "rocket",
                &tr("releaseDesk.publishPreview"),
            );
        }
    }

    pub(super) fn draw(&mut self, desk: &mut Releases, scope: &mut Scope) {
        if let Some(error) = &desk.error {
            self.note(error, true);
        }
        if desk.pending {
            self.note(&tr("work.loading"), false);
        }
        match desk.screen {
            Screen::Home => self.home(desk),
            Screen::Recovery => {
                self.note(&desk.location, false);
                self.action("inspect", "refresh-cw", &tr("releaseDesk.refresh"));
            }
            Screen::Runs => {
                self.action("runs", "refresh-cw", &tr("releaseDesk.refresh"));
                let rows = j::array(&desk.runs, "runs");
                if rows.is_empty() {
                    self.note(&tr("releaseDesk.empty"), false);
                }
                if desk.error.is_none() {
                    self.note(&tr("releaseDesk.live"), false);
                }
                for (i, run) in rows.iter().enumerate() {
                    self.action(&format!("run:{i}"), "activity", &run_label(run));
                }
            }
            Screen::Run => self.run(desk),
            Screen::Logs => {
                self.note(
                    &format!("{} · #{}", j::text(&desk.logs, "name"), desk.logs["job"]),
                    false,
                );
                self.note(&tr("releaseDesk.filtered"), false);
                let lines = j::array(&desk.logs, "diagnostics");
                if lines.is_empty() {
                    self.note(&tr("releaseDesk.noLogs"), true);
                } else {
                    if desk.studio {
                        self.action("diagnose", "file-text", &tr("impact.newCard"));
                    }
                    self.drafts();
                    self.divider();
                    for line in lines.iter().filter_map(Value::as_str) {
                        self.note(line, false);
                    }
                }
            }
            Screen::Versions => self.versions(desk, None),
            Screen::Assets(i) => {
                self.note(j::text(desk.release(i), "tag"), false);
                if j::array(&desk.versions, "releases").len() > 1 {
                    self.action("compare", "git-branch", &tr("releaseDesk.compare"));
                }
                self.assets(desk.release(i), &desk.verification);
            }
            Screen::Compare(i) => self.versions(desk, Some(i)),
            Screen::Difference(_) => {
                let data = &desk.difference;
                self.note(
                    &format!("{} → {}", j::text(data, "base"), j::text(data, "head")),
                    false,
                );
                self.note(
                    &tr_args(
                        "releaseDesk.diff",
                        &[
                            ("ahead", &data["ahead"].to_string()),
                            ("behind", &data["behind"].to_string()),
                        ],
                    ),
                    false,
                );
                for subject in j::array(data, "changes").iter().filter_map(Value::as_str) {
                    self.note(subject, false);
                }
            }
            Screen::Prepare => self.prepare(desk, scope),
            Screen::Commit => self.commit(desk, scope),
            Screen::Workflows => {
                self.note(&tr("releaseDesk.manual"), false);
                let entries = j::array(&desk.checkout, "workflows");
                if entries.is_empty() {
                    self.note(&tr("releaseDesk.empty"), false);
                }
                for (i, workflow) in entries.iter().enumerate() {
                    self.action(
                        &format!("workflow:{i}"),
                        "play",
                        workflow.as_str().unwrap_or_default(),
                    );
                }
            }
            Screen::Dispatch => self.dispatch(desk, scope),
            Screen::Options(i) => {
                let field = &desk.inputs[i];
                let current = field.value.text();
                self.note(&field.name, false);
                for (index, option) in field.choices.iter().enumerate() {
                    let icon = if option == &current {
                        "check"
                    } else {
                        "chevron-right"
                    };
                    self.action(&format!("option:{index}"), icon, option);
                }
            }
        }
    }
}
