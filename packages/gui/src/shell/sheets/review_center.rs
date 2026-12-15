//! Completion evidence is a point-in-time read, not a verdict inferred from chat text.

use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreHandle};
use serde_json::{Value, json};

use super::desk::binding::Session;
use super::handoff::{Destination, ModelPicker, destinations, reviewed_draft};
use super::inbox::{action, open_destination, session_owner, tail};
use super::{Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, hint, separator};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args};
use crate::features::git::{pull_request as pr, wire};
use crate::shell::{PsessShell, response_message, ui::Ui};

const FILES: usize = 32;
const MODEL_ROWS: usize = 30;

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = session_owner(&ui.state, &target)
        .and_then(|(host, agent)| Session::capture(host, &target, agent))
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut ops = SheetOps::new(ui);
    let mut review = Review::new(target, owner);
    review.load(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(review));
    apply_ops(shell, cx, ui, ops, Some(id));
}

pub(super) struct Observation(pub(super) CoreHandle, pub(super) String);
impl Drop for Observation {
    fn drop(&mut self) {
        self.0.cancel_request(&self.1);
    }
}

/// Evidence sheets need a single summary, not a reconnecting diff stream.
/// The core also handles the one-shot read on legacy hosts.
pub(super) fn request_diff(target: &PanelTarget, ops: &mut SheetOps) -> Observation {
    let id = ops.request(
        &target.server_id,
        json!({"type":"checkout.diff.get.request", "cwd":target.cwd,
            "compare":{"mode":"uncommitted", "detail":"summary", "ignoreWhitespace":false}}),
        "checkout.diff.get.response",
        "diff",
    );
    Observation(ops.core.clone(), id)
}

#[derive(Default)]
pub(super) struct Evidence {
    pub(super) summary: String,
    pub(super) problems: bool,
}

impl Evidence {
    fn info(summary: String) -> Self {
        Self {
            summary,
            problems: false,
        }
    }
    fn failed(summary: String) -> Self {
        Self {
            summary,
            problems: true,
        }
    }
}

fn model_name(reference: &str) -> &str {
    reference.rsplit('/').next().unwrap_or(reference).trim()
}

pub(super) fn independent(choices: &[Destination], source: &str) -> Option<usize> {
    if model_name(source).is_empty() {
        return None;
    }
    let distinct = |c: &Destination| !model_name(&c.model).eq_ignore_ascii_case(model_name(source));
    let first = choices.iter().position(distinct)?;
    choices
        .iter()
        .position(|c| c.provider == choices[first].provider && c.is_default && distinct(c))
        .or(Some(first))
}

fn quoted_path(path: &str) -> String {
    let end = path.floor_char_boundary(240.min(path.len()));
    let mut quoted = json!(&path[..end]).to_string();
    if end < path.len() {
        quoted.push('…');
    }
    quoted
}

pub(super) fn diff_evidence(payload: &Value) -> Evidence {
    if payload["diffTooLarge"] == true {
        return Evidence::failed(tr("reviewCenter.large"));
    }
    let Some(files) = payload["files"].as_array() else {
        return Evidence::failed(tr("reviewCenter.unknown"));
    };
    if files.is_empty() {
        return Evidence::info(tr("reviewCenter.clean"));
    }
    let untracked = files.iter().filter(|f| f["untracked"] == true).count();
    let mut lines = tr_args(
        "reviewCenter.files",
        &[
            ("count", &files.len().to_string()),
            ("untracked", &untracked.to_string()),
        ],
    );
    for file in files.iter().take(FILES) {
        // Paths are data. Escape newlines and quotes before adding them to the review draft.
        lines.push('\n');
        lines.push_str(&quoted_path(j::text(file, "path")));
    }
    if files.len() > FILES {
        lines.push_str(&format!("\n+{}", files.len() - FILES));
    }
    Evidence::info(lines)
}

