//! Session-scoped LSP analysis. Opening a sheet or picking a file never starts
//! a language server. Each lookup previews the exact host tool and source first.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, desk, inbox,
    review_center::Observation, workflows::Body,
};
use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect, json as j, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreState};
use serde_json::{Value, json};

const PAGE: usize = 8;
const GROUPS: [&str; 5] = ["definitions", "types", "references", "callers", "callees"];

pub(super) fn available(state: &CoreState, target: &PanelTarget) -> bool {
    desk::tools(state, target).any(|(area, _)| area == "symbols")
}

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    open_at(shell, cx, ui, target, "", "", "");
}

pub(super) fn open_at(
    shell: &mut PsessShell,
    _cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    path: &str,
    symbol: &str,
    revision: &str,
) {
    let Some((host, _)) = inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(project) = desk::project(host, &target).filter(|_| available(&ui.state, &target))
    else {
        ui.toast(tr("desk.update"), true);
        return;
    };
    shell.data.overlays.open_sheet(Box::new(Symbols {
        location: desk::location(ui, &target),
        project: project.to_owned(),
        target,
        path: Field::new(path, &tr("impact.path")),
        symbol: Field::new(symbol, &tr("symbols.filter")),
        position: Field::new("", &tr("symbols.position")),
        revision: revision.to_owned(),
        pending: None,
        approval: Value::Null,
        cancelling: false,
        error: None,
        files: Value::Null,
        report: Value::Null,
        offset: 0,
        group: 0,
    }));
}

fn point(text: &str) -> Result<Value, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    let parse = |value: &str| value.trim().parse::<u32>().ok().filter(|n| *n != 0);
    if let Some((line, column)) = text.split_once(':')
        && let (Some(line), Some(column)) = (parse(line), parse(column))
    {
        return Ok(json!({"line":line,"column":column}));
    }
    Err(tr("symbols.positionError"))
}

fn location(path: &str, point: &Value) -> String {
    if point.is_null() {
        path.to_owned()
    } else {
        format!("{path}:{}:{}", point["line"], point["column"])
    }
}

fn pages(b: &mut Body, offset: usize, total: usize) {
    if offset > 0 {
        b.action("previous", "chevron-left", &tr("impact.previous"));
    }
    if offset + PAGE < total {
        b.action("next", "chevron-right", &tr("impact.next"));
    }
}

fn label(key: &str) -> String {
    tr(&format!("symbols.{key}"))
}

struct Pending {
    action: &'static str,
    input: Value,
    _request: Observation,
}

struct Symbols {
    target: PanelTarget,
    project: String,
    location: String,
    path: Field,
    symbol: Field,
    position: Field,
    revision: String,
    pending: Option<Pending>,
    approval: Value,
    cancelling: bool,
    error: Option<String>,
    files: Value,
    report: Value,
    group: usize,
    offset: usize,
}

