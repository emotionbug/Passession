//! Recovery selects a fresh wave only. Decisions and stops stay with the mission
//! board, including when another device reviewed the preceding attempt.
use super::{ConfirmSheet, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body};
use crate::common::{PanelTarget, UiContext, json as j, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE: usize = 8;

fn label(key: &str) -> String {
    tr(&format!("recovery.{key}"))
}

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(binding) = desk::binding::Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Recovery {
        binding,
        location: desk::location(ui, &target),
        target,
        board: Value::Null,
        preview: Value::Null,
        page: Page::Board,
        offset: 0,
        pending: false,
        error: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.request(&mut ops, "get", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Board,
    Preview,
    Before,
    Step(usize),
}

struct Recovery {
    binding: desk::binding::Session,
    location: String,
    target: PanelTarget,
    board: Value,
    preview: Value,
    page: Page,
    offset: usize,
    pending: bool,
    error: Option<String>,
}

fn numbers(ids: &[Value]) -> String {
    ids.iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe(card: &Value) -> String {
    let state = if card["held"] == true {
        tr("missions.held")
    } else if card["paused"] == true {
        tr("missions.paused")
    } else if card["queued"] == true {
        tr("missions.queued")
    } else {
        tr(&format!("missions.lane.{}", j::text(card, "lane")))
    };
    let mut description = format!("#{} · {} · {state}", card["id"], j::text(card, "title"));
    if let Some(outcome) = card["outcome"].as_str() {
        let result = tr(&format!("missions.outcome.{outcome}"));
        description.push_str(&format!(
            "\n{} · {result}",
            tr_args("recovery.attempt", &[("n", &card["tries"].to_string())])
        ));
    }
    description
}

fn scopes(spec: &Value) -> String {
    let paths = j::array(spec, "scopes");
    let files = if paths.is_empty() {
        tr("missions.readOnly")
    } else {
        paths
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "{} · {}\n{files}",
        j::text(spec, "provider"),
        j::text(spec, "model")
    )
}

fn checkpoint(cp: &Value) -> String {
    format!(
        "#{} · {}\n{} · {}",
        cp["root"],
        j::text(cp, "title"),
        j::text(cp, "at"),
        tr_args("recovery.count", &[("n", &cp["count"].to_string())])
    )
}

fn selection(data: &Value) -> Value {
    if let Some(id) = data["checkpoint"]["id"].as_str() {
        json!({"checkpointId":id})
    } else {
        json!({"id":data["id"]})
    }
}

fn summary(data: &Value) -> String {
    let mut lines = Vec::new();
    for key in ["run", "reset", "preserved", "shared"] {
        let ids = j::array(data, key);
        if !ids.is_empty() {
            lines.push(tr_args(
                &format!("recovery.{key}"),
                &[("ids", &numbers(ids))],
            ));
        }
    }
    if data["unchecked"].as_u64().is_some_and(|v| v > 0) {
        lines.push(tr_args(
            "recovery.unchecked",
            &[("n", &data["unchecked"].to_string())],
        ));
    }
    lines.join("\n")
}

impl Recovery {
    fn owns(&self, ops: &SheetOps) -> bool {
        self.binding.live(&ops.state, &self.target).is_some()
    }

    fn request(&mut self, ops: &mut SheetOps, action: &str, mut input: Value) {
        input["projectId"] = json!(self.binding.project);
        input["action"] = json!(action);
        self.pending =
            self.owns(ops) && desk::request(ops, &self.target, "recovery", input, action);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn rows(&self) -> &[Value] {
        match self.page {
            Page::Board => j::array(&self.board, "cards"),
            Page::Before => j::array(&self.preview, "before"),
            Page::Preview | Page::Step(_) => j::array(&self.preview, "cards"),
        }
    }

    fn draw_board(&self, body: &mut Body) {
        body.note(&label("intro"), false);
        let checkpoints = j::array(&self.board, "checkpoints");
        if !checkpoints.is_empty() {
            body.note(&label("history"), false);
            for (i, cp) in checkpoints.iter().enumerate() {
                body.action(&format!("checkpoint:{i}"), "history", &checkpoint(cp));
            }
            body.divider();
        }
        if self.rows().is_empty() {
            body.note(&tr("missions.empty"), false);
        } else {
            body.note(&label("select"), false);
        }
    }

    fn draw_preview(&self, body: &mut Body) {
        let data = &self.preview;
        if !data["checkpoint"].is_null() {
            body.note(&checkpoint(&data["checkpoint"]), false);
            body.action("before", "history", &label("before"));
        } else {
            body.note(
                &tr_args("recovery.root", &[("id", &data["id"].to_string())]),
                false,
            );
        }
        if let Some(reason) = data["reason"].as_str() {
            body.note(
                &label(&format!("reason.{reason}")),
                matches!(reason, "stale" | "oldResult" | "foreign" | "shared"),
            );
        }
        let overview = summary(data);
        if !overview.is_empty() {
            body.note(&overview, false);
        }
        if data["token"].is_string() {
            if let Some(goal) = data["goal"].as_str().filter(|s| !s.is_empty()) {
                body.note(goal, false);
            }
            body.note(&label("review"), false);
            body.action("confirm", "play", &self.run_label());
        }
        if !self.rows().is_empty() {
            body.divider();
            body.note(&label("affected"), false);
        }
    }

    fn draw_rows(&self, body: &mut Body) {
        let rows = self.rows();
        for (i, card) in rows.iter().enumerate().skip(self.offset).take(PAGE) {
            if card["foreign"] == true {
                body.note(
                    &format!("#{} · {}", card["id"], tr("missions.otherDirectory")),
                    true,
                );
                continue;
            }
            if self.page == Page::Before {
                body.note(&describe(card), false);
                if let Some(capture) = card["capture"]["id"].as_str() {
                    let changed = card["capture"]["changed"].to_string();
                    body.note(
                        &tr_args("recovery.captured", &[("count", &changed), ("id", capture)]),
                        false,
                    );
                    if card["capture"]["partial"] == true {
                        body.note(&label("partial"), true);
                    }
                } else if card["worker"].is_string() {
                    body.note(&label("noCapture"), false);
                }
                if card["worker"].is_string() {
                    body.action(
                        &format!("worker:{i}"),
                        "chevron-right",
                        &tr("missions.open"),
                    );
                }
                body.divider();
            } else {
                let icon = if card["lane"] == "blocked" {
                    "refresh-cw"
                } else {
                    "chevron-right"
                };
                body.action(&format!("step:{i}"), icon, &describe(card));
            }
        }
        if self.offset > 0 {
            body.action("previous", "chevron-left", &label("previous"));
        }
        if self.offset + PAGE < rows.len() {
            body.action("next", "chevron-right", &label("next"));
        }
    }

    fn draw_step(&self, body: &mut Body, index: usize) {
        let card = &self.rows()[index];
        let spec = &card["spec"];
        body.note(&describe(card), false);
        body.note(&scopes(spec), false);
        let deps = j::array(spec, "depends");
        if !deps.is_empty() {
            body.note(
                &format!("{} · {}", tr("missions.prerequisites"), numbers(deps)),
                false,
            );
        }
        if let Some(brief) = spec["brief"].as_str().filter(|s| !s.is_empty()) {
            body.note(brief, false);
        }
        if card["worker"].is_string() {
            body.action(
                &format!("worker:{index}"),
                "chevron-right",
                &tr("missions.open"),
            );
            let set = &card["capture"];
            if let Some(id) = set["id"].as_str() {
                let files = j::array(set, "files");
                let paths = files
                    .iter()
                    .filter(|f| f["changed"] == true)
                    .map(|f| j::text(f, "path"))
                    .collect::<Vec<_>>();
                body.note(
                    &tr_args(
                        "recovery.captured",
                        &[("count", &paths.len().to_string()), ("id", id)],
                    ),
                    false,
                );
                if !paths.is_empty() {
                    body.note(&paths.join("\n"), false);
                }
                if set["omitted"] != 0 || files.iter().any(|f| f["conflict"] == true) {
                    body.note(&label("partial"), true);
                }
                body.action("changes", "git-pull-request", &tr("desk.changes"));
            } else {
                body.note(&label("noCapture"), false);
            }
        }
    }

    fn run_label(&self) -> String {
        label(if self.preview["checkpoint"].is_null() {
            "start"
        } else {
            "resume"
        })
    }

    fn confirm(&self, ops: &SheetOps) -> SheetFlow {
        let mut message = format!(
            "{}\n{}\n\n{}\n{}",
            self.location,
            summary(&self.preview),
            label("review"),
            tr("missions.startHint")
        );
        for card in self
            .rows()
            .iter()
            .filter(|card| j::array(&self.preview, "run").contains(&card["id"]))
        {
            message.push_str(&format!(
                "\n\n{}\n{}",
                describe(card),
                scopes(&card["spec"])
            ));
        }
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &self.run_label(),
            &message,
            &label("queue"),
            !j::array(&self.preview, "reset").is_empty(),
            "queue",
        )))
    }
}

impl Sheet for Recovery {
    fn title(&self) -> String {
        match self.page {
            Page::Board => tr("desk.recovery"),
            Page::Preview => label("preview"),
            Page::Before => label("before"),
            Page::Step(_) => tr("missions.card"),
        }
    }

    fn can_go_back(&self) -> bool {
        self.page != Page::Board && !self.pending
    }

    fn max_width(&self) -> f64 {
        640.0
    }

    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        _scope: &mut Scope,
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
        body.note(&self.location, false);
        if let Some(error) = &self.error {
            body.note(error, true);
        }
        if self.pending {
            body.note(&tr("missions.pending"), false);
            return body.y - y;
        }
        if matches!(self.page, Page::Board | Page::Preview) {
            body.action("refresh", "refresh-cw", &tr("missions.refresh"));
            body.action("missions", "columns-3", &label("missions"));
        }
        match self.page {
            Page::Board if self.board.is_null() => return body.y - y,
            Page::Board => self.draw_board(&mut body),
            Page::Preview => self.draw_preview(&mut body),
            Page::Before => body.note(&label("snapshot"), false),
            Page::Step(i) => {
                self.draw_step(&mut body, i);
                return body.y - y;
            }
        }
        self.draw_rows(&mut body);
        body.y - y
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        self.error = None;
        let index = |prefix: &str| id.strip_prefix(prefix)?.parse::<usize>().ok();
        match id {
            "sheet:back" => match self.page {
                Page::Board => return SheetFlow::Close,
                Page::Preview => {
                    self.page = Page::Board;
                    self.preview = Value::Null;
                    self.request(ops, "get", json!({}));
                }
                Page::Before => {
                    self.page = Page::Preview;
                    self.offset = 0;
                }
                Page::Step(_) => self.page = Page::Preview,
            },
            "refresh" if self.page == Page::Preview => {
                self.request(ops, "preview", selection(&self.preview))
            }
            "refresh" => self.request(ops, "get", json!({})),
            "missions" | "changes" => {
                if self.owns(ops) {
                    desk::launch(
                        ops,
                        self.target.clone(),
                        if id == "missions" {
                            "missions"
                        } else {
                            "changes"
                        },
                    );
                    return SheetFlow::Close;
                }
                self.error = Some(tr("work.unavailable"));
            }
            "previous" => self.offset = self.offset.saturating_sub(PAGE),
            "next" if self.offset + PAGE < self.rows().len() => self.offset += PAGE,
            "before" => {
                self.page = Page::Before;
                self.offset = 0;
            }
            "confirm" if self.preview["token"].is_string() && self.page == Page::Preview => {
                return self.confirm(ops);
            }
            _ => {
                if let Some(i) = index("checkpoint:") {
                    self.request(
                        ops,
                        "preview",
                        json!({"checkpointId":self.board["checkpoints"][i]["id"]}),
                    );
                } else if let Some(i) = index("step:").filter(|i| *i < self.rows().len()) {
                    if self.page == Page::Board {
                        self.request(
                            ops,
                            "preview",
                            json!({"id":self.rows()[i]["id"],"revision":self.board["revision"]}),
                        );
                    } else {
                        self.page = Page::Step(i);
                    }
                } else if let Some(i) = index("worker:") {
                    let target = self
                        .rows()
                        .get(i)
                        .and_then(|row| {
                            inbox::session(
                                &ops.state,
                                &self.target.server_id,
                                j::text(row, "worker"),
                            )
                        })
                        .filter(|t| {
                            t.workspace_id == self.target.workspace_id && t.cwd == self.target.cwd
                        });
                    if let Some(target) = target
                        && self.owns(ops)
                    {
                        inbox::navigate(ops, target, false);
                    } else {
                        self.error = Some(tr("missions.workerUnavailable"));
                    }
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
        if tag == "queue"
            && value == true
            && !self.pending
            && self.page == Page::Preview
            && self.preview["token"].is_string()
        {
            let mut input = selection(&self.preview);
            input["revision"] = self.preview["revision"].clone();
            input["token"] = self.preview["token"].take();
            self.request(ops, "confirm", input);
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
        self.pending = false;
        if !self.owns(ops) {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Ok(data) if data["projectId"] == self.binding.project => {
                self.offset = 0;
                match tag {
                    "get" => self.board = data.clone(),
                    "preview" => {
                        self.preview = data.clone();
                        self.page = Page::Preview;
                    }
                    "confirm" => {
                        ops.toast(
                            tr_args(
                                "recovery.queued",
                                &[("ids", &numbers(j::array(data, "queued")))],
                            ),
                            false,
                        );
                        self.preview = Value::Null;
                        self.page = Page::Board;
                        self.request(ops, "preview", json!({"checkpointId":data["checkpointId"]}));
                    }
                    _ => (),
                }
            }
            Ok(_) => self.error = Some(tr("work.unavailable")),
            Err(error) => {
                self.preview["token"] = Value::Null;
                self.error = Some(
                    if result
                        .as_ref()
                        .is_ok_and(|r| r["error"] == "Recovery preview changed or expired")
                    {
                        tr("desk.errors.preview")
                    } else if tag == "confirm" && result.is_err() {
                        format!("{error}\n{}", label("unknown"))
                    } else {
                        error
                    },
                );
            }
        }
        SheetFlow::Stay
    }
}