pub(super) fn ci_evidence(status: &Value) -> Evidence {
    let checks = pr::pull_request_checks(status);
    if checks.is_empty() {
        return Evidence::info(tr("reviewCenter.noChecks"));
    }
    let (mut passed, mut failures, mut pending) = (0, 0, 0);
    for check in &checks {
        match pr::classify_check(check) {
            pr::Check::Success => passed += 1,
            pr::Check::Failure | pr::Check::ActionRequired | pr::Check::Warning => failures += 1,
            pr::Check::Pending | pr::Check::Manual => pending += 1,
            pr::Check::Ignored => (),
        }
    }
    let skipped = checks.len() - passed - failures - pending;
    Evidence {
        summary: tr_args(
            "reviewCenter.checks",
            &[
                ("passed", &passed.to_string()),
                ("failed", &failures.to_string()),
                ("pending", &pending.to_string()),
                ("skipped", &skipped.to_string()),
            ],
        ),
        problems: failures > 0,
    }
}

fn thread_evidence(payload: &Value, number: i64) -> Evidence {
    if payload["prNumber"] != number || !payload["items"].is_array() || payload["success"] == false
    {
        return Evidence::failed(tr("reviewCenter.unknown"));
    }
    let timeline = pr::build_timeline(j::array(payload, "items"));
    let mut open = 0;
    let mut unknown = 0;
    let mut locations = String::new();
    for entry in &timeline {
        let threads = match entry {
            pr::Entry::Thread(t) => std::slice::from_ref(t),
            pr::Entry::Review { threads, .. } => threads.as_slice(),
            pr::Entry::Single(_) => continue,
        };
        for thread in threads {
            match thread.is_resolved {
                Some(true) => (),
                None => unknown += 1,
                Some(false) => {
                    open += 1;
                    if open <= 6 {
                        locations.push('\n');
                        locations.push_str(&quoted_path(&pr::thread_path(&thread.location)));
                    }
                }
            }
        }
    }
    let text = tr_args(
        "reviewCenter.threads",
        &[
            ("open", &open.to_string()),
            ("unknown", &unknown.to_string()),
        ],
    );
    Evidence {
        summary: text + &locations,
        problems: open > 0,
    }
}

/// Identify a check by its executable and subcommand, never by a substring of an echo,
/// an assistant message or the text of a shell script. Do not include arguments/secrets.
fn check_name(command: &str) -> Option<String> {
    if command.contains([';', '|', '&', '\n', '\r', '`', '$', '>', '<', '(', ')']) {
        return None;
    }
    let mut words = command.split_whitespace();
    let executable = words.next()?.rsplit(['/', '\\']).next()?;
    let mut sub = words.next().unwrap_or_default();
    if matches!(executable, "npm" | "pnpm" | "yarn" | "bun") && sub == "run" {
        sub = words.next()?;
    }
    match (executable, sub) {
        ("pytest" | "vitest" | "jest" | "ruff" | "eslint" | "mypy" | "cargo-nextest", _) => {
            Some(executable.to_owned())
        }
        ("python" | "python3", "-m") => match words.next()? {
            name @ ("pytest" | "unittest") => Some(name.to_owned()),
            _ => None,
        },
        (
            "cargo" | "go" | "bun" | "deno" | "npm" | "pnpm" | "yarn" | "make" | "dotnet"
            | "gradle" | "gradlew" | "mvn" | "swift",
            "test" | "check" | "clippy" | "lint" | "typecheck" | "vet" | "verify",
        ) => Some(format!("{executable} {sub}")),
        _ => None,
    }
}

fn checks_in_session(payload: &Value) -> Evidence {
    let mut evidence = Evidence::default();
    let mut count = 0;
    for row in j::array(payload, "entries").iter().rev() {
        let item = &row["item"];
        let detail = &item["detail"];
        if item["type"] != "tool_call" || detail["type"] != "shell" {
            continue;
        }
        let Some(name) = check_name(j::text(detail, "command")) else {
            continue;
        };
        let status = match (j::text(item, "status"), detail["exitCode"].as_i64()) {
            ("failed", _) => {
                evidence.problems = true;
                tr("jobHistory.failed")
            }
            ("canceled" | "cancelled", _) => tr("jobHistory.canceled"),
            ("completed", Some(code)) => {
                evidence.problems |= code != 0;
                tr_args("jobHistory.exitCode", &[("code", &code.to_string())])
            }
            ("running", _) => tr("jobHistory.running"),
            _ => tr("reviewCenter.noExit"),
        };
        if count > 0 {
            evidence.summary.push('\n');
        }
        evidence.summary.push_str(&format!("{name} · {status}"));
        count += 1;
        if count == 6 {
            break;
        }
    }
    if count == 0 {
        evidence.summary = tr("reviewCenter.noCommands");
    }
    evidence
}

