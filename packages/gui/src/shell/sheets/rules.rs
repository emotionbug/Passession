//! Session-bound project defaults and the separate, host-wide native OMP editor.
use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops, desk, profiles::EffortPicker,
    workflows::Body,
};
use crate::common::{PanelTarget, UiContext, json as j, tr};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const TOGGLES: &[&str] = &["", "true", "false"];

fn label(key: &str) -> String {
    tr(&format!("rules.{key}"))
}
fn display(value: &str) -> String {
    if value.is_empty() {
        label("inherit")
    } else {
        value.to_owned()
    }
}
fn field_display(field: &Value, value: &str) -> String {
    match (j::text(field, "kind"), value) {
        ("toggle", "true") => label("on"),
        ("toggle", "false") => label("off"),
        _ => display(value),
    }
}
fn field_name(field: &Value) -> String {
    let id = j::text(field, "id");
    match id.strip_prefix("modelRoles.") {
        Some(role) => format!("@{role}"),
        None if id == "tools.outputMaxColumns" => label("toolsOutput"),
        None => label(id),
    }
}

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, _)) = super::inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Rules {
        host: host.display_label(),
        target,
        page: Page::Home,
        pending: false,
        error: None,
        note: None,
        project: Value::Null,
        config: Value::Null,
        preview: Value::Null,
        suggestions: Value::Null,
        draft: None,
        efforts: EffortPicker::default(),
        editor: Field::new("", ""),
        changes: BTreeMap::new(),
    };
    let mut ops = SheetOps::new(ui);
    sheet.send(&mut ops, "get", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Project,
    Config,
    Restore,
}
impl Change {
    fn action(self) -> &'static str {
        match self {
            Self::Project => "apply",
            Self::Config => "applyConfig",
            Self::Restore => "restore",
        }
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Project,
    Effort,
    Suggestions,
    Config,
    Group(bool),
    Setting(usize),
    Preview(Change),
}

struct Draft {
    instructions: Field,
    model: Field,
    effort: String,
    parallel: Field,
    checks: Field,
    repairs: Field,
}
impl Draft {
    fn new(data: &Value) -> Self {
        let checks = j::array(data, "finalChecks")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        Self {
            instructions: Field::new(j::text(data, "instructions"), &label("instructionsHint"))
                .multiline(),
            model: Field::new(j::text(data, "model"), &label("modelHint")),
            effort: j::text(data, "effort").to_owned(),
            parallel: Field::new(&data["maxParallel"].as_u64().unwrap_or(0).to_string(), "0"),
            repairs: Field::new(&data["maxRepairs"].as_u64().unwrap_or(1).to_string(), "1"),
            checks: Field::new(&checks, &label("checksHint")).multiline(),
        }
    }
    fn value(&self) -> Result<Value, String> {
        let number = |field: &Field, max| {
            field
                .text()
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|v| *v <= max)
                .ok_or_else(|| label("limits"))
        };
        let checks = self.checks.text();
        Ok(
            json!({"enabled":true,"instructions":self.instructions.text().trim(),"model":self.model.text().trim(),"effort":self.effort,
            "maxParallel":number(&self.parallel,32)?,"maxRepairs":number(&self.repairs,3)?,
            "finalChecks":checks.lines().map(str::trim).filter(|s|!s.is_empty()).collect::<Vec<_>>()}),
        )
    }
    fn draw(&mut self, body: &mut Body, scope: &mut Scope, active: bool) {
        body.note(&label("scope"), false);
        body.field(scope, &mut self.instructions, &label("instructions"), true);
        body.action("suggest", "book-open", &label("suggest"));
        body.note(&label("privacy"), false);
        body.field(scope, &mut self.model, &label("model"), false);
        body.action(
            "effort",
            "chevron-right",
            &format!(
                "{} · {}",
                label("defaultThinkingLevel"),
                display(&self.effort)
            ),
        );
        body.field(scope, &mut self.parallel, &label("parallel"), false);
        body.field(scope, &mut self.checks, &label("checks"), true);
        body.field(scope, &mut self.repairs, &label("repairs"), false);
        body.note(&label("approval"), false);
        body.action("preview", "check", &label("preview"));
        if active {
            body.action("reset", "trash-2", &label("reset"));
        }
    }
}

