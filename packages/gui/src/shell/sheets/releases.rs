//! A host checkout, read-only Actions evidence and explicitly reviewed release operations.

mod view;

use std::collections::BTreeSet;

use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

use super::handoff::reviewed_draft;
use super::inbox::open_destination;
use super::{ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, desk};
use crate::common::{PanelTarget, UiContext, json as j, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = desk::binding::Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut ops = SheetOps::new(ui);
    let mut sheet = Releases::new(desk::location(ui, &target), target, owner);
    sheet.request(cx, &mut ops, "inspect", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Home,
    Recovery,
    Runs,
    Run,
    Logs,
    Versions,
    Assets(usize),
    Compare(usize),
    Difference(usize),
    Prepare,
    Commit,
    Workflows,
    Dispatch,
    Options(usize),
}

impl Screen {
    fn back(self) -> Self {
        match self {
            Self::Run => Self::Runs,
            Self::Logs => Self::Run,
            Self::Assets(_) => Self::Versions,
            Self::Compare(i) | Self::Difference(i) => Self::Assets(i),
            Self::Dispatch => Self::Workflows,
            Self::Options(_) => Self::Dispatch,
            _ => Self::Home,
        }
    }
}

struct Input {
    name: String,
    required: bool,
    choices: Vec<String>,
    value: Field,
}

impl Input {
    fn new(row: &Value, current: &str) -> Self {
        let name = j::text(row, "name");
        let mut value = j::text(row, "default").to_string();
        if value.is_empty() && !current.is_empty() {
            match name {
                "version" => value = current.to_string(),
                "tag" => value = format!("v{current}"),
                _ => (),
            }
        }
        Self {
            name: name.to_string(),
            required: row["required"] == true,
            choices: j::array(row, "choices")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            value: Field::new(&value, name),
        }
    }
}

struct Releases {
    location: String,
    owner: desk::binding::Session,
    studio: bool,
    target: PanelTarget,
    screen: Screen,
    checkout: Value,
    runs: Value,
    detail: Value,
    logs: Value,
    versions: Value,
    difference: Value,
    verification: Value,
    workflow: Value,
    inputs: Vec<Input>,
    selected: BTreeSet<usize>,
    message: Field,
    version: Field,
    generated: Value,
    notes: Field,
    pending: bool,
    error: Option<String>,
    approval: Option<String>,
    intent: Option<Intent>,
    poll: Option<Timer>,
    poll_due: bool,
    generation: u64,
}

fn index(id: &str, prefix: &str) -> Option<usize> {
    id.strip_prefix(prefix)?.parse().ok()
}

struct Intent(Value);

impl Intent {
    fn matches(&self, checkout: &Value, data: &Value) -> bool {
        let plan = &data["plan"];
        let details = &plan["details"];
        let op = &self.0;
        if j::text(data, "token").is_empty()
            || plan["kind"] != op["kind"]
            || !details.is_object()
            || !checkout["sha"].is_string()
            || ["sha", "repo", "branch"]
                .iter()
                .any(|&key| plan[key] != checkout[key])
        {
            return false;
        }
        match j::text(op, "kind") {
            "commit" => details["paths"] == op["paths"] && details["message"] == op["message"],
            "push" => details["ref"] == format!("refs/heads/{}", j::text(checkout, "branch")),
            "tag" => details["ref"] == format!("refs/tags/v{}", j::text(op, "version")),
            "retry" => details["id"] == op["run"] && details["attempt"] == op["attempt"],
            "publish" => {
                details["tag_name"] == format!("v{}", j::text(op, "version"))
                    && details["target_commitish"] == checkout["sha"]
                    && details["body"] == op["notes"]
            }
            "dispatch" => {
                let body = &details["body"];
                let native = details["native"] == true;
                let branch = if native {
                    "main"
                } else {
                    j::text(checkout, "branch")
                };
                let Some(inputs) = op["inputs"].as_object() else {
                    return false;
                };
                let Some(actual) = body["inputs"].as_object() else {
                    return false;
                };
                details["workflow"] == op["workflow"]
                    && body["ref"] == branch
                    && actual.len() == inputs.len() + usize::from(native)
                    && inputs
                        .iter()
                        .all(|(key, value)| actual.get(key) == Some(value))
                    && (!native || body["inputs"]["checkout_ref"] == checkout["sha"])
            }
            _ => false,
        }
    }

    fn acknowledged(&self, data: &Value) -> bool {
        data["success"] == true
            && if self.0["kind"] == "commit" {
                !j::text(data, "commitSha").is_empty()
            } else {
                data["kind"] == self.0["kind"]
            }
    }
}

fn confirmation(host: &str, plan: &Value) -> (String, String, String) {
    let d = &plan["details"];
    let publish = d["body"]["inputs"]["publish"] == "true";
    let (label, warning) = match j::text(plan, "kind") {
        "commit" => ("releaseDesk.commit", "releaseDesk.commitScope"),
        "push" => ("releaseDesk.push", "releaseDesk.pushScope"),
        "tag" => ("releaseDesk.tag", "releaseDesk.tagScope"),
        "retry" => ("releaseDesk.retry", "releaseDesk.retryScope"),
        "dispatch" if !publish && d["native"] == true => {
            ("releaseDesk.build", "releaseDesk.buildScope")
        }
        "dispatch" if !publish => ("releaseDesk.dispatch", "releaseDesk.dispatchScope"),
        _ => ("releaseDesk.publish", "releaseDesk.publishScope"),
    };
    let summary = serde_json::to_string_pretty(plan).unwrap();
    let message = format!("{host}\n{}\n\n{summary}", tr(warning));
    let confirm = if label == "releaseDesk.publish" {
        "releaseDesk.publish"
    } else {
        "releaseDesk.confirm"
    };
    (tr(label), message, tr(confirm))
}

impl Releases {
    fn new(location: String, target: PanelTarget, owner: desk::binding::Session) -> Self {
        Self {
            location,
            owner,
            target,
            studio: false,
            screen: Screen::Home,
            checkout: Value::Null,
            runs: Value::Null,
            detail: Value::Null,
            logs: Value::Null,
            versions: Value::Null,
            difference: Value::Null,
            verification: Value::Null,
            workflow: Value::Null,
            inputs: Vec::new(),
            selected: BTreeSet::new(),
            message: Field::new("", &tr("releaseDesk.message")),
            version: Field::new("", &tr("releaseDesk.version")),
            generated: Value::Null,
            notes: Field::new("", &tr("releaseDesk.notes")).multiline(),
            pending: false,
            error: None,
            approval: None,
            intent: None,
            poll: None,
            poll_due: false,
            generation: 0,
        }
    }

    fn cancel_poll(&mut self, cx: &mut Cx) {
        self.generation += 1;
        self.poll_due = false;
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
    }

    fn schedule(&mut self, cx: &mut Cx) {
        self.cancel_poll(cx);
        let running = match self.screen {
            Screen::Run => self.detail["run"]["status"] != "completed",
            Screen::Runs => true,
            _ => false,
        };
        if running {
            self.poll = Some(cx.start_timeout(10.0));
        }
    }

    fn send(&self, ops: &mut SheetOps, action: &str, mut input: Value, tag: &str) -> bool {
        input["action"] = json!(action);
        input["sha"] = self.checkout["sha"].clone();
        input["repo"] = self.checkout["repo"].clone();
        input["branch"] = self.checkout["branch"].clone();
        self.owner.live(&ops.state, &self.target).is_some()
            && desk::request(ops, &self.target, "releases", input, tag)
    }

    fn request(&mut self, cx: &mut Cx, ops: &mut SheetOps, action: &str, input: Value) {
        self.cancel_poll(cx);
        self.error = None;
        self.pending = self.send(ops, action, input, &format!("{action}:{}", self.generation));
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn preview(&mut self, cx: &mut Cx, ops: &mut SheetOps, operation: Value) {
        self.request(cx, ops, "preview", json!({"operation":operation}));
        self.intent = Some(Intent(operation));
    }

    fn cancel_preview(&mut self, ops: &mut SheetOps) {
        if let Some(token) = self.approval.take() {
            self.send(ops, "cancel", json!({"token":token}), "cancel");
        }
        self.intent = None;
    }

    fn recover(&mut self) {
        self.screen = Screen::Recovery;
        self.intent = None;
        self.selected.clear();
        self.verification = Value::Null;
    }

    fn update_run(&mut self, data: &Value) {
        if data["run"]["id"] != self.detail["run"]["id"]
            || data["run"]["attempt"] != self.detail["run"]["attempt"]
            || data["assets"] != self.detail["assets"]
        {
            self.verification = Value::Null;
        }
        self.detail = data.clone();
        self.screen = Screen::Run;
    }

    fn release(&self, i: usize) -> &Value {
        &self.versions["releases"][i]
    }

    fn dispatch(&self, publish: bool) -> Value {
        let mut inputs = json!({});
        for field in &self.inputs {
            inputs[&field.name] = if field.name == "publish" {
                json!(publish.to_string())
            } else {
                json!(field.value.text().trim())
            };
        }
        json!({"kind":"dispatch","workflow":self.workflow["workflow"],"inputs":inputs})
    }

    fn draft(&self, ops: &mut SheetOps, provider: &str) -> SheetFlow {
        let (title, intro, evidence) = match self.screen {
            Screen::Logs => (
                "releaseDesk.logs",
                "releaseDesk.diagnose",
                self.logs.clone(),
            ),
            Screen::Prepare => {
                let intro = if self.checkout["native"] == true {
                    "releaseDesk.nativeDraft"
                } else {
                    "releaseDesk.genericDraft"
                };
                let evidence = json!({"version":self.generated["version"],"sha":self.generated["sha"],"notes":self.notes.text()});
                ("releaseDesk.prepare", intro, evidence)
            }
            _ => return SheetFlow::Stay,
        };
        let prompt = format!("{}\n\n{}\n{}", tr(intro), tr("releaseDesk.data"), evidence);
        if prompt.len() > 24 * 1024 {
            ops.toast(tr("releaseDesk.tooLarge"), true);
            return SheetFlow::Stay;
        }
        open_destination(
            ops,
            reviewed_draft(&self.target, tr(title), prompt, provider, None),
        );
        SheetFlow::Close
    }

    fn select_row(&mut self, cx: &mut Cx, ops: &mut SheetOps, id: &str) {
        if let Some(i) = index(id, "run:") {
            self.verification = Value::Null;
            self.request(cx, ops, "run", json!({"run":self.runs["runs"][i]["id"]}));
        } else if let Some(i) = index(id, "job:") {
            self.request(
                cx,
                ops,
                "logs",
                json!({"job":self.detail["jobs"][i]["id"],"run":self.detail["run"]["id"]}),
            );
        } else if let Some(i) = index(id, "release:") {
            self.verification = Value::Null;
            self.screen = Screen::Assets(i);
        } else if let Some(base) = index(id, "base:")
            && let Screen::Compare(head) = self.screen
        {
            self.request(
                cx,
                ops,
                "compare",
                json!({"base":self.release(base)["tag"],"head":self.release(head)["tag"]}),
            );
        } else if let Some(i) = index(id, "asset:") {
            let (source, assets) = match self.screen {
                Screen::Run => ("run", &self.detail),
                Screen::Assets(i) => ("release", self.release(i)),
                _ => return,
            };
            let asset = &assets["assets"][i];
            let input = json!({"source":source,"asset":asset["id"],"digest":asset["digest"]});
            self.verification = Value::Null;
            self.request(cx, ops, "verify", input);
        } else if let Some(i) = index(id, "file:") {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
        } else if let Some(i) = index(id, "workflow:") {
            self.request(
                cx,
                ops,
                "workflow",
                json!({"workflow":self.checkout["workflows"][i]}),
            );
        } else if let Some(i) = index(id, "choose:") {
            self.screen = Screen::Options(i);
        } else if let Some(option) = index(id, "option:")
            && let Screen::Options(i) = self.screen
        {
            let input = &mut self.inputs[i];
            input.value.set_text(cx, &input.choices[option]);
            self.screen = Screen::Dispatch;
        }
    }
}

impl Sheet for Releases {
    fn sync(&mut self, _: &PsessShell, state: &psess_gui_core::CoreState) {
        self.studio = super::impact::available(state, &self.target);
    }

    fn title(&self) -> String {
        tr(match self.screen {
            Screen::Home | Screen::Recovery => "desk.releases",
            Screen::Runs => "releaseDesk.runs",
            Screen::Run => "releaseDesk.jobs",
            Screen::Logs => "releaseDesk.logs",
            Screen::Versions => "releaseDesk.versions",
            Screen::Assets(_) => "releaseDesk.assets",
            Screen::Compare(_) | Screen::Difference(_) => "releaseDesk.compare",
            Screen::Prepare => "releaseDesk.prepare",
            Screen::Commit => "releaseDesk.commit",
            Screen::Workflows => "releaseDesk.workflows",
            Screen::Dispatch => "releaseDesk.dispatch",
            Screen::Options(_) => "releaseDesk.choose",
        })
    }

    fn max_width(&self) -> f64 {
        700.0
    }
    fn can_go_back(&self) -> bool {
        !self.pending
            && self.approval.is_none()
            && !matches!(self.screen, Screen::Home | Screen::Recovery)
    }

    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        scope: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) -> f64 {
        let mut body = view::Body {
            cx,
            ui,
            x,
            y,
            w,
            active: interactive && !self.pending && self.approval.is_none(),
        };
        body.draw(self, scope);
        body.y - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending
            || self.approval.is_some()
            || (self.screen == Screen::Recovery && id != "inspect")
        {
            return SheetFlow::Stay;
        }
        if self.owner.live(&ops.state, &self.target).is_none() {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        self.error = None;
        match id {
            "sheet:back" => {
                self.screen = self.screen.back();
                self.schedule(cx);
            }
            "inspect" | "runs" | "history" => self.request(cx, ops, id, json!({})),
            "run" => self.request(cx, ops, "run", json!({"run":self.detail["run"]["id"]})),
            "retry" => self.preview(cx, ops, json!({"kind":"retry","run":self.detail["run"]["id"],"attempt":self.detail["run"]["attempt"]})),
            "prepare" => self.screen = Screen::Prepare,
            "generate" => self.request(cx, ops, "prepare", json!({"version":self.version.text().trim()})),
            "commit" => self.screen = Screen::Commit,
            "commitSelected" => {
                let paths: Vec<_> = self.selected.iter().map(|&i| &self.checkout["files"][i]).collect();
                let op = json!({"kind":"commit","paths":paths,"message":self.message.text().trim()});
                self.preview(cx, ops, op);
            }
            "push" => self.preview(cx, ops, json!({"kind":"push"})),
            "tag" => self.preview(cx, ops, json!({"kind":"tag","version":self.generated["version"]})),
            "publish" => self.preview(cx, ops, json!({"kind":"publish","version":self.generated["version"],"notes":self.notes.text()})),
            "workflows" => self.screen = Screen::Workflows,
            "dispatch" | "dispatchPublish" => self.preview(cx, ops, self.dispatch(id == "dispatchPublish")),
            "compare" => if let Screen::Assets(i) = self.screen { self.screen = Screen::Compare(i); },
            "current" => {
                self.version.set_text(cx, j::text(&self.checkout, "version"));
                self.generated = Value::Null;
            }
            "diagnose" if self.studio && self.screen == Screen::Logs => {
                let target = self.target.clone();
                let run = &self.detail["run"];
                let lines = j::array(&self.logs, "diagnostics").iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
                let excerpt = format!("{} · #{} · {} · {}\n{} · #{}\n{}",
                    j::text(&self.checkout,"repo"), run["id"], run["attempt"], j::text(run,"sha"),
                    j::text(&self.logs,"name"), self.logs["job"], lines);
                ops.run(move |shell, cx, ui| super::impact::open_error(shell, cx, ui, target, excerpt));
            }
            "omp" | "codex" | "claude" => return self.draft(ops, id),
            _ => self.select_row(cx, ops, id),
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self
            .poll
            .is_some_and(|timer| timer.is_event(event).is_some())
        {
            self.poll = None;
            self.poll_due = true;
        }
        if !self.pending && self.approval.is_none() {
            match self.screen {
                Screen::Commit => {
                    self.message.handle_event(cx, event, scope);
                }
                Screen::Prepare => {
                    if let Some(FieldEvent::Changed(_)) =
                        self.version.handle_event(cx, event, scope)
                    {
                        self.generated = Value::Null;
                    }
                    if !self.generated.is_null() {
                        self.notes.handle_event(cx, event, scope);
                    }
                }
                Screen::Dispatch => {
                    for input in &mut self.inputs {
                        if input.choices.is_empty() && input.name != "publish" {
                            input.value.handle_event(cx, event, scope);
                        }
                    }
                }
                _ => (),
            }
        }
        SheetFlow::Stay
    }

    fn after_event(&mut self, _: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.poll_due) && !self.pending {
            let (action, input) = match self.screen {
                Screen::Run => ("run", json!({"run":self.detail["run"]["id"]})),
                Screen::Runs => ("runs", json!({})),
                _ => return SheetFlow::Stay,
            };
            if !self.send(ops, action, input, &format!("live:{}", self.generation)) {
                self.error = Some(tr("work.unavailable"));
            }
        }
        SheetFlow::Stay
    }

    fn on_response(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        let Some((action, generation)) = tag.split_once(':') else {
            // Best-effort cancellation has no UI state to settle.
            return SheetFlow::Stay;
        };
        if generation.parse().ok() != Some(self.generation) {
            return SheetFlow::Stay;
        }
        let action = match action {
            "live" if self.screen == Screen::Runs => "runs",
            "live" if self.screen == Screen::Run => "run",
            "live" => return SheetFlow::Stay,
            _ if !std::mem::take(&mut self.pending) => return SheetFlow::Stay,
            _ => action,
        };
        let response = desk::result(ops, &self.target, result).and_then(|data| {
            let valid = match action {
                "preview" => self
                    .intent
                    .as_ref()
                    .is_some_and(|i| i.matches(&self.checkout, data)),
                "confirm" => self.intent.as_ref().is_some_and(|i| i.acknowledged(data)),
                _ => true,
            };
            (valid && self.owner.live(&ops.state, &self.target).is_some())
                .then_some(data)
                .ok_or_else(|| tr("work.unavailable"))
        });
        let data = match response {
            Ok(data) => data,
            Err(error) => {
                let message = if action == "confirm" {
                    self.recover();
                    format!("{}\n{error}", tr("releaseDesk.unknown"))
                } else {
                    error
                };
                ops.toast(message.clone(), true);
                self.error = Some(message);
                return SheetFlow::Stay;
            }
        };
        match action {
            "inspect" => {
                if ["sha", "repo", "branch"]
                    .iter()
                    .any(|&key| data[key] != self.checkout[key])
                {
                    self.version.set_text(cx, j::text(data, "next"));
                    self.generated = Value::Null;
                    self.workflow = Value::Null;
                    self.inputs.clear();
                }
                self.verification = Value::Null;
                self.selected.clear();
                self.checkout = data.clone();
                self.screen = Screen::Home;
            }
            "runs" => {
                self.runs = data.clone();
                self.screen = Screen::Runs;
            }
            "run" => self.update_run(data),
            "logs" => {
                self.logs = data.clone();
                self.screen = Screen::Logs;
            }
            "history" => {
                self.verification = Value::Null;
                self.versions = data.clone();
                self.screen = Screen::Versions;
            }
            "compare" => {
                if let Screen::Compare(i) = self.screen {
                    self.difference = data.clone();
                    self.screen = Screen::Difference(i);
                }
            }
            "verify" => {
                self.verification = data.clone();
                let verified = data["verified"] == true;
                ops.toast(
                    tr(if verified {
                        "releaseDesk.verified"
                    } else {
                        "releaseDesk.mismatch"
                    }),
                    !verified,
                );
            }
            "prepare" => {
                self.notes.set_text(cx, j::text(data, "notes"));
                self.generated = data.clone();
            }
            "workflow" => {
                if self.workflow != *data {
                    let current = j::text(&self.checkout, "version");
                    self.inputs = j::array(data, "fields")
                        .iter()
                        .map(|field| Input::new(field, current))
                        .collect();
                    self.workflow = data.clone();
                }
                self.screen = Screen::Dispatch;
            }
            "preview" => {
                let (title, message, confirm) = confirmation(&self.target.server_id, &data["plan"]);
                let token = j::text(data, "token");
                self.approval = Some(token.to_owned());
                return SheetFlow::Push(Box::new(ConfirmSheet::new(
                    ops, &title, &message, &confirm, true, token,
                )));
            }
            "confirm" => {
                self.intent = None;
                let message = if let Some(sha) = data["commitSha"].as_str() {
                    self.message.set_text(cx, "");
                    tr_args("releaseDesk.committed", &[("sha", sha)])
                } else {
                    tr("releaseDesk.accepted")
                };
                ops.toast(message, false);
                self.screen = Screen::Home;
                self.checkout = Value::Null;
                self.request(cx, ops, "inspect", json!({}));
                return SheetFlow::Stay;
            }
            _ => (),
        }
        self.schedule(cx);
        SheetFlow::Stay
    }

    fn on_deliver(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if !self.pending && self.approval.as_deref() == Some(tag) {
            if value == true {
                self.approval = None;
                self.request(cx, ops, "confirm", json!({"token":tag}));
                if !self.pending {
                    self.recover();
                }
            } else {
                self.cancel_preview(ops);
                self.schedule(cx);
            }
        }
        SheetFlow::Stay
    }

    fn closed(&mut self, cx: &mut Cx, ops: &mut SheetOps) {
        self.cancel_poll(cx);
        self.cancel_preview(ops);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_preview_cannot_change_reviewed_paths_or_message() {
        let checkout = json!({"repo":null,"branch":"main","sha":"123"});
        let intent = Intent(json!({"kind":"commit","paths":["one"],"message":"intended"}));
        let mut response = json!({"token":"one", "plan":{"kind":"commit","repo":null,"branch":"main",
            "sha":"123","details":{"paths":["one"],"message":"intended"}}});
        assert!(intent.matches(&checkout, &response));
        response["plan"]["details"]["paths"] = json!(["one", "two"]);
        assert!(!intent.matches(&checkout, &response));
        response["plan"]["details"]["paths"] = json!(["one"]);
        response["plan"]["details"]["message"] = json!("different");
        assert!(!intent.matches(&checkout, &response));
    }

    #[test]
    fn stale_publication_preview_and_missing_acknowledgement_are_not_accepted() {
        let checkout = json!({"repo":"owner/repo","branch":"main","sha":"123"});
        let intent =
            Intent(json!({"kind":"dispatch","workflow":"build.yml","inputs":{"publish":"false"}}));
        let mut data = json!({"token":"one","plan":{"repo":"owner/repo","branch":"main","sha":"123",
            "kind":"dispatch","details":{"workflow":"build.yml","body":{"ref":"main","inputs":{}}}}});
        assert!(!intent.matches(&checkout, &data));
        data["plan"]["details"]["body"]["inputs"]["publish"] = json!("true");
        assert!(!intent.matches(&checkout, &data));
        data["plan"]["details"]["body"]["inputs"]["publish"] = json!("false");
        assert!(intent.matches(&checkout, &data));
        data["plan"]["details"]["body"]["inputs"]["checkout_ref"] = json!("other");
        assert!(!intent.matches(&checkout, &data));
        data["plan"]["details"]["native"] = json!(true);
        assert!(!intent.matches(&checkout, &data));
        data["plan"]["details"]["body"]["inputs"]["checkout_ref"] = json!("123");
        assert!(intent.matches(&checkout, &data));
        data["plan"]["branch"] = json!("other");
        assert!(!intent.matches(&checkout, &data));
        assert!(!intent.acknowledged(&json!({"success":true})));
        assert!(!intent.acknowledged(&json!({"kind":"dispatch","success":false})));
        assert!(intent.acknowledged(&json!({"kind":"dispatch","success":true})));
    }

    #[test]
    fn refreshed_run_cannot_keep_verification_for_a_previous_attempt_or_asset() {
        let mut sheet = Releases::new(
            "host · /repo".into(),
            PanelTarget::agent("host", "workspace", "/repo", "source", ""),
            desk::binding::Session::default(),
        );
        let mut run = json!({"run":{"id":1,"attempt":1},"assets":[{"id":10,"expired":false}]});
        sheet.update_run(&run);
        sheet.verification = json!({"verified":true});
        run["run"]["attempt"] = json!(2);
        sheet.update_run(&run);
        assert!(sheet.verification.is_null());
        sheet.verification = json!({"verified":true});
        run["assets"][0]["expired"] = json!(true);
        sheet.update_run(&run);
        assert!(sheet.verification.is_null());
    }

    #[test]
    fn native_build_and_publication_do_not_share_the_workflow_default() {
        let mut sheet = Releases::new(
            "host · /repo".into(),
            PanelTarget::agent("host", "workspace", "/repo", "source", ""),
            desk::binding::Session::default(),
        );
        sheet
            .inputs
            .push(Input::new(&json!({"name":"publish","default":"true"}), ""));
        sheet
            .inputs
            .push(Input::new(&json!({"name":"tag"}), "1.2.3"));
        assert_eq!(
            sheet.dispatch(false)["inputs"],
            json!({"publish":"false","tag":"v1.2.3"})
        );
        assert_eq!(sheet.dispatch(true)["inputs"]["publish"], "true");
    }
}