struct Review {
    target: PanelTarget,
    owner: Session,
    studio: bool,
    source_model: String,
    observation: Option<Observation>,
    branch: Option<Evidence>,
    diff: Option<Evidence>,
    commands: Option<Evidence>,
    ci: Option<Evidence>,
    threads: Option<Evidence>,
    pr: Option<i64>,
    picker: ModelPicker,
    catalog: Option<String>,
    choosing: bool,
    search: Field,
    query: String,
}

impl Review {
    fn new(target: PanelTarget, owner: Session) -> Self {
        Self {
            target,
            owner,
            studio: false,
            source_model: String::new(),
            observation: None,
            branch: None,
            diff: None,
            commands: None,
            ci: None,
            threads: None,
            pr: None,
            picker: ModelPicker::default(),
            catalog: None,
            choosing: false,
            search: Field::new("", &tr("modelSelector.searchAllPlaceholder")),
            query: String::new(),
        }
    }

    fn refresh(&mut self) {
        // Refresh is offered only after every read (including the one-shot diff) settled.
        self.picker.refresh();
        self.branch = None;
        self.diff = None;
        self.commands = None;
        self.ci = None;
        self.threads = None;
        self.pr = None;
        self.catalog = None;
    }

    fn load(&mut self, ops: &mut SheetOps) {
        let t = &self.target;
        if let Some((_, a)) = self.owner.live(&ops.state, t) {
            self.source_model =
                j::text_or(&a["runtimeInfo"], "model", j::text(a, "model")).to_owned();
        }
        if !tail(ops, t, 80, "commands") {
            self.commands = Some(Evidence::info(tr("reviewCenter.unknown")));
        }
        ops.request(
            &t.server_id,
            json!({"type":"get_providers_snapshot_request","cwd":t.cwd}),
            "get_providers_snapshot_response",
            "catalog",
        );
        if t.cwd.is_empty() {
            self.no_repository(tr("reviewCenter.noGit"));
            return;
        }
        ops.request(
            &t.server_id,
            json!({"type":"checkout_status_request", "cwd":t.cwd}),
            "checkout_status_response",
            "branch",
        );
    }

    fn no_repository(&mut self, reason: String) {
        self.branch = Some(Evidence::failed(reason));
        self.diff = Some(Evidence::info(tr("reviewCenter.unknown")));
        self.ci = Some(Evidence::info(tr("reviewCenter.unknown")));
        self.threads = Some(Evidence::info(tr("reviewCenter.unknown")));
    }

    fn load_checkout(&mut self, payload: &Value, ops: &mut SheetOps) {
        if payload["isGit"] != true {
            self.no_repository(tr("reviewCenter.noGit"));
            return;
        }
        let t = &self.target;
        self.branch = Some(Evidence::info(quoted_path(j::text_or(
            payload,
            "currentBranch",
            "HEAD",
        ))));
        self.observation = Some(request_diff(t, ops));
        if payload["hasRemote"] == false {
            self.no_pr(tr("reviewCenter.noRemote"));
        } else {
            ops.request(
                &t.server_id,
                json!({"type":"checkout_pr_status_request", "cwd":t.cwd}),
                "checkout_pr_status_response",
                "pr",
            );
        }
    }

    fn no_pr(&mut self, message: String) {
        self.ci = Some(Evidence::info(message));
        self.threads = Some(Evidence::info(tr("reviewCenter.unknown")));
    }

