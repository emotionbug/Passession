//! Passive recommendations. Send only an opaque review token and revision back;
//! progress, stop, retry and diagnostics live in the shared test explorer.
use super::{Sheet, SheetFlow, SheetOps, apply_ops, checks, desk, inbox, workflows::Body};
use crate::{
    common::{PanelTarget, UiContext, json as j, tr, tr_args},
    shell::{PaseoShell, ui::Ui},
};
use makepad_widgets::{Cx, Cx2d, Scope};
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE: usize = 6;

fn label(key: &str) -> String {
    tr(&format!("selection.{key}"))
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(project) =
        inbox::session_owner(&ui.state, &target).and_then(|(host, _)| desk::project(host, &target))
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Selection {
        project: project.to_owned(),
        location: desk::location(ui, &target),
        target,
        data: Value::Null,
        offset: 0,
        pending: false,
        token: None,
        error: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.request(&mut ops, "scan", None);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

struct Selection {
    target: PanelTarget,
    project: String,
    location: String,
    data: Value,
    offset: usize,
    pending: bool,
    token: Option<String>,
    error: Option<String>,
}

impl Selection {
    fn owns(&self, ops: &SheetOps) -> bool {
        inbox::session_owner(&ops.state, &self.target)
            .and_then(|(host, _)| desk::project(host, &self.target))
            == Some(self.project.as_str())
    }

    fn request(&mut self, ops: &mut SheetOps, action: &str, token: Option<String>) {
        self.error = None;
        let input = json!({"action":action,"projectId":self.project,"revision":self.data["revision"],"token":token});
        self.pending =
            self.owns(ops) && desk::request(ops, &self.target, "selection", input, action);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn rows(&self) -> usize {
        let plan = &self.data["plan"];
        j::array(plan, "selected")
            .iter()
            .map(|item| j::array(item, "reasons").len())
            .sum::<usize>()
            + j::array(plan, "gaps").len()
    }

    fn draw_plan(&self, body: &mut Body) {
        let plan = &self.data["plan"];
        let selected = j::array(plan, "selected");
        let gaps = j::array(plan, "gaps");
        body.note(
            &tr_args(
                "selection.summary",
                &[
                    ("changed", &plan["changed"].to_string()),
                    ("selected", &selected.len().to_string()),
                    ("candidates", &plan["candidates"].to_string()),
                ],
            ),
            false,
        );
        body.note(&label("scope"), false);
        if plan["partial"] == true {
            body.note(&label("partial"), true);
        }
        if plan["changed"] == 0 {
            body.note(&label("empty"), false);
        }
        if !gaps.is_empty() || plan["partial"] == true {
            body.note(&label("fallback"), true);
        }
        if !self.data["active"].is_null() {
            body.note(&label("busy"), false);
        } else if !selected.is_empty() && self.error.is_none() {
            body.action(
                "preview",
                "play",
                &tr_args("checks.review", &[("count", &selected.len().to_string())]),
            );
        }
        let rows = self.rows();
        if rows == 0 {
            return;
        }
        body.divider();
        if rows > PAGE {
            body.note(
                &format!(
                    "{}–{} / {rows}",
                    self.offset + 1,
                    (self.offset + PAGE).min(rows)
                ),
                false,
            );
            if self.offset > 0 {
                body.action("previous", "chevron-left", &tr("checks.previous"));
            }
        }
        let page = self.offset..self.offset + PAGE;
        let mut offset = 0;
        for test in selected {
            let reasons = j::array(test, "reasons");
            for (i, reason) in reasons.iter().enumerate() {
                if !page.contains(&(offset + i)) {
                    continue;
                }
                if i == 0 || offset + i == self.offset {
                    body.note(j::text(test, "command"), false);
                }
                let chain = j::array(reason, "chain");
                let key = if reason["inferred"] == true {
                    "inferred"
                } else if chain.len() == 1 {
                    "changedTest"
                } else {
                    "imports"
                };
                let files = chain
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" → ");
                body.note(&format!("{} · {files}", label(key)), false);
            }
            offset += reasons.len();
        }
        for (i, gap) in gaps.iter().enumerate() {
            if page.contains(&(offset + i)) {
                body.note(
                    &format!("{} · {}", label("gap"), gap.as_str().unwrap_or_default()),
                    true,
                );
            }
        }
        if page.end < rows {
            body.action("next", "chevron-right", &tr("checks.next"));
        }
    }
}

impl Sheet for Selection {
    fn title(&self) -> String {
        tr("desk.selection")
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
        body.note(&self.location, false);
        if self.pending {
            body.note(&tr("teams.pending"), false);
        } else {
            if let Some(error) = &self.error {
                body.note(error, true);
            }
            body.action("scan", "refresh-cw", &label("scan"));
            body.action("checks", "list", &tr("desk.checks"));
            if !self.data.is_null() {
                self.draw_plan(&mut body);
            }
        }
        body.y - y
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        match id {
            "scan" | "preview" => self.request(ops, id, None),
            "checks" if self.owns(ops) => {
                desk::launch(ops, self.target.clone(), "checks");
                return SheetFlow::Close;
            }
            "checks" => self.error = Some(tr("work.unavailable")),
            "previous" => self.offset = self.offset.saturating_sub(PAGE),
            "next" if self.offset + PAGE < self.rows() => self.offset += PAGE,
            _ => (),
        }
        SheetFlow::Stay
    }

    fn on_response(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        response: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        self.pending = false;
        if !self.owns(ops) {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, response) {
            Err(error) => {
                self.error = Some(
                    if error == "Test selection requires a readable Git checkout" {
                        label("git")
                    } else {
                        error
                    },
                )
            }
            Ok(data) if tag == "scan" && data["projectId"] == self.project => {
                self.data = data.clone();
                self.offset = 0;
            }
            Ok(data) if tag == "preview" => {
                if let Some((token, flow)) = checks::review(ops, &self.location, data) {
                    self.token = Some(token);
                    return flow;
                }
                self.error = Some(tr("work.unavailable"));
            }
            Ok(data) if tag == "confirm" && data["active"]["id"].is_string() => {
                desk::launch(ops, self.target.clone(), "checks");
                return SheetFlow::Close;
            }
            _ => self.error = Some(tr("work.unavailable")),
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
        if tag == "execute"
            && let Some(token) = self.token.take()
            && value == true
            && !self.pending
        {
            self.request(ops, "confirm", Some(token));
        }
        SheetFlow::Stay
    }
}
