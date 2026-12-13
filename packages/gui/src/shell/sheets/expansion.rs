//! Owner decisions for blocked OMP workers. No polling while a decision is open:
//! the confirmation always refers to the worker and files the user inspected.
use super::{ConfirmSheet, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(project) =
        inbox::session_owner(&ui.state, &target).and_then(|(host, _)| desk::project(host, &target))
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Expansion {
        location: desk::location(ui, &target),
        project: project.to_owned(),
        target,
        data: Value::Null,
        selected: None,
        pending: false,
        error: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.request(&mut ops, "list");
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

struct Expansion {
    location: String,
    project: String,
    target: PanelTarget,
    data: Value,
    selected: Option<usize>,
    pending: bool,
    error: Option<String>,
}

fn files(row: &Value, key: &str) -> String {
    j::array(row, key)
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

fn name(row: &Value) -> String {
    format!("#{} · {}", row["id"], j::text(row, "title"))
}

fn scopes(row: &Value) -> String {
    let mut current = files(row, "files");
    if current.is_empty() {
        current = tr("expansion.readOnly");
    }
    format!(
        "{}\n{current}\n\n{}\n{}",
        tr("expansion.current"),
        tr("expansion.extra"),
        files(row, "additional")
    )
}

fn error_text(error: String) -> String {
    match error.as_str() {
        "OMP scope exceeds the active profile" => tr("expansion.profile"),
        "Invalid OMP scope files" => tr("expansion.invalid"),
        "The project's managed team is at its concurrency limit"
        | "A busy worker already owns one of these files" => tr("expansion.busy"),
        "Mission provider changed" => tr("expansion.provider"),
        _ => error,
    }
}

impl Expansion {
    fn owns(&self, ops: &SheetOps) -> bool {
        inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, _)| {
            host.supports("missionControl")
                && desk::project(host, &self.target) == Some(self.project.as_str())
        })
    }

    fn row(&self) -> Option<&Value> {
        j::array(&self.data, "requests").get(self.selected?)
    }

    fn request(&mut self, ops: &mut SheetOps, action: &str) {
        let mut input = json!({"action":action,"projectId":self.project});
        if action != "list" {
            let Some(row) = self.row() else { return };
            input["revision"] = self.data["revision"].clone();
            for key in ["id", "workerId", "turnId", "requestId"] {
                input[key] = row[key].clone();
            }
        }
        self.pending =
            self.owns(ops) && desk::request(ops, &self.target, "expansion", input, action);
        self.error = (!self.pending).then(|| tr("work.unavailable"));
    }

    fn list(&self, body: &mut Body) {
        body.note(&self.location, false);
        body.action("list", "refresh-cw", &tr("expansion.refresh"));
        body.action("missions", "list", &tr("desk.missions"));
        let rows = j::array(&self.data, "requests");
        let unavailable = j::int(&self.data, "unavailable", 0);
        if unavailable > 0 {
            body.note(
                &tr_args(
                    "expansion.unavailable",
                    &[("count", &unavailable.to_string())],
                ),
                true,
            );
        }
        if rows.is_empty() && unavailable == 0 {
            body.note(&tr("expansion.empty"), false);
            return;
        }
        body.divider();
        let list = desk::ListRows::new(body.ui, body.cx);
        for (i, row) in rows.iter().enumerate() {
            let title = format!("+{} · {}", j::array(row, "additional").len(), name(row));
            let id = format!("row:{i}");
            list.draw(
                body.ui,
                body.cx,
                rect(body.x, body.y, body.w, list.height),
                body.interactive.then_some(id.as_str()),
                Some("file"),
                &title,
                j::text(row, "reason"),
            );
            body.y += list.height;
        }
    }

    fn detail(&self, body: &mut Body, row: &Value) {
        body.note(&self.location, false);
        body.note(&name(row), false);
        body.note(
            &format!(
                "{} · {} · {}",
                j::text(row, "provider"),
                j::text(row, "model"),
                j::text(row, "workerId")
            ),
            false,
        );
        body.divider();
        body.note(
            &format!("{}\n{}", tr("expansion.reason"), j::text(row, "reason")),
            false,
        );
        if !j::text(row, "progress").is_empty() {
            body.note(
                &format!("{}\n{}", tr("expansion.progress"), j::text(row, "progress")),
                false,
            );
        }
        body.divider();
        body.note(&scopes(row), false);
        body.divider();
        let conflicts = j::array(row, "conflicts");
        if conflicts.is_empty() {
            body.note(&tr("expansion.approveHint"), false);
            body.action("approve", "play", &tr("expansion.approve"));
        } else {
            let cards = conflicts
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ");
            body.note(&tr_args("expansion.conflict", &[("cards", &cards)]), true);
        }
        body.action("refuse", "x", &tr("expansion.refuse"));
    }
}

impl Sheet for Expansion {
    fn title(&self) -> String {
        tr(if self.selected.is_some() {
            "expansion.review"
        } else {
            "desk.expansion"
        })
    }

    fn can_go_back(&self) -> bool {
        self.selected.is_some() && !self.pending
    }
    fn max_width(&self) -> f64 {
        620.0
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
        if self.pending {
            body.note(&tr("teams.pending"), false);
        } else if let Some(error) = &self.error {
            body.note(error, true);
            body.action("list", "refresh-cw", &tr("expansion.refresh"));
            body.action("missions", "list", &tr("desk.missions"));
        } else if let Some(row) = self.row() {
            self.detail(&mut body, row);
        } else {
            self.list(&mut body);
        }
        body.y - y
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        match id {
            "sheet:back" => self.selected = None,
            "list" => self.request(ops, "list"),
            "missions" => {
                if !self.owns(ops) {
                    self.error = Some(tr("work.unavailable"));
                    return SheetFlow::Stay;
                }
                desk::launch(ops, self.target.clone(), "missions");
                return SheetFlow::Close;
            }
            "approve" | "refuse" if self.error.is_none() => {
                if let Some(row) = self.row() {
                    let approve = id == "approve";
                    if approve && !j::array(row, "conflicts").is_empty() {
                        return SheetFlow::Stay;
                    }
                    let hint = tr(if approve {
                        "expansion.approveHint"
                    } else {
                        "expansion.refuseHint"
                    });
                    let label = tr(if approve {
                        "expansion.approve"
                    } else {
                        "expansion.refuse"
                    });
                    let message = format!(
                        "{}\n{}\n{} · {}\n\n{}\n\n{hint}",
                        self.location,
                        name(row),
                        j::text(row, "provider"),
                        j::text(row, "model"),
                        scopes(row)
                    );
                    return SheetFlow::Push(Box::new(ConfirmSheet::new(
                        ops,
                        &tr("expansion.review"),
                        &message,
                        &label,
                        true,
                        id,
                    )));
                }
            }
            _ => {
                if let Some(index) = id
                    .strip_prefix("row:")
                    .and_then(|v| v.parse::<usize>().ok())
                    && index < j::array(&self.data, "requests").len()
                {
                    self.selected = Some(index);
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
        if !self.pending
            && self.error.is_none()
            && value == true
            && matches!(tag, "approve" | "refuse")
        {
            self.request(ops, tag);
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
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(error_text(error)),
            Ok(data) if self.owns(ops) && data["projectId"] == self.project => {
                if tag == "list" && data["requests"].is_array() && data["revision"].is_string() {
                    self.data = data.clone();
                    self.selected = None;
                } else if matches!(tag, "approve" | "refuse")
                    && data["queued"] == (tag == "approve")
                    && self.row().is_some_and(|row| data["id"] == row["id"])
                {
                    ops.toast(
                        tr(if tag == "approve" {
                            "expansion.queued"
                        } else {
                            "expansion.refused"
                        }),
                        false,
                    );
                    self.selected = None;
                    self.request(ops, "list");
                } else {
                    self.error = Some(tr("work.unavailable"));
                }
            }
            _ => self.error = Some(tr("work.unavailable")),
        }
        SheetFlow::Stay
    }
}