    fn load_pr(&mut self, payload: &Value, ops: &mut SheetOps) {
        let status = &payload["status"];
        let Some(number) = pr::pull_request_number(status) else {
            self.no_pr(tr(
                if payload["authState"] == "authenticated"
                    || payload["githubFeaturesEnabled"] == true
                {
                    "reviewCenter.noPr"
                } else {
                    "reviewCenter.unknown"
                },
            ));
            return;
        };
        self.pr = Some(number);
        self.ci = Some(ci_evidence(status));
        let owner = j::text(status, "repoOwner");
        let name = j::text(status, "repoName");
        if owner.is_empty() || name.is_empty() || payload["githubFeaturesEnabled"] == false {
            self.threads = Some(Evidence::info(tr("reviewCenter.unknown")));
            return;
        }
        ops.request(
            &self.target.server_id,
            json!({"type":"pull_request_timeline_request", "cwd":self.target.cwd,
            "prNumber":number,"repoOwner":owner,"repoName":name}),
            "pull_request_timeline_response",
            "threads",
        );
    }

    fn ready(&self) -> bool {
        self.branch.is_some()
            && self.ci.is_some()
            && self.threads.is_some()
            && self.commands.is_some()
            && self.diff.is_some()
            && self.catalog.is_some()
    }

    fn sections(&self) -> [(&'static str, Option<&Evidence>); 5] {
        [
            ("reviewCenter.branch", self.branch.as_ref()),
            ("reviewCenter.changes", self.diff.as_ref()),
            ("reviewCenter.local", self.commands.as_ref()),
            ("reviewCenter.ci", self.ci.as_ref()),
            ("reviewCenter.comments", self.threads.as_ref()),
        ]
    }

    fn draft(&self) -> String {
        let mut prompt = tr("reviewCenter.prompt");
        if let Some(number) = self.pr {
            prompt.push_str(&format!("\nPR #{number}"));
        }
        for (label, evidence) in self.sections() {
            if let Some(item) = evidence {
                prompt.push_str(&format!("\n\n{}\n{}", tr(label), item.summary));
            }
        }
        prompt
    }
}

impl Sheet for Review {
    fn sync(&mut self, _: &PsessShell, state: &psess_gui_core::CoreState) {
        self.studio = super::impact::available(state, &self.target);
    }

