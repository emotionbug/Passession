//! Owner-bound, read-only regression tracing. Failure text is editable input,
//! never a runnable command. Actual test retries stay in the test explorer.
use super::{
    Field, FieldEvent, Sheet, SheetFlow, SheetOps, desk, desk::binding::Session,
    review_center::Observation, workflows::Body,
};
use crate::{
    common::{PanelTarget, UiContext, json as j, tr, tr_args},
    shell::{PsessShell, ui::Ui},
};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE: usize = 8;

fn label(key: &str) -> String {
    tr(&format!("regression.{key}"))
}
fn short(sha: &str) -> &str {
    &sha[..sha.floor_char_boundary(sha.len().min(12))]
}
fn title(row: &Value) -> String {
    let sha = j::text(row, "sha");
    if sha.is_empty() {
        return label("working");
    }
    format!("{}  {}", short(sha), j::text(row, "subject"))
}

pub(super) fn open(shell: &mut PsessShell, _cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(session) = Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    shell.data.overlays.open_sheet(Box::new(Regression {
        session,
        location: desk::location(ui, &target),
        target,
        page: Page::Query,
        pending: None,
        error: None,
        good: Field::new("", &label("refHint")),
        symptom: Field::new("", &label("symptomHint")).multiline(),
        path: Field::new("", &label("pathHint")),
        literal: Field::new("", &label("literalHint")),
        pinned: None,
        source: Value::Null,
        detail: Value::Null,
        report: Value::Null,
        offset: 0,
    }));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Query,
    Revisions,
    Failures,
    Runs,
    Run,
    Results,
    Evidence(usize),
}

struct Regression {
    session: Session,
    location: String,
    target: PanelTarget,
    page: Page,
    pending: Option<Observation>,
    error: Option<String>,
    good: Field,
    symptom: Field,
    path: Field,
    literal: Field,
    pinned: Option<String>,
    source: Value,
    detail: Value,
    report: Value,
    offset: usize,
}

fn request_error(raw: String) -> String {
    match raw.as_str() {
        "Ambiguous good revision; use a full ref" => label("ambiguous"),
        "Good revision is not an ancestor of HEAD" => label("ancestor"),
        "HEAD changed; choose a good revision again" | "HEAD or directory changed during trace" => {
            label("changed")
        }
        "Could not read Git history; narrow the range or file"
        | "Trace timed out; narrow the range or file" => label("narrow"),
        "Invalid good revision"
        | "Invalid good commit"
        | "Unknown good revision; use a local ref or full commit ID"
        | "Enter a full commit ID" => label("invalidRef"),
        "Invalid regression file"
        | "Expected file:line"
        | "Use an exact relative file path"
        | "Hidden, private or unsafe paths cannot be captured" => label("invalidPath"),
        _ if raw.starts_with("Invalid good revision:") => label("invalidRef"),
        _ if raw.starts_with("Git ") => tr_args("regression.gitError", &[("error", &raw)]),
        _ => raw,
    }
}

fn failure(row: &Value) -> String {
    let command = j::text(row, "command");
    let output = j::text(row, "output");
    format!(
        "{}\n{}",
        &command[..command.floor_char_boundary(512.min(command.len()))],
        output
    )
    .trim()
    .to_owned()
}