impl Symbols {
    fn active(&self, ops: &SheetOps) -> bool {
        inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, _)| {
            desk::project(host, &self.target) == Some(self.project.as_str())
                && available(&ops.state, &self.target)
        })
    }

    fn request(&mut self, ops: &mut SheetOps, action: &'static str, mut input: Value) {
        if !self.active(ops) {
            self.error = Some(tr("work.unavailable"));
            return;
        }
        input["action"] = json!(action);
        input["projectId"] = json!(self.project);
        if desk::request(ops, &self.target, "symbols", input.clone(), action) {
            let id = ops.requests.last().expect("desk request tracked").0.clone();
            self.pending = Some(Pending {
                action,
                input,
                _request: Observation(ops.core.clone(), id),
            });
        }
    }

    fn cancel(&mut self, ops: &mut SheetOps) {
        if self.cancelling {
            return;
        }
        if let Some(token) = self.approval["token"].as_str() {
            let _ = desk::request(
                ops,
                &self.target,
                "symbols",
                json!({"action":"cancel","projectId":self.project,"token":token}),
                "cancel",
            );
            self.approval = Value::Null;
        }
        self.cancelling = self.pending.is_some();
    }

    fn preview(&mut self, ops: &mut SheetOps, point: Value) {
        let path = self.path.text();
        if path.trim().is_empty() {
            self.error = Some(tr("symbols.choose"));
            return;
        }
        let mut input =
            json!({"path":path.trim(),"symbol":self.symbol.text().trim(),"point":point});
        if !self.revision.is_empty() {
            input["revision"] = json!(self.revision);
        }
        self.request(ops, "preview", input);
    }

    fn locate(&mut self, ops: &mut SheetOps, site: &Value) {
        self.request(ops,"locate",json!({"path":site["path"],"line":site["line"],"column":site["column"],"revision":site["revision"],"origin":self.report["path"],"originRevision":self.report["revision"]}));
    }

    fn confirm(&mut self, ops: &SheetOps, preview: &Value) -> SheetFlow {
        let text = format!(
            "{}\n{}\n{} · {}\n{}\n\n{}",
            self.location,
            location(j::text(preview, "path"), &preview["point"]),
            j::text(preview, "server"),
            j::text(preview, "symbol"),
            j::text(preview, "executable"),
            tr("symbols.warning")
        );
        self.approval = preview.clone();
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &tr("symbols.start"),
            &text,
            &tr("symbols.trust"),
            false,
            j::text(preview, "token"),
        )))
    }

    fn search(&mut self, b: &mut Body, scope: &mut Scope) {
        b.note(&tr("symbols.hint"), false);
        b.field(scope, &mut self.path, &tr("impact.path"), false);
        b.action("files", "search", &tr("impact.search"));
        if !self.files.is_null() {
            let paths = j::array(&self.files, "paths");
            if paths.is_empty() {
                b.note(&tr("impact.noFiles"), false);
            }
            for (i, path) in paths.iter().enumerate().skip(self.offset).take(PAGE) {
                b.action(
                    &format!("file:{i}"),
                    "file-text",
                    path.as_str().unwrap_or_default(),
                );
            }
            pages(b, self.offset, paths.len());
            if self.files["partial"] == true {
                b.note(&tr("impact.refine"), false);
            }
        }
        b.field(scope, &mut self.symbol, &tr("symbols.filter"), false);
        b.field(scope, &mut self.position, &tr("symbols.position"), false);
        b.note(&tr("symbols.selection"), false);
        b.action("preview", "waypoints", &tr("symbols.preview"));
        b.divider();
        b.action("impact", "search", &tr("symbols.text"));
    }

    fn results(&self, b: &mut Body) {
        let report = &self.report;
        let summary = tr_args(
            "symbols.coverage",
            &[
                ("server", j::text(report, "server")),
                ("count", &report["scanned"].to_string()),
            ],
        );
        b.note(&summary, false);
        if report["partial"] == true {
            b.note(&tr("symbols.partial"), true);
        }
        let origin = location(j::text(report, "path"), &report["point"]);
        if report["point"].is_null() {
            b.note(&origin, false);
            let items = j::array(report, "symbols");
            b.note(
                &tr(if items.is_empty() {
                    "symbols.noMatch"
                } else {
                    "symbols.pick"
                }),
                false,
            );
            for (i, item) in items.iter().enumerate().skip(self.offset).take(PAGE) {
                b.action(
                    &format!("pick:{i}"),
                    "waypoints",
                    &location(j::text(item, "name"), &item["point"]),
                );
            }
            pages(b, self.offset, items.len());
            return;
        }
        b.action("origin", "file-text", &origin);
        let results = &report["results"];
        let hover = &results["hover"];
        b.note(&tr("symbols.hover"), false);
        if let Some(issue) = hover["issue"].as_str() {
            b.note(&label(issue), true);
        } else if let Some(text) = hover["text"].as_str().filter(|s| !s.is_empty()) {
            b.note(text, false);
        } else {
            b.note(&tr("symbols.empty"), false);
        }
        if hover["partial"] == true {
            b.note(&tr("symbols.truncated"), true);
        }
        b.divider();
        for (i, &group) in GROUPS.iter().enumerate() {
            let row = &results[group];
            let detail = row["issue"]
                .as_str()
                .map_or_else(|| j::array(row, "locations").len().to_string(), label);
            b.action(
                &format!("group:{i}"),
                if self.group == i { "check" } else { "list" },
                &format!("{} · {detail}", label(group)),
            );
        }
        let section = &results[GROUPS[self.group]];
        if section["partial"] == true {
            b.note(&tr("symbols.truncated"), true);
        }
        let rows = j::array(section, "locations");
        if let Some(issue) = section["issue"].as_str() {
            b.note(&label(issue), true);
        } else if rows.is_empty() {
            b.note(&tr("symbols.empty"), false);
        }
        for (i, row) in rows.iter().enumerate().skip(self.offset).take(PAGE) {
            let mut text = location(j::text(row, "path"), row);
            if let Some(name) = row["name"].as_str().filter(|s| !s.is_empty()) {
                text = format!("{name}\n{text}");
            }
            b.action(&format!("site:{i}"), "file-text", &text);
        }
        pages(b, self.offset, rows.len());
    }
}

