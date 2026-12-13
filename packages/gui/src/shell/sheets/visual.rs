//! Session paths and saved Device QA captures are independent choices. Only an
//! explicit comparison returns image data; browsing history reads metadata.
mod report;

use super::{Field, Sheet, SheetFlow, SheetOps, desk, inbox, workflows::Body};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreState};
use report::Report;
use serde_json::{Value, json};
use uuid::Uuid;

const PAGE: usize = 6;
const SIDES: [&str; 2] = ["before", "after"];

fn label(key: &str) -> String {
    tr(&format!("visual.{key}"))
}

fn capture_label(row: &Value) -> String {
    let kind = if row["kind"] == "capture" {
        tr("devices.capture")
    } else {
        tr("devices.import")
    };
    format!(
        "{} · {}\n{} · {} · {}\n{} ({}) · {} × {} · {}",
        j::text(row, "at"),
        kind,
        if row["platform"] == "ios" {
            "iOS"
        } else {
            "Android"
        },
        j::text(row, "name"),
        j::text(row, "id"),
        j::text(row, "version"),
        j::text(row, "code"),
        row["width"],
        row["height"],
        j::text(row, "sha256").chars().take(12).collect::<String>()
    )
}

struct Capture {
    index: usize,
    revision: String,
    row: Value,
}
struct Source {
    path: Field,
    capture: Option<Capture>,
}
impl Source {
    fn input(&self) -> Option<Value> {
        if let Some(c) = &self.capture {
            return Some(
                json!({"type":"device","index":c.index,"revision":c.revision,"sha256":c.row["sha256"]}),
            );
        }
        let path = self.path.text();
        let path = path.trim();
        (!path.is_empty() && path.len() <= 512).then(|| json!({"type":"project","path":path}))
    }
    fn description(&self) -> String {
        self.capture
            .as_ref()
            .map_or_else(|| self.path.text(), |c| capture_label(&c.row))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Form,
    Picker(usize, usize),
    Report,
}

struct Visual {
    target: PanelTarget,
    project: String,
    location: String,
    available: bool,
    sources: [Source; 2],
    tolerance: Field,
    page: Page,
    catalog: Option<Value>,
    report: Option<Report>,
    pending: Option<String>,
    error: Option<String>,
}

fn project<'a>(state: &'a CoreState, target: &PanelTarget) -> Option<&'a str> {
    let (host, _) = inbox::session_owner(state, target)?;
    desk::project(host, target)
}