impl Regression {
    fn request(&mut self, ops: &mut SheetOps, tag: &str, mut input: Value) {
        let (area, action) = match tag {
            "failures" => ("impact", "failures"),
            "runs" => ("checks", "list"),
            "detail" => ("checks", "detail"),
            _ => ("regression", tag),
        };
        input["action"] = json!(action);
        input["projectId"] = json!(self.session.project);
        if desk::request(ops, &self.target, area, input, tag) {
            let id = ops.requests.last().expect("desk request tracked").0.clone();
            self.pending = Some(Observation(ops.core.clone(), id));
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn trace(&mut self, ops: &mut SheetOps) {
        let good = self.good.text();
        let symptom = self.symptom.text();
        let path = self.path.text();
        let literal = self.literal.text();
        if good.trim().is_empty() || good.len() > 256 {
            self.error = Some(label("invalidRef"));
            return;
        }
        if [symptom.trim(), path.trim(), literal.trim()]
            .iter()
            .all(|s| s.is_empty())
        {
            self.error = Some(label("missing"));
            return;
        }
        if symptom.len() > 16 << 10
            || path.len() > 512
            || literal.len() > 192
            || literal.contains(['\r', '\n'])
        {
            self.error = Some(label("limit"));
            return;
        }
        let mut input = json!({"good":good.trim(),"path":path.trim(),"symptom":symptom.trim(),"literal":literal.trim()});
        if let Some(head) = &self.pinned {
            input["head"] = json!(head);
        }
        self.request(ops, "trace", input);
    }

    fn form(&mut self, b: &mut Body, scope: &mut Scope) {
        b.note(&self.location, false);
        b.note(&label("intro"), false);
        b.field(scope, &mut self.good, &label("good"), false);
        b.action("list", "history", &label("recent"));
        b.divider();
        b.action("runs", "list", &label("runs"));
        b.action("failures", "file-text", &label("failures"));
        b.field(scope, &mut self.symptom, &label("symptom"), true);
        b.field(scope, &mut self.path, &label("path"), false);
        b.field(scope, &mut self.literal, &label("literal"), false);
        b.action("trace", "search", &label("trace"));
    }

    fn list(&self, b: &mut Body) {
        let rows = match self.page {
            Page::Revisions => j::array(&self.source, "recent"),
            Page::Failures => j::array(&self.source, "failures"),
            Page::Runs => j::array(&self.source, "runs"),
            Page::Run => j::array(&self.detail, "results"),
            Page::Results => j::array(&self.report, "candidates"),
            _ => return,
        };
        for (i, row) in rows.iter().enumerate().skip(self.offset).take(PAGE) {
            let id = format!("choose:{i}");
            match self.page {
                Page::Revisions => b.action(&id, "history", &title(row)),
                Page::Runs => {
                    b.action(
                        &id,
                        "list",
                        &format!(
                            "{} · {}",
                            j::text(row, "startedAt"),
                            super::checks::status(row)
                        ),
                    );
                    b.note(j::text(row, "command"), false);
                }
                Page::Run | Page::Failures => {
                    let text = failure(row);
                    let name = if self.page == Page::Run {
                        super::checks::status(row)
                    } else {
                        j::text(row, "time").to_owned()
                    };
                    if !text.is_empty() {
                        b.action(&id, "file-text", &format!("{} · {name}", label("use")));
                        let start = text.ceil_char_boundary(text.len().saturating_sub(320));
                        b.note(&text[start..], false);
                    }
                    if text.is_empty() || row["partial"] == true || row["truncated"] == true {
                        b.note(&tr("impact.clipped"), false);
                    }
                }
                Page::Results => {
                    b.action(&id, "search", &format!("{}. {}", i + 1, title(row)));
                    let hit = &row["hits"][0];
                    b.note(
                        &format!("{} · {}", j::text(hit, "path"), reason(hit, row)),
                        false,
                    );
                }
                _ => (),
            }
        }
        if rows.is_empty() {
            b.note(
                &label(if self.page == Page::Results {
                    "noMatches"
                } else {
                    "none"
                }),
                false,
            );
        }
        if self.offset > 0 {
            b.action("prev", "chevron-left", &tr("checks.previous"));
        }
        if self.offset + PAGE < rows.len() {
            b.action("next", "chevron-right", &tr("checks.next"));
        }
    }

    fn results(&self, b: &mut Body) {
        let report = &self.report;
        b.note(
            &tr_args(
                "regression.summary",
                &[
                    ("good", short(j::text(report, "good"))),
                    ("head", short(j::text(report, "head"))),
                    ("count", &report["scanned"].to_string()),
                    ("matches", &report["matched"].to_string()),
                ],
            ),
            false,
        );
        b.note(&label("guess"), false);
        let path = j::text(report, "path");
        if !path.is_empty() {
            let site = report["line"]
                .as_u64()
                .map_or_else(|| path.to_owned(), |n| format!("{path}:{n}"));
            b.note(&site, false);
        }
        if report["partial"] == true {
            b.note(&label("partial"), true);
        }
        if report["literal"] == true {
            b.note(&label("filtered"), false);
        }
        b.action("edit", "search", &label("edit"));
        self.list(b);
        b.divider();
        b.action("checks", "circle-check", &label("retest"));
        b.action("changes", "file-text", &tr("desk.changes"));
    }

    fn evidence(&self, b: &mut Body, index: usize) {
        let row = &self.report["candidates"][index];
        let links = &self.report["links"];
        b.note(&title(row), false);
        if !j::text(row, "sha").is_empty() {
            b.note(j::text(row, "sha"), false);
        }
        if row["merge"] == true {
            b.note(&label("merge"), false);
        }
        b.note(
            &tr_args("regression.files", &[("count", &row["files"].to_string())]),
            false,
        );
        b.note(&label("links"), false);
        if links["limited"] == true {
            b.note(&label("limited"), false);
        }
        for (i, hit) in j::array(row, "hits").iter().enumerate() {
            let path = j::text(hit, "path");
            b.divider();
            b.note(path, false);
            if hit["added"] != 0 || hit["removed"] != 0 {
                b.note(
                    &format!(
                        "−{},{}  +{},{}",
                        hit["old"], hit["removed"], hit["new"], hit["added"]
                    ),
                    false,
                );
            } else {
                b.note(&label("metadata"), false);
            }
            b.note(&reason(hit, row), false);
            for block in j::array(hit, "blocks").iter().filter_map(Value::as_u64) {
                let block = &links["blocks"][block as usize];
                let basis = label(if block["sha"].is_string() {
                    "recorded"
                } else {
                    "sameText"
                });
                let kind = tr(&format!("changes.{}", j::text(block, "kind")));
                let when = block["start"]
                    .as_i64()
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|v| {
                        v.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_default();
                b.note(
                    &format!(
                        "{basis} · {kind} · {when}\n{} #{} · L{} · {}",
                        short(j::text(block, "id")),
                        block["number"],
                        block["line"],
                        j::text(block, "agent")
                    ),
                    false,
                );
                if block["conflict"] == true {
                    b.note(&label("conflict"), true);
                }
            }
            for task in j::array(&links["tasks"], path) {
                b.note(
                    &format!(
                        "{} #{} · {}\n{} · {}",
                        label("task"),
                        task["id"],
                        j::text(task, "title"),
                        j::text(task, "provider"),
                        j::text(task, "agent")
                    ),
                    false,
                );
            }
            for agent in j::array(&links["agents"], path) {
                b.note(
                    &format!(
                        "{} · {} · {}\n{}",
                        label("agent"),
                        j::text(agent, "provider"),
                        j::text(agent, "title"),
                        j::text(agent, "id")
                    ),
                    false,
                );
            }
            b.action(&format!("file:{i}"), "search", &label("focus"));
        }
        b.divider();
        for area in ["changes", "attribution", "missions", "checks"] {
            b.action(area, "chevron-right", &desk::label(area));
        }
    }
}

fn reason(hit: &Value, row: &Value) -> String {
    let mut parts = Vec::new();
    if hit["origin"] == true {
        parts.push(label("origin"));
    }
    if hit["literalAdded"] != 0 || hit["literalRemoved"] != 0 {
        parts.push(format!(
            "{} +{} −{}",
            label("occurrences"),
            hit["literalAdded"],
            hit["literalRemoved"]
        ));
    }
    if hit["pathMatch"] == true {
        parts.push(label("pathMatch"));
    }
    if hit["identifier"] == true {
        parts.push(label("identifier"));
    }
    if hit["nameMatch"] == true {
        parts.push(label("nameMatch"));
    }
    if row["subjectMatch"] == true {
        parts.push(label("subjectMatch"));
    }
    if parts.is_empty() {
        return label("unrelated");
    }
    parts.join(" · ")
}

impl Sheet for Regression {
    fn title(&self) -> String {
        match self.page {
            Page::Query => tr("desk.regression"),
            Page::Runs => label("runs"),
            Page::Run => tr("checks.diagnostics"),
            Page::Failures => label("failures"),
            Page::Revisions => label("recent"),
            Page::Results => label("results"),
            Page::Evidence(_) => label("evidence"),
        }
    }
    fn max_width(&self) -> f64 {
        660.
    }
    fn can_go_back(&self) -> bool {
        self.pending.is_none() && self.page != Page::Query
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
        let mut b = Body {
            cx,
            ui,
            x,
            y,
            w,
            interactive: interactive && self.pending.is_none(),
        };
        if let Some(error) = &self.error {
            b.note(error, true);
        }
        if self.pending.is_some() {
            b.note(&tr("teams.pending"), false);
        } else {
            match self.page {
                Page::Query => self.form(&mut b, scope),
                Page::Results => self.results(&mut b),
                Page::Evidence(i) => self.evidence(&mut b, i),
                _ => self.list(&mut b),
            }
        }
        b.y - y
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_none() && self.page == Page::Query {
            if let Some(FieldEvent::Changed(_)) = self.good.handle_event(cx, event, scope) {
                self.pinned = None;
            }
            for field in [&mut self.path, &mut self.symptom, &mut self.literal] {
                field.handle_event(cx, event, scope);
            }
        }
        SheetFlow::Stay
    }
    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        self.error = None;
        if id == "sheet:back" || id == "edit" {
            self.page = match self.page {
                Page::Evidence(_) => Page::Results,
                Page::Run => Page::Runs,
                _ => Page::Query,
            };
            return SheetFlow::Stay;
        }
        if self.session.live(&ops.state, &self.target).is_none() {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|s| s.parse::<usize>().ok())
        };
        match id {
            "list" | "runs" | "failures" => self.request(ops, id, json!({})),
            "trace" => self.trace(ops),
            "next" => self.offset += PAGE,
            "prev" => self.offset = self.offset.saturating_sub(PAGE),
            "changes" | "checks" | "missions" | "attribution" => {
                let area = match id {
                    "checks" => "checks",
                    "missions" => "missions",
                    "attribution" => "attribution",
                    _ => "changes",
                };
                desk::launch(ops, self.target.clone(), area);
                return SheetFlow::Close;
            }
            _ => {
                if let Some(i) = index("choose:") {
                    match self.page {
                        Page::Runs => self.request(
                            ops,
                            "detail",
                            json!({"runId":self.source["runs"][i]["id"]}),
                        ),
                        Page::Run | Page::Failures => {
                            let row = if self.page == Page::Run {
                                &self.detail["results"][i]
                            } else {
                                &self.source["failures"][i]
                            };
                            self.symptom.set_text(cx, &failure(row));
                            self.page = Page::Query;
                        }
                        Page::Revisions => {
                            self.good
                                .set_text(cx, j::text(&self.source["recent"][i], "sha"));
                            self.pinned = Some(j::text(&self.source, "head").into());
                            self.page = Page::Query;
                        }
                        Page::Results => self.page = Page::Evidence(i),
                        _ => (),
                    }
                }
                if let Some(i) = index("file:")
                    && let Page::Evidence(n) = self.page
                {
                    let path = j::text(&self.report["candidates"][n]["hits"][i], "path");
                    self.path.set_text(cx, path);
                    self.good.set_text(cx, j::text(&self.report, "good"));
                    self.pinned = Some(j::text(&self.report, "head").into());
                    self.page = Page::Query;
                }
            }
        }
        SheetFlow::Stay
    }
    fn on_response(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        self.pending = None;
        if self.session.live(&ops.state, &self.target).is_none() {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(request_error(error)),
            Ok(data)
                if matches!(tag, "list" | "trace" | "runs")
                    && data["projectId"] != self.session.project =>
            {
                self.error = Some(tr("work.unavailable"))
            }
            Ok(data) => {
                self.offset = 0;
                match tag {
                    "list" | "runs" | "failures" => {
                        self.source = if tag == "runs" {
                            let runs = j::array(data, "runs")
                                .iter()
                                .filter(|row| j::int(row, "failed", 0) > 0)
                                .collect::<Vec<_>>();
                            json!({"runs":runs})
                        } else {
                            data.clone()
                        };
                        self.page = match tag {
                            "list" => Page::Revisions,
                            "runs" => Page::Runs,
                            _ => Page::Failures,
                        };
                    }
                    "detail" => {
                        let failed = j::array(data, "results")
                            .iter()
                            .filter(|row| {
                                matches!(
                                    j::text(row, "status"),
                                    "failed" | "error" | "timedOut" | "empty"
                                )
                            })
                            .collect::<Vec<_>>();
                        self.detail = json!({"results":failed});
                        self.page = Page::Run;
                    }
                    "trace" => {
                        self.report = data.clone();
                        self.page = Page::Results;
                    }
                    _ => (),
                }
            }
        }
        SheetFlow::Stay
    }
}
