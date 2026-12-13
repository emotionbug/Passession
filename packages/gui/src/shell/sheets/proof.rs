//! The host owns verdicts. Edits are a separate selection until the host
//! acknowledges the exact snapshot the owner reviewed.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, checks, desk, inbox,
    workflows::Body,
};
use crate::common::{PanelTarget, UiContext, UiEffect, json as j, tr, tr_args};
use crate::shell::{PaseoShell, ui::Ui};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const PAGE: usize = 8;
fn label(key: &str) -> String {
    tr(&format!("proof.{key}"))
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(project) =
        inbox::session_owner(&ui.state, &target).and_then(|(host, _)| desk::project(host, &target))
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Proof {
        project: project.to_owned(),
        location: desk::location(ui, &target),
        target,
        page: Page::Matrix,
        data: Value::Null,
        pending: false,
        error: None,
        row: None,
        title: Field::new("", &label("requirement")),
        filter: Field::new("", &label("filter")),
        files: BTreeSet::new(),
        runs: BTreeSet::new(),
        matches: Vec::new(),
        offset: 0,
        matrix_offset: 0,
        gaps: false,
        return_to_runs: false,
    };
    let mut ops = SheetOps::new(ui);
    sheet.request(&mut ops, "list", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Matrix,
    Detail,
    Files,
    Runs,
    Run(usize),
}

struct Proof {
    target: PanelTarget,
    project: String,
    location: String,
    data: Value,
    page: Page,
    pending: bool,
    error: Option<String>,
    row: Option<usize>,
    title: Field,
    filter: Field,
    files: BTreeSet<String>,
    runs: BTreeSet<String>,
    matches: Vec<String>,
    offset: usize,
    matrix_offset: usize,
    gaps: bool,
    return_to_runs: bool,
}

fn run_label(run: &Value) -> String {
    let area = if run["verification"] == true {
        "desk.verification"
    } else {
        "desk.checks"
    };
    let status = match j::text(run, "status") {
        "canceled" => tr("checks.cancelled"),
        "waiting" | "checking" | "repairing" | "stopping" => tr("checks.running"),
        _ => checks::status(run),
    };
    format!("{} · {status} · {}", tr(area), j::text(run, "startedAt"))
}

fn pages(body: &mut Body, offset: usize, total: usize) {
    if total > PAGE {
        body.note(
            &format!("{}–{} / {total}", offset + 1, (offset + PAGE).min(total)),
            false,
        );
        if offset > 0 {
            body.action("previous", "chevron-left", &tr("checks.previous"));
        }
        if offset + PAGE < total {
            body.action("next", "chevron-right", &tr("checks.next"));
        }
    }
}

fn toggle(items: &mut BTreeSet<String>, item: &str, max: &Value) -> Result<(), String> {
    if items.remove(item) {
        return Ok(());
    }
    if items.len() as u64 >= max.as_u64().unwrap_or_default() {
        return Err(tr_args("proof.limit", &[("max", &max.to_string())]));
    }
    items.insert(item.into());
    Ok(())
}

impl Proof {
    fn owns(&self, ops: &SheetOps) -> bool {
        inbox::session_owner(&ops.state, &self.target)
            .and_then(|(host, _)| desk::project(host, &self.target))
            == Some(self.project.as_str())
    }

    fn request(&mut self, ops: &mut SheetOps, action: &str, mut input: Value) {
        input["action"] = json!(action);
        input["projectId"] = json!(self.project);
        input["revision"] = self.data["revision"].clone();
        self.pending = self.owns(ops) && desk::request(ops, &self.target, "proof", input, action);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn selected(&self) -> &Value {
        self.row
            .map(|index| &self.data["rows"][index])
            .unwrap_or(&Value::Null)
    }

    fn custom(&self) -> bool {
        self.row.is_none() || self.selected()["requirement"]["kind"] == "extra"
    }

    fn edit(&mut self, cx: &mut Cx, index: Option<usize>) {
        self.row = index;
        self.page = Page::Detail;
        self.files.clear();
        self.runs.clear();
        let row = index.map(|i| &self.data["rows"][i]).unwrap_or(&Value::Null);
        self.title
            .set_text(cx, j::text(&row["requirement"], "title"));
        if row["changed"] == true {
            return;
        }
        for file in j::array(row, "files")
            .iter()
            .filter(|file| file["current"] == true)
        {
            self.files.insert(j::text(file, "path").to_owned());
        }
        for id in j::array(row, "runs") {
            if j::array(&self.data, "runs")
                .iter()
                .any(|run| run["id"] == *id)
                && let Some(id) = id.as_str()
            {
                self.runs.insert(id.into());
            }
        }
    }

    fn filter(&mut self, query: &str) {
        self.offset = 0;
        self.matches.clear();
        let query = query.trim().to_lowercase();
        let card = j::text(&self.selected()["requirement"], "id")
            .strip_prefix("card:")
            .and_then(|id| id.parse::<u64>().ok());
        if let Some(files) = self.data["files"].as_object() {
            self.matches.extend(
                files
                    .keys()
                    .filter(|s| query.is_empty() || s.to_lowercase().contains(&query))
                    .cloned(),
            );
            if let Some(card) = card {
                self.matches.sort_by_key(|path| {
                    !j::array(&files[path], "captures")
                        .iter()
                        .any(|n| *n == card)
                });
            }
        }
    }

    fn matrix(&self, body: &mut Body) {
        let rows = j::array(&self.data, "rows");
        let satisfied = rows
            .iter()
            .filter(|row| row["status"] == "satisfied")
            .count();
        body.note(&self.location, false);
        body.note(
            &tr_args(
                "proof.summary",
                &[
                    ("passed", &satisfied.to_string()),
                    ("total", &rows.len().to_string()),
                ],
            ),
            false,
        );
        body.action("list", "refresh-cw", &label("refresh"));
        if self.data["unstamped"] == true {
            body.note(&label("unstamped"), true);
        }
        if self.data["limited"] == true {
            body.note(&label("limited"), false);
        }
        if rows
            .iter()
            .filter(|r| r["requirement"]["kind"] == "extra")
            .count()
            < j::int(&self.data, "maxExtra", 0) as usize
        {
            body.action("add", "plus", &label("add"));
        }
        if rows.is_empty() {
            body.note(&label("empty"), false);
        } else {
            body.action(
                "gaps",
                "list",
                &label(if self.gaps { "showAll" } else { "showGaps" }),
            );
            let total = if self.gaps {
                rows.len() - satisfied
            } else {
                rows.len()
            };
            pages(body, self.matrix_offset, total);
            if total == 0 {
                body.note(&label("complete"), false);
            }
            for (i, row) in rows
                .iter()
                .enumerate()
                .filter(|(_, r)| !self.gaps || r["status"] != "satisfied")
                .skip(self.matrix_offset)
                .take(PAGE)
            {
                let requirement = &row["requirement"];
                body.divider();
                body.action(
                    &format!("row:{i}"),
                    if row["status"] == "satisfied" {
                        "circle-check"
                    } else {
                        "chevron-right"
                    },
                    &format!(
                        "{} · {}",
                        label(j::text(row, "status")),
                        label(j::text(requirement, "kind"))
                    ),
                );
                body.note(j::text(requirement, "title"), false);
                body.note(
                    &tr_args(
                        "proof.counts",
                        &[
                            ("files", &j::array(row, "files").len().to_string()),
                            ("runs", &j::array(row, "runs").len().to_string()),
                        ],
                    ),
                    false,
                );
            }
        }
        body.divider();
        body.action("checks", "list-checks", &tr("desk.checks"));
        body.action("verification", "circle-check", &tr("desk.verification"));
        body.action("missions", "columns-3", &tr("desk.missions"));
    }

    fn detail(&mut self, body: &mut Body, scope: &mut Scope) {
        if self.custom() {
            body.field(scope, &mut self.title, &label("requirement"), false);
        }
        let row = self.selected();
        let req = &row["requirement"];
        if !row.is_null() {
            body.note(
                &tr_args(
                    "proof.savedStatus",
                    &[("status", &label(j::text(row, "status")))],
                ),
                false,
            );
            if req["kind"] != "extra" {
                body.note(j::text(req, "title"), false);
            }
            if let Some(brief) = req["brief"].as_str().filter(|s| !s.is_empty()) {
                body.note(brief, false);
            }
            if req["ready"] == false {
                body.note(&label("unfinished"), false);
            }
            if row["changed"] == true {
                body.note(&label("changed"), true);
            }
            for file in j::array(row, "files")
                .iter()
                .filter(|file| file["current"] != true || row["changed"] == true)
            {
                body.note(
                    &format!("{} · {}", label("stale"), j::text(file, "path")),
                    true,
                );
            }
            for id in j::array(row, "runs") {
                if !j::array(&self.data, "runs")
                    .iter()
                    .any(|run| run["id"] == *id)
                {
                    body.note(&label("expired"), true);
                }
            }
        }
        body.divider();
        body.note(&label("rule"), false);
        body.action("files", "file-text", &label("chooseFiles"));
        if self.files.is_empty() {
            body.note(&label("noFile"), false);
        }
        for (i, path) in self.files.iter().enumerate() {
            body.note(path, false);
            body.action(&format!("source:{i}"), "chevron-right", &label("openFile"));
        }
        body.action("runs", "list-checks", &label("chooseRuns"));
        if self.runs.is_empty() {
            body.note(&label("noRun"), false);
        }
        self.run_rows(body, true);
        body.divider();
        body.action("save", "save", &label("save"));
        if req["kind"] == "extra" {
            body.action("remove", "trash-2", &label("remove"));
        }
    }

    fn choices(&mut self, body: &mut Body, scope: &mut Scope) {
        body.field(scope, &mut self.filter, &label("filter"), false);
        body.note(&label("filesHint"), false);
        body.action("sheet:back", "check", &label("done"));
        if self.matches.is_empty() {
            body.note(&label("noFiles"), false);
        }
        pages(body, self.offset, self.matches.len());
        for (i, path) in self.matches.iter().enumerate().skip(self.offset).take(PAGE) {
            let file = &self.data["files"][path];
            let captures = j::array(file, "captures")
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>();
            let origin = if !captures.is_empty() {
                tr_args("proof.capture", &[("cards", &captures.join(", "))])
            } else if file["changed"] == true {
                label("working")
            } else if file["committed"] == true {
                tr("changes.committed")
            } else {
                label("retained")
            };
            body.divider();
            body.note(path, false);
            body.action(
                &format!("file:{i}"),
                if self.files.contains(path) {
                    "square-check"
                } else {
                    "square"
                },
                &origin,
            );
            body.action(&format!("open:{i}"), "chevron-right", &label("openFile"));
        }
    }

    fn run_rows(&self, body: &mut Body, linked: bool) {
        let runs = j::array(&self.data, "runs");
        if !linked {
            body.note(&label("runsHint"), false);
            body.action("sheet:back", "check", &label("done"));
            if runs.is_empty() {
                body.note(&label("noRuns"), false);
            }
            pages(body, self.offset, runs.len());
        }
        for (i, run) in runs.iter().enumerate() {
            let selected = self.runs.contains(j::text(run, "id"));
            let show = if linked {
                selected
            } else {
                (self.offset..self.offset + PAGE).contains(&i)
            };
            if !show {
                continue;
            }
            body.divider();
            body.note(&run_label(run), false);
            if run["stale"] == true {
                body.note(&label("outdated"), true);
            } else if run["stamped"] != true {
                body.note(&label("noStamp"), true);
            }
            if let Some(first) = j::array(run, "commands").first() {
                body.note(j::text(first, "command"), false);
            }
            body.action(&format!("run:{i}"), "chevron-right", &label("details"));
            if !linked {
                body.action(
                    &format!("toggle:{i}"),
                    if selected { "square-check" } else { "square" },
                    &label(if selected { "unlink" } else { "link" }),
                );
            }
        }
    }

    fn run(&self, body: &mut Body, index: usize) {
        let run = &self.data["runs"][index];
        body.note(&run_label(run), false);
        body.note(j::text(run, "id"), false);
        if run["verification"] == true {
            body.note(&label("finalRound"), false);
        }
        if run["stale"] == true {
            body.note(&label("outdated"), true);
        } else if run["stamped"] != true {
            body.note(&label("noStamp"), true);
        }
        for command in j::array(run, "commands") {
            body.divider();
            if j::text(command, "command").is_empty() {
                body.note(&label("private"), false);
            } else {
                body.note(j::text(command, "command"), false);
            }
            if command["status"].is_null() {
                body.note(&label("omitted"), true);
                continue;
            }
            let exit = command["exitCode"]
                .as_i64()
                .map_or_else(|| "—".into(), |value| value.to_string());
            body.note(
                &tr_args(
                    "proof.outcome",
                    &[
                        ("status", &checks::status(command)),
                        ("exit", &exit),
                        ("duration", &command["durationMs"].to_string()),
                    ],
                ),
                command["status"] != "passed" || command["exitCode"] != 0,
            );
            if command["partial"] == true {
                body.note(&label("partial"), true);
            }
        }
    }

    fn save(&mut self, ops: &mut SheetOps) {
        let title = self.title.text();
        if self.custom()
            && (title.trim().is_empty()
                || title.trim().len() > 512
                || title.trim().chars().any(char::is_control))
        {
            self.error = Some(label("invalid"));
            return;
        }
        let input = json!({"id":j::text(&self.selected()["requirement"],"id"),"title":title.trim(),"files":self.files,"runs":self.runs});
        self.request(ops, "save", input);
    }
}

impl Sheet for Proof {
    fn title(&self) -> String {
        match self.page {
            Page::Matrix => tr("desk.proof"),
            Page::Detail => label("requirement"),
            Page::Files => label("chooseFiles"),
            Page::Runs => label("chooseRuns"),
            Page::Run(_) => label("details"),
        }
    }
    fn max_width(&self) -> f64 {
        660.0
    }
    fn can_go_back(&self) -> bool {
        !self.pending && self.page != Page::Matrix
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
        let mut body = Body {
            ui,
            cx,
            x,
            y,
            w,
            interactive: interactive && !self.pending,
        };
        if let Some(error) = &self.error {
            body.note(error, true);
            if self.page != Page::Matrix {
                body.action("list", "refresh-cw", &label("discard"));
            }
        }
        if self.pending {
            body.note(&tr("teams.pending"), false);
        } else if self.data.is_null() {
            body.action("list", "refresh-cw", &label("refresh"));
        } else {
            match self.page {
                Page::Matrix => self.matrix(&mut body),
                Page::Detail => self.detail(&mut body, scope),
                Page::Files => self.choices(&mut body, scope),
                Page::Runs => self.run_rows(&mut body, false),
                Page::Run(index) => self.run(&mut body, index),
            }
        }
        body.y - y
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if !self.pending {
            if self.page == Page::Detail && self.custom() {
                self.title.handle_event(cx, event, scope);
            }
            if self.page == Page::Files
                && let Some(FieldEvent::Changed(query) | FieldEvent::Returned(query)) =
                    self.filter.handle_event(cx, event, scope)
            {
                self.filter(&query);
            }
        }
        SheetFlow::Stay
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        self.error = None;
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|v| v.parse::<usize>().ok())
        };
        match id {
            "sheet:back" => {
                self.page = match self.page {
                    Page::Run(_) if self.return_to_runs => Page::Runs,
                    Page::Files | Page::Runs | Page::Run(_) => Page::Detail,
                    _ => Page::Matrix,
                }
            }
            "list" => self.request(ops, "list", json!({})),
            "add" => self.edit(cx, None),
            "gaps" => {
                self.gaps = !self.gaps;
                self.matrix_offset = 0;
            }
            "previous" | "next" => {
                let current = if self.page == Page::Matrix {
                    &mut self.matrix_offset
                } else {
                    &mut self.offset
                };
                *current = if id == "previous" {
                    current.saturating_sub(PAGE)
                } else {
                    *current + PAGE
                };
            }
            "files" => {
                self.page = Page::Files;
                self.filter.set_text(cx, "");
                self.filter("");
            }
            "runs" => {
                self.page = Page::Runs;
                self.offset = 0;
            }
            "save" if self.row.is_none() => self.save(ops),
            "save" | "remove" => {
                let remove = id == "remove";
                let message = if remove {
                    label("removeHint")
                } else {
                    tr_args(
                        "proof.confirm",
                        &[
                            ("files", &self.files.len().to_string()),
                            ("runs", &self.runs.len().to_string()),
                        ],
                    )
                };
                let title = label(id);
                return SheetFlow::Push(Box::new(ConfirmSheet::new(
                    ops, &title, &message, &title, remove, id,
                )));
            }
            "checks" | "verification" | "missions" if self.owns(ops) => {
                let area = match id {
                    "checks" => "checks",
                    "verification" => "verification",
                    _ => "missions",
                };
                desk::launch(ops, self.target.clone(), area);
                return SheetFlow::Close;
            }
            _ => {
                if let Some(i) = index("row:") {
                    self.edit(cx, Some(i));
                } else if let Some(i) = index("file:") {
                    self.error =
                        toggle(&mut self.files, &self.matches[i], &self.data["maxFiles"]).err();
                } else if let Some(i) = index("toggle:") {
                    self.error = toggle(
                        &mut self.runs,
                        j::text(&self.data["runs"][i], "id"),
                        &self.data["maxRuns"],
                    )
                    .err();
                } else if let Some(i) = index("run:") {
                    self.return_to_runs = self.page == Page::Runs;
                    self.page = Page::Run(i);
                } else if let Some(path) = index("open:")
                    .and_then(|i| self.matches.get(i))
                    .or_else(|| index("source:").and_then(|i| self.files.iter().nth(i)))
                {
                    let input = json!({"path":path});
                    self.request(ops, "locate", input);
                } else {
                    self.error = Some(tr("work.unavailable"));
                }
            }
        }
        SheetFlow::Stay
    }

    fn on_deliver(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if value == true && !self.pending {
            if tag == "save" {
                self.save(ops);
            } else if tag == "remove" {
                let input = json!({"id":self.selected()["requirement"]["id"],"confirmed":true});
                self.request(ops, "remove", input);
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
        self.pending = false;
        match desk::result(ops, &self.target, result) {
            Err(error) => {
                self.error = Some(match error.as_str() {
                    "Invalid requirement" => label("invalid"),
                    "Too many requirements" => label("tooMany"),
                    "Proof matrix too large" => label("tooLarge"),
                    _ => error,
                })
            }
            Ok(data) if !self.owns(ops) || data["projectId"] != self.project => {
                self.error = Some(tr("work.unavailable"))
            }
            Ok(data) if tag == "locate" => {
                let path = j::text(data, "path");
                let file = j::text(data, "file");
                if !file.is_empty()
                    && self.data["files"].get(file).is_some()
                    && (path == file
                        || path
                            .strip_suffix(file)
                            .is_some_and(|tail| tail.ends_with('/')))
                    && !path.contains([':', '#', '?', '%', '\\'])
                    && !path.chars().any(char::is_control)
                    && path
                        .split('/')
                        .all(|part| !matches!(part, "" | "." | ".." | "~"))
                {
                    inbox::open_destination(
                        ops,
                        UiEffect::OpenFile {
                            host_id: self.target.server_id.clone(),
                            workspace_id: self.target.workspace_id.clone(),
                            path: path.to_owned(),
                        },
                    );
                    return SheetFlow::Close;
                }
                self.error = Some(tr("work.unavailable"));
            }
            Ok(data) => {
                self.data = data.clone();
                self.matrix_offset = 0;
                self.matches.clear();
                if tag != "list" {
                    ops.toast(label("saved"), false);
                }
                if let Some(index) = j::array(data, "rows")
                    .iter()
                    .position(|row| row["requirement"]["id"] == data["selected"])
                {
                    self.edit(cx, Some(index));
                } else {
                    self.page = Page::Matrix;
                    self.row = None;
                }
            }
        }
        SheetFlow::Stay
    }
}