struct Rules {
    host: String,
    target: PanelTarget,
    page: Page,
    pending: bool,
    error: Option<String>,
    note: Option<String>,
    project: Value,
    config: Value,
    preview: Value,
    suggestions: Value,
    draft: Option<Draft>,
    efforts: EffortPicker,
    editor: Field,
    changes: BTreeMap<String, String>,
}

fn summary(rules: &Value) -> String {
    if rules["enabled"] != true {
        return label("inactive");
    }
    let checks = j::array(rules, "finalChecks")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let mut lines = vec![label("active")];
    for (key, value) in [
        ("model", display(j::text(rules, "model"))),
        ("defaultThinkingLevel", display(j::text(rules, "effort"))),
        ("parallel", rules["maxParallel"].to_string()),
        ("repairs", rules["maxRepairs"].to_string()),
    ] {
        lines.push(format!("{}: {value}", label(key)));
    }
    for (key, value) in [
        ("instructions", j::text(rules, "instructions")),
        ("checks", checks.as_str()),
    ] {
        if !value.is_empty() {
            lines.push(format!("{}:\n{value}", label(key)));
        }
    }
    lines.join("\n")
}

impl Rules {
    fn owns(&self, ops: &SheetOps, data: &Value) -> bool {
        super::inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, agent)| {
            agent["provider"] == data["provider"]
                && host
                    .workspace(&self.target.workspace_id)
                    .is_none_or(|w| w["projectId"] == data["projectId"])
        })
    }
    fn send(&mut self, ops: &mut SheetOps, action: &str, mut input: Value) {
        if action != "get" {
            if !self.owns(ops, &self.project) {
                self.error = Some(tr("work.unavailable"));
                return;
            }
            input["projectId"] = self.project["projectId"].clone();
            input["provider"] = self.project["provider"].clone();
        }
        input["action"] = json!(action);
        self.pending = desk::request(ops, &self.target, "rules", input, action);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn selected<'a>(&'a self, field: &'a Value) -> &'a str {
        self.changes
            .get(j::text(field, "id"))
            .map(String::as_str)
            .unwrap_or_else(|| j::text(field, "value"))
    }
    fn stage(&mut self, i: usize, value: String) {
        let field = &self.config["fields"][i];
        if field["locked"] == true {
            return;
        }
        let key = j::text(field, "id");
        if field["value"] == value {
            self.changes.remove(key);
        } else {
            self.changes.insert(key.into(), value);
        }
        self.page = Page::Group(field["kind"] == "role");
    }
    fn draw_setting(&mut self, body: &mut Body, scope: &mut Scope, i: usize) {
        let field = &self.config["fields"][i];
        body.note(j::text(field, "id"), false);
        match j::text(field, "kind") {
            "effort" => self
                .efforts
                .draw(body, self.selected(field), &label("inherit")),
            "toggle" => {
                for (i, value) in TOGGLES.iter().enumerate() {
                    body.action(
                        &format!("choose:{i}"),
                        if self.selected(field) == *value {
                            "check"
                        } else {
                            "chevron-right"
                        },
                        &field_display(field, value),
                    );
                }
            }
            kind => {
                let hint = if kind == "role" {
                    label("roleHint")
                } else {
                    format!("{}–{}", field["min"], field["max"])
                };
                body.field(scope, &mut self.editor, &hint, false);
                body.action("stage", "check", &label("stage"));
                body.action("unset", "x", &label("inherit"));
            }
        }
    }
    fn draw_preview(&self, body: &mut Body, change: Change) {
        if change == Change::Project {
            for (key, rules) in [
                ("before", &self.project["rules"]),
                ("after", &self.preview["rules"]),
            ] {
                body.note(&format!("{}\n{}", label(key), summary(rules)), false);
                body.divider();
            }
            body.note(&label("approval"), false);
        } else {
            body.note(&label("global"), false);
            if self.preview["exists"] == false {
                body.note(&label("removeFile"), true);
            }
            if self.config["exists"] == false {
                body.note(&label("createFile"), false);
            }
            for (before, after) in j::array(&self.config, "fields")
                .iter()
                .zip(j::array(&self.preview, "fields"))
            {
                if before["value"] == after["value"] {
                    continue;
                }
                let old = field_display(before, j::text(before, "value"));
                let new = field_display(after, j::text(after, "value"));
                body.note(&format!("{}\n{old} → {new}", field_name(before)), false);
            }
        }
        body.action("confirm", "check", &label(change.action()));
    }
    fn load_efforts(&mut self, ops: &mut SheetOps) {
        if self.owns(ops, &self.project) {
            self.pending = true;
            EffortPicker::request(ops, &self.target);
        } else {
            self.back();
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn back(&mut self) {
        self.page = match self.page {
            Page::Suggestions | Page::Effort | Page::Preview(Change::Project) => Page::Project,
            Page::Preview(_) | Page::Group(_) => Page::Config,
            Page::Setting(i) => Page::Group(self.config["fields"][i]["kind"] == "role"),
            _ => Page::Home,
        };
    }
}

impl Sheet for Rules {
    fn title(&self) -> String {
        match self.page {
            Page::Home => tr("desk.rules"),
            Page::Project => label("project"),
            Page::Effort => label("defaultThinkingLevel"),
            Page::Config => label("config"),
            Page::Group(roles) => label(if roles { "roles" } else { "tools" }),
            Page::Setting(i) => field_name(&self.config["fields"][i]),
            Page::Suggestions => label("suggest"),
            Page::Preview(_) => label("preview"),
        }
    }
    fn max_width(&self) -> f64 {
        570.0
    }
    fn can_go_back(&self) -> bool {
        !self.pending && self.page != Page::Home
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
        }
        if let Some(note) = &self.note {
            body.note(note, false);
        }
        if self.pending {
            body.note(&tr("teams.pending"), false);
        } else if self.project.is_null() {
            body.action("get", "refresh-cw", &tr("teams.retry"));
        } else {
            match self.page {
                Page::Home => {
                    body.note(
                        &format!(
                            "{} · {}\n{}",
                            self.host,
                            j::text(&self.project, "provider"),
                            self.target.cwd
                        ),
                        false,
                    );
                    body.note(&summary(&self.project["rules"]), false);
                    body.note(&label("approval"), false);
                    if self.project["supported"] == true {
                        body.action("project", "pencil", &label("project"));
                    } else {
                        body.note(&label("unsupported"), false);
                    }
                    if self.project["omp"] == true {
                        body.action("config", "sliders-horizontal", &label("config"));
                    }
                    body.divider();
                    for (key, icon) in [
                        ("missions", "layers"),
                        ("verification", "check"),
                        ("profiles", "users"),
                        ("releases", "chevron-right"),
                    ] {
                        body.action(key, icon, &tr(&format!("desk.{key}")));
                    }
                    body.action("get", "refresh-cw", &label("reload"));
                }
                Page::Project => {
                    if let Some(draft) = &mut self.draft {
                        draft.draw(&mut body, scope, self.project["rules"]["enabled"] == true);
                    }
                }
                Page::Effort => {
                    if let Some(draft) = &self.draft {
                        self.efforts
                            .draw(&mut body, &draft.effort, &label("inherit"));
                    }
                }
                Page::Suggestions => {
                    body.note(
                        &format!("{} · {}", label("scanned"), self.suggestions["messages"]),
                        false,
                    );
                    body.note(&label("suggestHint"), false);
                    let suggestions = j::array(&self.suggestions, "suggestions");
                    if suggestions.is_empty() {
                        body.note(&label("empty"), false);
                    }
                    for (i, suggestion) in suggestions.iter().enumerate() {
                        body.note(
                            &format!("×{} · {}", suggestion["count"], j::text(suggestion, "line")),
                            false,
                        );
                        body.action(&format!("add:{i}"), "plus", &label("add"));
                    }
                }
                Page::Config => {
                    body.note(
                        &format!(
                            "{} · {} · {}",
                            self.host,
                            j::text(&self.project, "provider"),
                            j::text(&self.config, "file")
                        ),
                        false,
                    );
                    body.note(&label("global"), false);
                    body.action("roles", "chevron-right", &label("roles"));
                    body.action("tools", "chevron-right", &label("tools"));
                    body.divider();
                    if !self.changes.is_empty() {
                        body.action(
                            "previewConfig",
                            "check",
                            &format!("{} · {}", label("preview"), self.changes.len()),
                        );
                        body.action("discard", "x", &label("discard"));
                    } else if self.config["backup"] == true {
                        body.action("previewRestore", "refresh-cw", &label("previewRestore"));
                    }
                    body.action("reloadConfig", "refresh-cw", &label("reload"));
                }
                Page::Group(roles) => {
                    for (i, field) in j::array(&self.config, "fields").iter().enumerate() {
                        if (field["kind"] == "role") != roles {
                            continue;
                        }
                        let name = field_name(field);
                        if field["locked"] == true {
                            body.note(&format!("{name} · {}", label("locked")), false);
                            continue;
                        }
                        let changed = self.changes.contains_key(j::text(field, "id"));
                        let title =
                            format!("{name} · {}", field_display(field, self.selected(field)));
                        body.action(
                            &format!("edit:{i}"),
                            if changed { "check" } else { "chevron-right" },
                            &title,
                        );
                    }
                    body.action("done", "check", &label("done"));
                }
                Page::Setting(i) => self.draw_setting(&mut body, scope, i),
                Page::Preview(change) => self.draw_preview(&mut body, change),
            }
        }
        body.y - y
    }
    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        self.error = None;
        self.note = None;
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|s| s.parse::<usize>().ok())
        };
        match id {
            "sheet:back" | "done" => self.back(),
            "get" => self.send(ops, "get", json!({})),
            "project" => {
                self.draft
                    .get_or_insert_with(|| Draft::new(&self.project["rules"]));
                self.page = Page::Project;
            }
            "effort" => {
                self.page = Page::Effort;
                self.load_efforts(ops);
            }
            "efforts" => self.load_efforts(ops),
            "suggest" => self.send(ops, "suggest", json!({})),
            "config" if !self.config.is_null() => self.page = Page::Config,
            "config" | "reloadConfig" => self.send(ops, "config", json!({})),
            "roles" | "tools" => self.page = Page::Group(id == "roles"),
            "discard" => self.changes.clear(),
            "preview" | "reset" => {
                let rules = if id == "reset" {
                    Ok(
                        json!({"enabled":false,"instructions":"","model":"","effort":"","maxParallel":0,"maxRepairs":1,"finalChecks":[]}),
                    )
                } else if let Some(draft) = &self.draft {
                    draft.value()
                } else {
                    return SheetFlow::Stay;
                };
                match rules {
                    Ok(rules) => self.send(
                        ops,
                        "preview",
                        json!({"rules":rules,"revision":self.project["revision"]}),
                    ),
                    Err(error) => self.error = Some(error),
                }
            }
            "previewConfig" | "previewRestore" => self.send(
                ops,
                id,
                json!({"changes":self.changes,"revision":self.config["revision"]}),
            ),
            "confirm" => {
                if let Page::Preview(change) = self.page {
                    let tag = change.action();
                    let title = label(tag);
                    let detail = if change == Change::Project {
                        self.target.cwd.as_str()
                    } else {
                        j::text(&self.config, "file")
                    };
                    let message = format!(
                        "{} · {}\n{detail}\n\n{}",
                        self.host,
                        j::text(&self.project, "provider"),
                        label(&format!("{tag}Hint"))
                    );
                    return SheetFlow::Push(Box::new(ConfirmSheet::new(
                        ops,
                        &title,
                        &message,
                        &title,
                        change == Change::Restore,
                        tag,
                    )));
                }
            }
            "profiles" | "missions" | "verification" | "releases" => {
                let area = match id {
                    "profiles" => "profiles",
                    "missions" => "missions",
                    "verification" => "verification",
                    _ => "releases",
                };
                desk::launch(ops, self.target.clone(), area);
                return SheetFlow::Close;
            }
            _ => match self.page {
                Page::Effort => {
                    if let Some(choice) = self.efforts.pick(id)
                        && let Some(draft) = &mut self.draft
                    {
                        choice.clone_into(&mut draft.effort);
                        self.page = Page::Project;
                    }
                }
                Page::Suggestions => {
                    if let Some(i) = index("add:")
                        && let Some(line) = self.suggestions["suggestions"][i]["line"].as_str()
                        && let Some(draft) = &mut self.draft
                    {
                        let mut text = draft.instructions.text();
                        if !text.lines().any(|s| s.trim() == line) {
                            if !text.is_empty() && !text.ends_with('\n') {
                                text.push('\n');
                            }
                            text.push_str(line);
                            draft.instructions.set_text(cx, &text);
                        }
                        self.page = Page::Project;
                        self.note = Some(label("draftOnly"));
                    }
                }
                Page::Group(_) => {
                    if let Some(i) = index("edit:")
                        && let Some(field) = j::array(&self.config, "fields").get(i)
                        && field["locked"] != true
                    {
                        self.page = Page::Setting(i);
                        if field["kind"] == "effort" {
                            self.load_efforts(ops);
                        } else {
                            self.editor = Field::new(self.selected(field), &label("inherit"));
                        }
                    }
                }
                Page::Setting(i) => match id {
                    "stage" => self.stage(i, self.editor.text().trim().to_owned()),
                    "unset" => self.stage(i, String::new()),
                    _ if self.config["fields"][i]["kind"] == "toggle" => {
                        if let Some(value) = index("choose:").and_then(|n| TOGGLES.get(n)) {
                            self.stage(i, (*value).into());
                        }
                    }
                    _ if self.config["fields"][i]["kind"] == "effort" => {
                        if let Some(value) = self.efforts.pick(id) {
                            self.stage(i, value.to_owned());
                        }
                    }
                    _ => {}
                },
                _ => {}
            },
        }
        SheetFlow::Stay
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if !self.pending {
            match self.page {
                Page::Project => {
                    if let Some(d) = &mut self.draft {
                        for field in [
                            &mut d.instructions,
                            &mut d.model,
                            &mut d.parallel,
                            &mut d.checks,
                            &mut d.repairs,
                        ] {
                            field.handle_event(cx, event, scope);
                        }
                    }
                }
                Page::Setting(i)
                    if matches!(
                        j::text(&self.config["fields"][i], "kind"),
                        "role" | "number"
                    ) =>
                {
                    self.editor.handle_event(cx, event, scope);
                }
                _ => {}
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
        if let Page::Preview(change) = self.page
            && !self.pending
            && value == &Value::Bool(true)
            && tag == change.action()
        {
            let mut input = if change == Change::Project {
                json!({"rules":self.preview["rules"],"revision":self.project["revision"]})
            } else {
                json!({"changes":self.changes,"revision":self.config["revision"]})
            };
            input["token"] = self.preview["token"].clone();
            input["confirmed"] = json!(true);
            self.send(ops, tag, input);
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
        if tag == "efforts" {
            if !self.owns(ops, &self.project) {
                self.back();
                self.error = Some(tr("work.unavailable"));
            } else {
                let payload = result.as_ref().ok();
                let provider = j::text(&self.project, "provider");
                if let Page::Setting(i) = self.page {
                    let selected = self.selected(&self.config["fields"][i]);
                    self.efforts = EffortPicker::new(payload, provider, "", selected);
                } else if let Some(draft) = &self.draft {
                    self.efforts =
                        EffortPicker::new(payload, provider, &draft.model.text(), &draft.effort);
                }
            }
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(error),
            Ok(data)
                if !self.owns(ops, data)
                    || (tag != "get"
                        && (!self.owns(ops, &self.project)
                            || data["projectId"] != self.project["projectId"])) =>
            {
                self.error = Some(tr("work.unavailable"))
            }
            Ok(data) => match tag {
                "get" => {
                    self.project = data.clone();
                    self.page = Page::Home;
                    self.draft = None;
                    self.config = Value::Null;
                    self.changes.clear();
                }
                "suggest" => {
                    self.suggestions = data.clone();
                    self.page = Page::Suggestions;
                }
                "preview" | "previewConfig" | "previewRestore" => {
                    self.preview = data.clone();
                    self.page = Page::Preview(match tag {
                        "preview" => Change::Project,
                        "previewConfig" => Change::Config,
                        _ => Change::Restore,
                    });
                }
                "apply" => {
                    self.project["rules"] = data["rules"].clone();
                    self.project["revision"] = data["revision"].clone();
                    self.draft = None;
                    self.page = Page::Home;
                    self.note = Some(label("saved"));
                }
                "config" | "applyConfig" | "restore" => {
                    self.config = data.clone();
                    self.changes.clear();
                    self.page = Page::Config;
                    if tag != "config" {
                        self.note = Some(label("saved"));
                    }
                }
                _ => {}
            },
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editing_rules_preserves_disabled_repairs_and_command_boundaries() {
        let value = json!({"enabled":true,"instructions":"사용자 승인","model":"@smol","effort":"off","maxParallel":2,"maxRepairs":0,"finalChecks":["cargo test --lib","cargo check --release"]});
        let mut draft = Draft::new(&value);
        assert_eq!(draft.value().unwrap(), value);
        draft.repairs = Field::new("4", "");
        assert!(draft.value().is_err());
    }
}