impl Sheet for Symbols {
    fn title(&self) -> String {
        tr("desk.symbols")
    }
    fn max_width(&self) -> f64 {
        680.0
    }
    fn can_go_back(&self) -> bool {
        self.pending.is_none() && !self.report.is_null()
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
            interactive,
        };
        b.note(&self.location, false);
        if let Some(error) = &self.error {
            b.note(error, true);
        }
        if let Some(pending) = &self.pending {
            if pending.action == "query" {
                b.note(&tr("symbols.running"), false);
                if !self.cancelling {
                    b.action("stop", "x", &tr("common.actions.cancel"));
                }
            } else {
                b.note(&tr("work.loading"), false);
            }
        } else {
            if !self.revision.is_empty() {
                b.action("reset", "refresh-cw", &tr("symbols.reload"));
            }
            if self.report.is_null() {
                self.search(&mut b, scope);
            } else {
                self.results(&mut b);
            }
        }
        b.y - y
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_none() && self.approval.is_null() && self.report.is_null() {
            if let Some(FieldEvent::Changed(_)) = self.path.handle_event(cx, event, scope) {
                self.files = Value::Null;
                self.revision.clear();
                self.offset = 0;
            }
            self.symbol.handle_event(cx, event, scope);
            self.position.handle_event(cx, event, scope);
        }
        SheetFlow::Stay
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if id == "stop" {
            self.cancel(ops);
            return SheetFlow::Stay;
        }
        if self.pending.is_some() || !self.approval.is_null() {
            return SheetFlow::Stay;
        }
        if !self.active(ops) {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        self.error = None;
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|v| v.parse::<usize>().ok())
        };
        match id {
            "sheet:back"|"reset"=>{self.report=Value::Null;self.offset=0;if id=="reset" {self.revision.clear();}},
            "files"=>self.request(ops,"files",json!({"path":self.path.text().trim()})),
            "preview"=>match point(&self.position.text()) {Ok(p)=>self.preview(ops,p),Err(e)=>self.error=Some(e)},
            "impact"=>desk::launch(ops,self.target.clone(),"impact"),
            "previous"=>self.offset=self.offset.saturating_sub(PAGE),
            "next"=>self.offset+=PAGE,
            "origin"=>self.locate(ops,&json!({"path":self.report["path"],"revision":self.report["revision"],"line":self.report["point"]["line"],"column":self.report["point"]["column"]})),
            _=> {
                if let Some(i)=index("file:") && let Some(path)=self.files["paths"][i].as_str() {
                    self.path.set_text(cx,path);self.position.set_text(cx,"");self.revision.clear();self.files=Value::Null;self.offset=0;
                } else if let Some(i)=index("pick:") && let Some(row)=j::array(&self.report,"symbols").get(i) {
                    self.symbol.set_text(cx,j::text(row,"name"));
                    self.preview(ops,row["point"].clone());
                } else if let Some(i)=index("group:") && i<GROUPS.len() {self.group=i;self.offset=0;}
                else if let Some(i)=index("site:") && let Some(row)=j::array(&self.report["results"][GROUPS[self.group]],"locations").get(i) {self.locate(ops,&row.clone());}
            }
        }
        SheetFlow::Stay
    }

    fn closed(&mut self, _cx: &mut Cx, ops: &mut SheetOps) {
        self.cancel(ops);
    }

    fn on_deliver(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if self.pending.is_none() && self.approval["token"] == tag {
            if value == true && self.active(ops) {
                self.request(
                    ops,
                    "query",
                    json!({"token":tag,"confirmed":true,"trustedWorkspace":true}),
                );
                if self.pending.is_none() {
                    self.cancel(ops);
                }
            } else {
                self.cancel(ops);
                if value == true {
                    self.error = Some(tr("work.unavailable"));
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
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.action != tag)
        {
            return SheetFlow::Stay;
        }
        let pending = self.pending.take().expect("matched response");
        let approval = self.approval.take();
        if std::mem::take(&mut self.cancelling) {
            self.error = Some(tr("symbols.cancelled"));
            return SheetFlow::Stay;
        }
        if !self.active(ops) {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        let data = match desk::result(ops, &self.target, result) {
            Ok(data) => data,
            Err(error) => {
                self.error = Some(
                    if error.starts_with("symbols.")
                        && error.len() < 48
                        && error[8..].bytes().all(|b| b.is_ascii_alphabetic())
                    {
                        tr(&error)
                    } else {
                        error
                    },
                );
                return SheetFlow::Stay;
            }
        };
        let expected = &pending.input;
        match tag {
            "files" => {
                self.files = data.clone();
                self.offset = 0;
            }
            "preview"
                if data["projectId"] == self.project
                    && data["path"] == expected["path"]
                    && data["symbol"] == expected["symbol"]
                    && data["point"] == expected["point"]
                    && data["token"].as_str().is_some_and(|s| !s.is_empty())
                    && data["revision"].is_string()
                    && (self.revision.is_empty() || data["revision"] == self.revision) =>
            {
                return self.confirm(ops, data);
            }
            "query"
                if data["projectId"] == self.project
                    && data["path"] == approval["path"]
                    && data["revision"] == approval["revision"]
                    && data["server"] == approval["server"]
                    && (approval["point"].is_null() || data["point"] == approval["point"]) =>
            {
                self.report = data.clone();
                self.files = Value::Null;
                self.offset = 0;
                self.revision = j::text(data, "revision").to_owned();
                self.group = GROUPS
                    .iter()
                    .position(|group| !j::array(&data["results"][*group], "locations").is_empty())
                    .unwrap_or(0);
            }
            "locate" if data["path"] == expected["path"] && data["line"] == expected["line"] => {
                let path = j::text(data, "path");
                let target = PanelTarget::new(
                    "file",
                    &self.target.server_id,
                    &self.target.workspace_id,
                    &self.target.cwd,
                )
                .with_id(path)
                .with_title(path.rsplit('/').next().unwrap_or(path))
                .with_data(json!({"path":path,"line":data["line"],"column":expected["column"]}));
                ops.run(crate::shell::overlays::dismiss_all);
                inbox::open_destination(
                    ops,
                    UiEffect::OpenTab {
                        target,
                        placement: TabPlacement::Main,
                    },
                );
                return SheetFlow::Close;
            }
            _ => self.error = Some(tr("work.unavailable")),
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbols_position_does_not_downgrade_invalid_input_to_outline() {
        assert_eq!(point(" 2:14 ").unwrap(), json!({"line":2,"column":14}));
        for value in ["0:1", "10", "12:0", "1:3:2", "1:4294967296"] {
            assert!(point(value).is_err());
        }
    }
}