    fn title(&self) -> String {
        tr(if self.choosing {
            "reviewCenter.reviewer"
        } else {
            "work.review"
        })
    }
    fn max_width(&self) -> f64 {
        680.0
    }
    fn can_go_back(&self) -> bool {
        self.choosing
    }
    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        scope: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        _: bool,
    ) -> f64 {
        let mut top = y;
        if self.choosing {
            self.search.draw(cx, scope, rect(x, y, w, 44.0));
            top += 48.0;
            let mut results = self.picker.choices.iter().enumerate().filter(|(_, c)| {
                self.query.is_empty()
                    || [&c.label, &c.provider_label, &c.model]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&self.query))
            });
            for (index, c) in results.by_ref().take(MODEL_ROWS) {
                let label = format!("{} · {} · {}", c.provider_label, c.label, c.model);
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &self.picker.row_id(index),
                    if self.picker.selected == Some(index) {
                        "check"
                    } else {
                        "bot"
                    },
                    &label,
                );
            }
            if results.next().is_some() {
                top += hint(ui, cx, x, top, w, &tr("handoff.searchMore"), false);
            }
            if top == y + 48.0 {
                top += hint(ui, cx, x, top, w, &tr("handoff.noModels"), false);
            }
            return top - y;
        }
        let path = format!("{} · {}", self.target.server_id, self.target.cwd);
        top += hint(ui, cx, x, top, w, &path, false);
        if self.studio {
            top += action(ui, cx, x, top, w, "impact", "search", &tr("desk.impact"));
        }
        let source = if self.source_model.is_empty() {
            tr("reviewCenter.unknown")
        } else {
            self.source_model.clone()
        };
        top += hint(
            ui,
            cx,
            x,
            top,
            w,
            &format!("{} · {source}", tr("reviewCenter.author")),
            false,
        );
        if !self.picker.choices.is_empty() {
            let label = self
                .picker
                .current()
                .map(|choice| format!("{} · {}", choice.provider_label, choice.label))
                .unwrap_or_else(|| tr("reviewCenter.reviewer"));
            top += action(ui, cx, x, top, w, "choose", "bot", &label);
            if self.source_model.is_empty()
                || self.picker.current().is_none_or(|choice| {
                    model_name(&choice.model).eq_ignore_ascii_case(model_name(&self.source_model))
                })
            {
                top += hint(ui, cx, x, top, w, &tr("reviewCenter.noAlternate"), false);
            }
        } else if let Some(error) = &self.catalog {
            top += hint(ui, cx, x, top, w, error, true);
        }
        top += hint(ui, cx, x, top, w, &tr("reviewCenter.scope"), false);
        if self.ready() {
            if self.picker.current().is_some()
                && self.branch.as_ref().is_some_and(|item| !item.problems)
            {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    "draft",
                    "file-text",
                    &tr("reviewCenter.draft"),
                );
            }
            top += action(
                ui,
                cx,
                x,
                top,
                w,
                "refresh",
                "refresh-cw",
                &tr("reviewCenter.refresh"),
            );
        }
        for (key, evidence) in self.sections() {
            top += separator(ui, cx, x, top, w);
            let mut label = tr(key);
            if key == "reviewCenter.ci"
                && let Some(pr) = self.pr
            {
                label.push_str(&format!(" · PR #{pr}"));
            }
            let body = ui.body();
            let h = ui.painter.line_height(cx, body) + 4.0;
            ui.text(cx, rect(x + 12.0, top, w - 24.0, h), body, &label);
            top += h;
            if let Some(e) = evidence {
                top += hint(ui, cx, x, top, w, &e.summary, e.problems);
            } else {
                top += hint(ui, cx, x, top, w, &tr("work.loading"), false);
            }
        }
        top - y
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.choosing
            && let Some(FieldEvent::Changed(text) | FieldEvent::Returned(text)) =
                self.search.handle_event(cx, event, scope)
        {
            self.query = text.trim().to_lowercase();
        }
        SheetFlow::Stay
    }
    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        match id {
            "impact" if self.studio => super::desk::launch(ops, self.target.clone(), "impact"),
            "choose" => {
                self.choosing = true;
                self.search.focus(cx);
            }
            "sheet:back" => self.choosing = false,
            "refresh" | "draft" if self.ready() => {
                let t = &self.target;
                if self.owner.live(&ops.state, t).is_none() {
                    ops.toast(tr("work.unavailable"), true);
                    return SheetFlow::Close;
                }
                if id == "refresh" {
                    self.refresh();
                    self.load(ops);
                    return SheetFlow::Stay;
                }
                if let Some(c) = self.picker.current()
                    && self.branch.as_ref().is_some_and(|item| !item.problems)
                {
                    let draft = reviewed_draft(
                        t,
                        tr("work.review"),
                        self.draft(),
                        &c.provider,
                        Some(&c.model),
                    );
                    open_destination(ops, draft);
                    return SheetFlow::Close;
                }
            }
            _ if self.choosing && self.picker.choose(id) => self.choosing = false,
            _ => (),
        }
        SheetFlow::Stay
    }
    fn on_response(
        &mut self,
        _: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag == "diff" {
            self.observation = None;
        }
        let error = response_message(result)
            .or_else(|| result.as_ref().ok().and_then(wire::payload_error))
            .or_else(|| {
                let payload = result.as_ref().ok()?;
                let wrong_session =
                    tag == "commands" && payload["agentId"].as_str() != self.target.id.as_deref();
                let wrong_directory = payload
                    .get("cwd")
                    .is_some_and(|cwd| cwd != &self.target.cwd);
                (wrong_session
                    || wrong_directory
                    || self.owner.live(&ops.state, &self.target).is_none())
                .then(|| tr("work.unavailable"))
            });
        if let Some(error) = error {
            // Diagnostics are local; a new reviewer may use a different host account.
            let unknown = tr("reviewCenter.unknown");
            if !matches!(tag, "branch" | "catalog") {
                ops.toast(error.clone(), true);
            }
            match tag {
                "branch" => self.no_repository(error),
                "catalog" => self.catalog = Some(error),
                "commands" => self.commands = Some(Evidence::failed(unknown)),
                "diff" => self.diff = Some(Evidence::failed(unknown)),
                "pr" => self.no_pr(unknown),
                "threads" => self.threads = Some(Evidence::failed(unknown)),
                _ => (),
            }
        } else if let Ok(payload) = result {
            match tag {
                "branch" => self.load_checkout(payload, ops),
                "catalog" => {
                    self.picker.loaded(destinations(payload), |choices| {
                        independent(choices, &self.source_model)
                    });
                    self.catalog = Some(if self.picker.choices.is_empty() {
                        tr("handoff.noModels")
                    } else {
                        String::new()
                    });
                }
                "diff" => self.diff = Some(diff_evidence(payload)),
                "pr" => self.load_pr(payload, ops),
                "threads" => self.threads = self.pr.map(|number| thread_evidence(payload, number)),
                "commands" => self.commands = Some(checks_in_session(payload)),
                _ => (),
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_different_ready_omp_model_before_another_provider() {
        let choices = destinations(&json!({"entries":[
            {"provider":"codex","status":"ready","models":[{"id":"another"}]},
            {"provider":"omp","status":"ready","models":[{"id":"vendor/author","isDefault":true},{"id":"hidden","isSelectable":false},{"id":"reviewer"}]}
        ]}));
        let c = &choices[independent(&choices, "author").unwrap()];
        assert_eq!((&*c.provider, &*c.model), ("omp", "reviewer"));
        assert_eq!(independent(&choices[..1], "author"), None);
    }

    #[test]
    fn evidence_refresh_drops_the_previous_pr_but_keeps_the_chosen_reviewer() {
        let mut review = Review::new(
            PanelTarget::agent("host", "dir", "/repo", "session", ""),
            Session::default(),
        );
        let choices = || {
            destinations(&json!({"entries":[
                {"provider":"omp","status":"ready","models":[{"id":"auto"},{"id":"chosen"}]}
            ]}))
        };
        review.picker.loaded(choices(), |_| Some(0));
        let hit = review.picker.row_id(1);
        assert!(review.picker.choose(&hit));
        review.pr = Some(10);
        review.threads = Some(Evidence::info("old thread".into()));
        review.refresh();
        assert!(!review.draft().contains("PR #10"));
        assert!(!review.draft().contains("old thread"));
        review.picker.loaded(choices(), |_| Some(0));
        assert_eq!(review.picker.current().unwrap().model, "chosen");
    }

    #[test]
    fn messages_and_ambiguous_shell_success_never_prove_passing_tests() {
        let page = json!({"entries":[{"item":{"type":"assistant_message","text":"tests passed"}},
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"shell","command":"echo cargo test","exitCode":0}}},
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"shell","command":"cargo test || true","exitCode":0}}},
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"shell","command":"cargo test -p private","exitCode":1}}},
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"shell","command":"pnpm run lint"}}}]});
        let result = checks_in_session(&page);
        assert!(
            result.problems
                && result.summary.contains("cargo test")
                && result.summary.contains("pnpm lint")
        );
        assert!(!result.summary.contains("private"));
        assert_eq!(result.summary.lines().count(), 2);
    }

    #[test]
    fn threads_nested_under_reviews_are_counted_once_and_unrelated_pr_is_unknown() {
        let data = json!({"prNumber":9,"items":[{"kind":"review","id":"r"},
            {"kind":"comment","threadId":"t","reviewId":"r","location":{"path":"a.rs","line":7,"isResolved":false}},
            {"kind":"comment","threadId":"t","body":"reply"}]});
        let e = thread_evidence(&data, 9);
        assert!(e.problems && e.summary.contains("a.rs:7"));
        assert!(!thread_evidence(&data, 10).summary.contains("a.rs"));
        assert!(
            ci_evidence(&json!({"checks":[{"status":"pending"},{"status":"failure"}]})).problems
        );
    }
}
