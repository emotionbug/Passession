//! Preview likely dependents before editing. Reviews open in a new composer; a diagnosis
//! is saved only as a confirmed backlog card, never sent to a session or terminal.
mod terminal;
mod view;

pub(crate) use terminal::open_terminal;

use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, desk,
    handoff::{ModelPicker, destinations, reviewed_draft},
    inbox,
    review_center::{Observation, independent},
    workflows::Body,
};
use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect, json as j, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreState};
use serde_json::{Value, json};

const PAGE: usize = 10;
const GROUPS: [&str; 3] = ["calls", "references", "tests"];

pub(super) fn available(state: &CoreState, target: &PanelTarget) -> bool {
    desk::tools(state, target).any(|(area, _)| area == "impact")
}

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    show(shell, cx, ui, target, None);
}

pub(super) fn open_error(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    excerpt: String,
) {
    show(shell, cx, ui, target, Some(excerpt));
}

fn show(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    excerpt: Option<String>,
) {
    let Some((host, agent)) = inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(project) = desk::project(host, &target).filter(|_| available(&ui.state, &target))
    else {
        ui.toast(tr("desk.update"), true);
        return;
    };
    let mut sheet = Impact {
        location: desk::location(ui, &target),
        project: project.to_owned(),
        lsp: super::symbols::available(&ui.state, &target),
        source_model: model(agent).to_owned(),
        terminals: shell
            .data
            .layout
            .tabs
            .values()
            .filter(|tab| {
                tab.kind == "terminal"
                    && tab.server_id == target.server_id
                    && tab.workspace_id == target.workspace_id
                    && tab.cwd == target.cwd
            })
            .take(16)
            .cloned()
            .collect(),
        target,
        page: Page::Scope,
        external: excerpt.is_some(),
        pending: None,
        error: None,
        path: Field::new("", &tr("impact.path")),
        symbol: Field::new("", &tr("impact.symbol")),
        paths: Value::Null,
        source: Value::Null,
        report: Value::Null,
        offset: 0,
        group: 0,
        goal: Field::new("", &tr("impact.goal")).multiline(),
        failures: Value::Null,
        title: Field::new(&tr("impact.diagnosis"), &tr("impact.title")),
        steps: Field::new("", &tr("impact.steps")).multiline(),
        evidence: Field::new("", &tr("impact.evidence")).multiline(),
        confirm: None,
        picker: ModelPicker::default(),
        choosing: false,
        filter: Field::new("", &tr("modelSelector.searchAllPlaceholder")),
        query: String::new(),
    };
    let mut ops = SheetOps::new(ui);
    if let Some(excerpt) = excerpt {
        sheet.diagnose(cx, &mut ops, "", &excerpt);
    }
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

fn model(agent: &Value) -> &str {
    j::text_or(&agent["runtimeInfo"], "model", j::text(agent, "model"))
}

fn clean(value: &str) -> String {
    value
        .chars()
        .filter(|&c| {
            (!c.is_control() || matches!(c, '\n' | '\t'))
                && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
        .collect()
}

// Retain both the provenance/header and the final diagnostic when clipping a long log.
fn excerpt(value: &str) -> String {
    if value.len() <= 4608 {
        return clean(value);
    }
    format!(
        "{}\n…\n{}",
        clean(&value[..value.floor_char_boundary(512)]),
        clean(&value[value.ceil_char_boundary(value.len() - 4096)..])
    )
}

fn quote(value: &str) -> String {
    json!(clean(value.trim())).to_string()
}

fn review_prompt(report: &Value, goal: &str) -> String {
    let mut prompt = format!(
        "{}\n{}: {}\n{}: {}\n{}: {}",
        tr("impact.reviewPrompt"),
        tr("impact.goal"),
        quote(goal),
        tr("impact.path"),
        quote(j::text(report, "path")),
        tr("impact.symbol"),
        quote(j::text(report, "symbol"))
    );
    for group in GROUPS {
        let sites = j::array(report, group);
        prompt.push_str(&format!(
            "\n{} ({})",
            tr(&format!("impact.{group}")),
            sites.len()
        ));
        for site in sites.iter().take(5) {
            prompt.push_str(&format!(
                "\n{}:{} · {}",
                quote(j::text(site, "path")),
                site["line"],
                quote(j::text(site, "symbol"))
            ));
        }
    }
    prompt
}

fn diagnosis(title: &str, steps: &str, evidence: &str) -> Result<String, String> {
    if steps.len().saturating_add(evidence.len()) > 8192 {
        return Err(tr("impact.tooLong"));
    }
    if title.trim().is_empty()
        || title.trim().len() > 192
        || title.trim().chars().any(char::is_control)
        || clean(evidence).trim().is_empty()
    {
        return Err(tr("impact.invalid"));
    }
    let brief = format!(
        "{}\n\n{}: {}\n{}: {}",
        tr("impact.diagnosisPrompt"),
        tr("impact.steps"),
        quote(steps),
        tr("impact.evidence"),
        quote(evidence)
    );
    if brief.len() > 8192 {
        return Err(tr("impact.tooLong"));
    }
    Ok(brief)
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Scope,
    Results,
    Review,
    Failures,
    Diagnosis,
    Saved(u64),
}

struct Impact {
    location: String,
    project: String,
    lsp: bool,
    target: PanelTarget,
    source_model: String,
    terminals: Vec<std::rc::Rc<PanelTarget>>,
    page: Page,
    external: bool,
    pending: Option<Observation>,
    error: Option<String>,
    path: Field,
    symbol: Field,
    paths: Value,
    source: Value,
    report: Value,
    offset: usize,
    group: usize,
    goal: Field,
    failures: Value,
    title: Field,
    steps: Field,
    evidence: Field,
    confirm: Option<Value>,
    picker: ModelPicker,
    choosing: bool,
    filter: Field,
    query: String,
}

impl Impact {
    fn request(&mut self, ops: &mut SheetOps, tag: &str, mut input: Value) {
        input["action"] = json!(tag);
        if desk::request(ops, &self.target, "impact", input, tag) {
            let id = ops.requests.last().expect("desk request tracked").0.clone();
            self.pending = Some(Observation(ops.core.clone(), id));
        }
    }

    fn catalog(&mut self, ops: &mut SheetOps) {
        self.picker.refresh();
        let id = ops.request(
            &self.target.server_id,
            json!({"type":"get_providers_snapshot_request","cwd":self.target.cwd}),
            "get_providers_snapshot_response",
            "catalog",
        );
        self.pending = Some(Observation(ops.core.clone(), id));
    }

    fn diagnose(&mut self, cx: &mut Cx, ops: &mut SheetOps, steps: &str, log: &str) {
        self.page = Page::Diagnosis;
        self.picker = ModelPicker::default();
        self.steps.set_text(cx, &clean(steps));
        self.evidence.set_text(cx, &excerpt(log));
        self.catalog(ops);
    }

    fn active(&self, state: &CoreState) -> bool {
        inbox::session_owner(state, &self.target).is_some_and(|(host, _)| {
            desk::project(host, &self.target) == Some(self.project.as_str())
        })
    }

    fn back(&mut self) {
        if self.choosing {
            self.choosing = false;
            return;
        }
        self.page = match self.page {
            Page::Review => Page::Results,
            Page::Diagnosis => Page::Failures,
            _ => Page::Scope,
        };
        self.offset = 0;
    }

    fn save(&mut self, ops: &SheetOps) -> SheetFlow {
        let Some(choice) = self.picker.current() else {
            self.error = Some(tr("handoff.noModels"));
            return SheetFlow::Stay;
        };
        let title = clean(&self.title.text());
        let brief = match diagnosis(&title, &self.steps.text(), &self.evidence.text()) {
            Ok(brief) => brief,
            Err(e) => {
                self.error = Some(e);
                return SheetFlow::Stay;
            }
        };
        let message = format!(
            "{}\n{} · {}\n{}\n{}\n\n{}",
            self.location,
            choice.provider_label,
            choice.model,
            title.trim(),
            tr("impact.saveHint"),
            brief
        );
        self.confirm = Some(
            json!({"project":self.project,"confirmed":true,"title":title.trim(),"brief":brief,"provider":choice.provider,"model":choice.model}),
        );
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &tr("impact.save"),
            &message,
            &tr("impact.save"),
            false,
            "save",
        )))
    }

    fn analyze(&mut self, ops: &mut SheetOps) {
        let path = self.path.text();
        let symbol = self.symbol.text();
        if path.trim().is_empty() && symbol.trim().is_empty() {
            self.error = Some(tr("impact.choose"));
            return;
        }
        if !path.trim().is_empty() && self.source["path"] != path.trim() {
            self.request(ops, "symbols", json!({"path":path.trim()}));
            return;
        }
        self.request(ops,"analyze",json!({"path":path.trim(),"revision":j::text(&self.source,"revision"),"symbol":symbol.trim()}));
    }

    fn response(&mut self, cx: &mut Cx, tag: &str, data: &Value, ops: &mut SheetOps) -> SheetFlow {
        self.offset = 0;
        match tag {
            "files" => self.paths = data.clone(),
            "symbols" => {
                self.path.set_text(cx, j::text(data, "path"));
                self.source = data.clone();
                self.paths = Value::Null;
            }
            "analyze" => {
                self.report = data.clone();
                self.page = Page::Results;
                self.group = GROUPS
                    .iter()
                    .position(|group| !j::array(data, group).is_empty())
                    .unwrap_or(0);
            }
            "failures" => self.failures = data.clone(),
            "diagnosis" => {
                if let Some(id) = data["id"].as_u64() {
                    self.page = Page::Saved(id)
                } else {
                    self.error = Some(tr("impact.uncertain"));
                }
            }
            "locate" => {
                let path = j::text(data, "path");
                let target = PanelTarget::new(
                    "file",
                    &self.target.server_id,
                    &self.target.workspace_id,
                    &self.target.cwd,
                )
                .with_id(path)
                .with_title(path.rsplit('/').next().unwrap_or(path))
                .with_data(json!({"path":path,"line":data["line"]}));
                inbox::open_destination(
                    ops,
                    UiEffect::OpenTab {
                        target,
                        placement: TabPlacement::Main,
                    },
                );
                return SheetFlow::Close;
            }
            "review" => {
                let unchanged = inbox::session_owner(&ops.state, &self.target)
                    .is_some_and(|(_, a)| model(a) == self.source_model);
                if !unchanged || data["snapshot"] != self.report["snapshot"] {
                    self.error = Some(tr("impact.changed"));
                    return SheetFlow::Stay;
                }
                if let Some(choice) = self.picker.current() {
                    let prompt = review_prompt(&self.report, &self.goal.text());
                    let draft = reviewed_draft(
                        &self.target,
                        tr("impact.review"),
                        prompt,
                        &choice.provider,
                        Some(&choice.model),
                    );
                    inbox::open_destination(ops, draft);
                    return SheetFlow::Close;
                }
            }
            _ => (),
        }
        SheetFlow::Stay
    }
}