pub(super) fn open(shell: &mut PsessShell, _cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(project) = project(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let sheet = Visual {
        project: project.to_owned(),
        location: desk::location(ui, &target),
        target,
        available: true,
        sources: ["screens/before.png", "screens/after.png"].map(|path| Source {
            path: Field::new("", path),
            capture: None,
        }),
        tolerance: Field::new("0", "0–255"),
        page: Page::Form,
        catalog: None,
        report: None,
        pending: None,
        error: None,
    };
    shell.data.overlays.open_sheet(Box::new(sheet));
}

impl Visual {
    fn send(&mut self, ops: &mut SheetOps, mut input: Value) {
        let operation = Uuid::new_v4().to_string();
        input["operation"] = json!(operation);
        input["projectId"] = json!(self.project);
        if desk::request(ops, &self.target, "visual", input, &operation) {
            self.pending = Some(operation);
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn cancel(&mut self, ops: &mut SheetOps) {
        if let Some(operation) = self.pending.take()
            && self.page == Page::Form
        {
            desk::request(
                ops,
                &self.target,
                "visual",
                json!({"action":"cancel","operation":operation,"projectId":self.project}),
                "cancel",
            );
        }
    }
    fn compare(&mut self, ops: &mut SheetOps) {
        let (Some(before), Some(after)) = (self.sources[0].input(), self.sources[1].input()) else {
            self.error = Some(label("path"));
            return;
        };
        if before == after {
            self.error = Some(label("same"));
            return;
        }
        let Ok(tolerance) = self.tolerance.text().trim().parse::<u8>() else {
            self.error = Some(label("range"));
            return;
        };
        self.send(
            ops,
            json!({"action":"compare","before":before,"after":after,"tolerance":tolerance}),
        );
    }
    fn form(&mut self, body: &mut Body, scope: &mut Scope) {
        body.note(&self.location, false);
        body.note(&label("intro"), false);
        for (i, source) in self.sources.iter_mut().enumerate() {
            let title = label(SIDES[i]);
            if let Some(c) = &source.capture {
                body.note(&format!("{}\n{}", title, capture_label(&c.row)), false);
                body.action(&format!("path:{i}"), "image", &label("project"));
            } else {
                body.field(scope, &mut source.path, &title, false);
            }
            body.action(&format!("pick:{i}"), "history", &label("choose"));
            body.divider();
        }
        body.field(scope, &mut self.tolerance, &label("tolerance"), false);
        body.note(&label("privacy"), false);
        body.action("compare", "image", &label("compare"));
        body.action("devices", "chevron-right", &tr("desk.devices"));
    }
    fn picker(&self, body: &mut Body, side: usize, offset: usize) {
        body.note(&label("history"), false);
        body.action("refresh", "refresh-cw", &tr("devices.refresh"));
        let Some(catalog) = self.catalog.as_ref() else {
            return;
        };
        let rows = j::array(catalog, "captures");
        if rows.is_empty() {
            body.note(&label("empty"), false);
            body.action("devices", "chevron-right", &tr("desk.devices"));
        }
        if offset > 0 {
            body.action("previous", "chevron-left", &tr("devices.previous"));
        }
        for (index, row) in rows.iter().enumerate().skip(offset).take(PAGE) {
            body.note(&capture_label(row), false);
            body.action(
                &format!("select:{index}"),
                "check",
                &tr_args("visual.use", &[("side", &label(SIDES[side]))]),
            );
            body.divider();
        }
        if offset + PAGE < rows.len() {
            body.action("next", "chevron-right", &tr("devices.next"));
        }
    }
}

fn error_message(error: String) -> String {
    match error.as_str() {
        "devices.invalidPath" => label("path"),
        "devices.buildChanged" | "devices.stale" => label("stale"),
        "devices.invalidImage" | "devices.invalidLog" => tr(&error),
        _ if error.starts_with("visual.")
            && error.len() < 48
            && error[7..].bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            tr(&error)
        }
        _ => error,
    }
}

impl Sheet for Visual {
    fn title(&self) -> String {
        match self.page {
            Page::Form => tr("desk.visual"),
            Page::Picker(side, _) => label(SIDES[side]),
            Page::Report => label("report"),
        }
    }
    fn max_width(&self) -> f64 {
        if self.page == Page::Report {
            880.0
        } else {
            570.0
        }
    }
    fn can_go_back(&self) -> bool {
        self.page != Page::Form && self.pending.is_none()
    }
    fn sync(&mut self, _shell: &PsessShell, state: &CoreState) {
        self.available = project(state, &self.target) == Some(self.project.as_str());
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
            interactive,
        };
        if !self.available {
            body.note(&tr("work.unavailable"), true);
        } else if self.pending.is_some() {
            body.note(&tr("teams.pending"), false);
            body.action("stop", "x", &tr("common.actions.cancel"));
        } else {
            if let Some(error) = &self.error {
                body.note(error, true);
            }
            match self.page {
                Page::Form => self.form(&mut body, scope),
                Page::Picker(side, offset) => self.picker(&mut body, side, offset),
                Page::Report => {
                    if let Some(report) = self.report.as_mut() {
                        report.draw(&mut body, &self.sources);
                    }
                }
            }
        }
        body.y - y
    }
    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() {
            if id == "stop" {
                self.cancel(ops);
                self.page = Page::Form;
            }
            return SheetFlow::Stay;
        }
        self.error = None;
        if id == "sheet:back" || id == "edit" {
            self.catalog = None;
            self.report = None;
            self.page = Page::Form;
            return SheetFlow::Stay;
        }
        if project(&ops.state, &self.target) != Some(self.project.as_str()) {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        if id == "devices" {
            desk::launch(ops, self.target.clone(), "devices");
            return SheetFlow::Close;
        }
        match self.page {
            Page::Form => match id {
                "compare" => self.compare(ops),
                "pick:0" | "pick:1" => {
                    self.page = Page::Picker(usize::from(id == "pick:1"), 0);
                    self.send(ops, json!({"action":"list"}));
                }
                "path:0" | "path:1" => self.sources[usize::from(id == "path:1")].capture = None,
                _ => {}
            },
            Page::Picker(side, offset) => match id {
                "refresh" => {
                    self.page = Page::Picker(side, 0);
                    self.catalog = None;
                    self.send(ops, json!({"action":"list"}));
                }
                "previous" => self.page = Page::Picker(side, offset.saturating_sub(PAGE)),
                "next" => self.page = Page::Picker(side, offset + PAGE),
                _ => {
                    if let Some(index) = id
                        .strip_prefix("select:")
                        .and_then(|i| i.parse::<usize>().ok())
                        && let Some(catalog) = &self.catalog
                        && let Some(row) = catalog["captures"].get(index)
                    {
                        self.sources[side].capture = Some(Capture {
                            index,
                            revision: j::text(catalog, "revision").to_string(),
                            row: row.clone(),
                        });
                        self.catalog = None;
                        self.page = Page::Form;
                    }
                }
            },
            Page::Report => {}
        }
        SheetFlow::Stay
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.available && self.pending.is_none() && self.page == Page::Form {
            for source in &mut self.sources {
                if source.capture.is_none() {
                    source.path.handle_event(cx, event, scope);
                }
            }
            self.tolerance.handle_event(cx, event, scope);
        }
        SheetFlow::Stay
    }
    fn closed(&mut self, _cx: &mut Cx, ops: &mut SheetOps) {
        self.cancel(ops);
    }
    fn on_response(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if self.pending.as_deref() != Some(tag) {
            return SheetFlow::Stay;
        }
        self.pending = None;
        match desk::result(ops, &self.target, result) {
            Err(e) => self.error = Some(error_message(e)),
            Ok(data)
                if data["projectId"] != self.project
                    || project(&ops.state, &self.target) != Some(self.project.as_str()) =>
            {
                self.error = Some(tr("work.unavailable"));
            }
            Ok(data)
                if matches!(self.page, Page::Picker(_, _))
                    && data["captures"].is_array()
                    && data["revision"].is_string() =>
            {
                self.catalog = Some(data.clone());
            }
            Ok(data) if self.page == Page::Form && data["operation"] == tag => {
                if let Some(report) = Report::read(cx, data) {
                    self.report = Some(report);
                    self.page = Page::Report;
                } else {
                    self.error = Some(label("invalid"));
                }
            }
            _ => self.error = Some(label("invalid")),
        }
        SheetFlow::Stay
    }
}