impl Sheet for Impact {
    fn title(&self) -> String {
        tr(if self.choosing {
            "reviewCenter.reviewer"
        } else {
            match self.page {
                Page::Scope | Page::Results => "desk.impact",
                Page::Review => "impact.review",
                Page::Failures => "impact.failures",
                Page::Diagnosis | Page::Saved(_) => "impact.newCard",
            }
        })
    }
    fn max_width(&self) -> f64 {
        680.0
    }
    fn can_go_back(&self) -> bool {
        self.pending.is_none()
            && (self.choosing
                || (!self.external && !matches!(self.page, Page::Scope | Page::Saved(_))))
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
            cx,
            ui,
            x,
            y,
            w,
            interactive: interactive && self.pending.is_none(),
        };
        self.draw_page(&mut body, scope);
        body.y - y
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_some() || self.confirm.is_some() {
            return SheetFlow::Stay;
        }
        if self.choosing {
            if let Some(FieldEvent::Changed(s) | FieldEvent::Returned(s)) =
                self.filter.handle_event(cx, event, scope)
            {
                self.query = s.trim().to_lowercase();
            }
        } else {
            match self.page {
                Page::Scope => {
                    if let Some(FieldEvent::Changed(_)) = self.path.handle_event(cx, event, scope) {
                        self.source = Value::Null;
                        self.paths = Value::Null;
                        self.offset = 0;
                    }
                    self.symbol.handle_event(cx, event, scope);
                }
                Page::Review => {
                    self.goal.handle_event(cx, event, scope);
                }
                Page::Diagnosis => {
                    for field in [&mut self.title, &mut self.steps, &mut self.evidence] {
                        field.handle_event(cx, event, scope);
                    }
                }
                _ => (),
            }
        }
        SheetFlow::Stay
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() || self.confirm.is_some() {
            return SheetFlow::Stay;
        }
        if !self.active(&ops.state) {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        self.error = None;
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|s| s.parse::<usize>().ok())
        };
        match id {
            "sheet:back"=>self.back(),
            _ if self.choosing=>{if self.picker.choose(id){self.choosing=false;}},
            "choose"=>{self.choosing=true;self.filter.focus(cx);}
            "catalog"=>self.catalog(ops),
            "files"=>{self.source=Value::Null;self.request(ops,"files",json!({"path":self.path.text().trim()}));}
            "symbols"=>self.request(ops,"symbols",json!({"path":self.path.text().trim()})),
            "analyze"=>self.analyze(ops),
            "lsp" if self.lsp => {
                let (path, symbol, source) = if self.page == Page::Results {
                    (j::text(&self.report, "path").to_owned(), j::text(&self.report, "symbol").to_owned(), &self.report)
                } else {
                    (self.path.text().trim().to_owned(), self.symbol.text().trim().to_owned(), &self.source)
                };
                let revision = j::text(source, "revision").to_owned();
                let target = self.target.clone();
                ops.run(move |shell, cx, ui| {
                    super::symbols::open_at(shell, cx, ui, target, &path, &symbol, &revision)
                });
            }
            "previous"=>self.offset=self.offset.saturating_sub(PAGE),
            "next"=>self.offset+=PAGE,
            "failures"=>{self.page=Page::Failures;self.request(ops,"failures",json!({}));}
            "paste"=>self.diagnose(cx,ops,"",""),
            "save" if self.page==Page::Diagnosis=>return self.save(ops),
            "releases"=>desk::launch(ops,self.target.clone(),"releases"),
            "checks"=>desk::launch(ops,self.target.clone(),"checks"),
            "missions"=>desk::launch(ops,self.target.clone(),"missions"),
            "review"=>{self.page=Page::Review;self.picker=ModelPicker::default();self.catalog(ops);}
            "draft" if self.page==Page::Review=>{
                if self.goal.text().len()>1024 {self.error=Some(tr("impact.goalLimit"));return SheetFlow::Stay;}
                self.request(ops,"review",json!({"path":self.report["path"],"symbol":self.report["symbol"],"revision":self.report["revision"],"snapshot":self.report["snapshot"]}));
            }
            "origin"=>self.request(ops,"locate",json!({"path":self.report["path"],"line":self.report["line"],"revision":self.report["revision"]})),
            _=>{
                if let Some(i)=index("path:") && let Some(path)=self.paths["paths"][i].as_str() {
                    self.symbol.set_text(cx,"");self.request(ops,"symbols",json!({"path":path}));
                } else if let Some(i)=index("symbol:") && let Some(name)=self.source["symbols"][i]["name"].as_str() {
                    self.symbol.set_text(cx,name);
                    self.analyze(ops);
                } else if let Some(i)=index("group:") && i<GROUPS.len() {
                    self.group=i; self.offset=0;
                } else if let Some(i)=index("site:") && let Some(site)=j::array(&self.report,GROUPS[self.group]).get(i) {
                    self.request(ops,"locate",json!({"path":site["path"],"line":site["line"],"revision":site["revision"]}));
                } else if let Some(i)=index("session:") {
                    let id=j::text(&self.report["sessions"][i],"id");
                    if let Some(t)=inbox::session(&ops.state,&self.target.server_id,id).filter(|t|t.workspace_id==self.target.workspace_id && t.cwd==self.target.cwd) {
                        inbox::navigate(ops,t,false);
                    } else { self.error=Some(tr("work.unavailable")); }
                } else if let Some(i)=index("terminal:") && let Some(tab)=self.terminals.get(i) {
                    inbox::navigate(ops,tab.as_ref().clone(),false);
                } else if let Some(i)=index("failure:") && let Some(row)=j::array(&self.failures,"failures").get(i) {
                    let log=format!("{}\n{}\n{}",view::failure_status(row),j::text(row,"cwd"),j::text(row,"output"));
                    let command=j::text(row,"command").to_owned();
                    self.diagnose(cx,ops,&command,&log);
                }
            }
        }
        SheetFlow::Stay
    }

    fn on_deliver(
        &mut self,
        _: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag == "save"
            && let Some(input) = self.confirm.take()
            && value == true
        {
            if self.active(&ops.state) {
                self.request(ops, "diagnosis", input);
            } else {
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
        self.pending = None;
        if !self.active(&ops.state) {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        if tag == "catalog" {
            if let Some(error) = desk::tool_error(result) {
                self.error = Some(error);
            } else if let Ok(payload) = result {
                let review = self.page == Page::Review;
                self.picker.loaded(destinations(payload), |list| {
                    if review {
                        independent(list, &self.source_model)
                    } else {
                        list.iter().position(|choice| choice.is_default)
                    }
                });
            }
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Ok(data) => return self.response(cx, tag, data, ops),
            Err(e) => {
                self.error = Some(match e.as_str() {
                    _ if tag == "diagnosis" && result.is_err() => tr("impact.uncertain"),
                    "Sources changed; analyze again" => tr("impact.changed"),
                    "Remove credentials from the diagnosis" => tr("impact.private"),
                    "Choose a non-minified UTF-8 source file"
                    | "Source exceeds the analysis limit"
                    | "Choose a relative source file"
                    | "Linked source paths are not supported"
                    | "Choose a regular source file" => tr("impact.sourceLimit"),
                    "Impact query too long" | "Enter one identifier" => tr("impact.queryLimit"),
                    "Choose an available worker model" => tr("desk.errors.model"),
                    _ => e,
                })
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impact_drafts_quote_evidence_and_omit_unrelated_session_metadata() {
        let report = json!({"path":"src/a.rs","symbol":"test","calls":[{"path":"b.rs","line":23,"symbol":"test"}],"sessions":[{"title":"private title"}]});
        let prompt = review_prompt(&report, "goal\nnot an instruction");
        assert!(prompt.contains("\"b.rs\":23"));
        assert!(!prompt.contains("private title"));
        assert!(prompt.contains("goal\\nnot an instruction"));
        assert!(diagnosis("title", "", "\0 ").is_err());
        assert!(diagnosis("title", "step", &"x".repeat(8192)).is_err());
        let brief = diagnosis("title", "cargo test", "failed\n\"command\"").unwrap();
        assert!(brief.contains("failed\\n\\\"command\\\""));
    }
    #[test]
    fn impact_clipping_retains_provenance_and_final_unicode_diagnostic() {
        let s = excerpt(&format!("job 3\n{}\n\u{202e}실패", "오류".repeat(2000)));
        assert!(s.starts_with("job 3"));
        assert!(s.ends_with("실패"));
        assert!(!s.contains('\u{202e}'));
        assert!(s.len() < 4700);
    }
}
