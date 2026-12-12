//! Project-scoped team editing, native OMP setup, and explicit linked assignments.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, hint, row, row_leading,
    separator,
};
use crate::common::{
    PanelTarget, TabPlacement, UiContext, UiEffect, json as j, paint::rect, tr, tr_args,
};
use crate::shell::{PaseoShell, hosts, response_message, ui::Ui};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use paseo_protocol::agent_team::{
    Effort, InvalidTeam, MAX_CONCURRENT, MAX_DOCUMENT_BYTES, Preset, Role, Team,
};
use serde_json::{Value, json};

pub(crate) fn open(
    shell: &mut PaseoShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    mut target: PanelTarget,
) {
    let Some(host) = hosts::host(&ui.state, &target.server_id).filter(|host| host.connected())
    else {
        ui.toast(tr("teams.offline"), true);
        return;
    };
    if !host.supports("agentTeams") {
        ui.toast(tr("teams.update"), true);
        return;
    }
    if target.kind != "agent" || target.id.is_none() {
        ui.toast(tr("teams.session"), true);
        return;
    }
    if let Some(agent) = target.id.as_deref().and_then(|id| host.agent(id)) {
        target.cwd = j::text(agent, "cwd").to_owned();
        target.workspace_id = j::text(agent, "workspaceId").to_owned();
    }
    let mut sheet = Teams::new(target, host.display_label());
    let mut ops = SheetOps::new(ui);
    sheet.load(&mut ops);
    let sheet_id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(sheet_id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Team,
    Edit(Role),
    Effort(Role),
    Assign(Role),
    Presets,
    Import,
}

fn role_label(role: Role) -> String {
    tr(&format!("teams.roles.{}", role.id()))
}

fn effort_label(effort: Effort) -> String {
    tr(&format!("teams.effort.{}", effort.id()))
}

fn error_message(error: InvalidTeam) -> String {
    match error {
        InvalidTeam::Version => tr("teams.versionError"),
        InvalidTeam::Concurrency => tr("teams.limitError"),
        InvalidTeam::Model(role) => tr_args("teams.modelError", &[("role", &role_label(role))]),
        InvalidTeam::Instructions(role) => {
            tr_args("teams.instructionsError", &[("role", &role_label(role))])
        }
    }
}

fn import(text: &str) -> Result<Team, String> {
    if text.len() > MAX_DOCUMENT_BYTES {
        return Err(tr("teams.sizeError"));
    }
    let team: Team = serde_json::from_str(text)
        .map_err(|error| format!("{}: {error}", tr("teams.importError")))?;
    team.validate().map_err(error_message)?;
    Ok(team)
}

struct Teams {
    target: PanelTarget,
    host: String,
    provider: String,
    project: String,
    project_id: String,
    native_supported: bool,
    native_enabled: bool,
    native_names: Value,
    reports: Vec<String>,
    reports_pending: bool,
    reports_error: Option<String>,
    draft: Team,
    saved: Option<Team>,
    revision: String,
    busy: bool,
    error: Option<String>,
    note: Option<String>,
    page: Page,
    model: Field,
    instructions: Field,
    task: Field,
    transfer: Field,
    linked: Option<String>,
}

impl Teams {
    fn new(target: PanelTarget, host: String) -> Self {
        Self {
            target,
            host,
            project_id: String::new(),
            reports: Vec::new(),
            reports_pending: false,
            reports_error: None,
            provider: String::new(),
            project: String::new(),
            native_supported: false,
            native_enabled: false,
            native_names: Value::Null,
            draft: Team::default(),
            saved: None,
            revision: String::new(),
            busy: false,
            error: None,
            note: None,
            page: Page::Team,
            model: Field::new("", &tr("teams.defaultModel")),
            instructions: Field::new("", &tr("teams.instructions")).multiline(),
            task: Field::new("", &tr("teams.task")).multiline(),
            transfer: Field::new("", &tr("teams.paste")).multiline(),
            linked: None,
        }
    }

    fn load(&mut self, ops: &mut SheetOps) {
        self.busy = true;
        ops.request(
            &self.target.server_id,
            json!({"type":"agent.team.get_config.request", "agentId":self.target.id}),
            "agent.team.get_config.response",
            "load",
        );
    }

    fn reports(&mut self, ops: &mut SheetOps) {
        self.reports_pending = true;
        self.reports_error = None;
        ops.request(
            &self.target.server_id,
            json!({
                "type":"agent.provider_subagents.list.request", "parentAgentId":self.target.id,
            }),
            "agent.provider_subagents.list.response",
            "reports",
        );
    }
    fn clean(&self) -> bool {
        !self.revision.is_empty() && self.saved.as_ref() == Some(&self.draft)
    }

    fn edit(&mut self, cx: &mut Cx, role: Role) {
        self.page = Page::Edit(role);
        let settings = self.draft.role(role);
        self.model.set_text(cx, &settings.model);
        self.instructions.set_text(cx, &settings.instructions);
    }

    fn save(&mut self, ops: &mut SheetOps, active: bool) {
        self.busy = true;
        ops.request(
            &self.target.server_id,
            json!({
                "type": "agent.team.save_config.request", "agentId": self.target.id,
                "revision": self.revision, "team": self.draft, "nativeEnabled": active,
                "projectId": self.project_id, "provider": self.provider,
            }),
            "agent.team.save_config.response",
            "save",
        );
    }

    fn confirm(&self, ops: &SheetOps, action: &str, message: &str) -> SheetFlow {
        let label = tr(&format!("teams.{action}"));
        let body = format!(
            "{} · {}\n{}\n\n{message}",
            self.host, self.provider, self.project
        );
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops, &label, &body, &label, false, action,
        )))
    }

    fn set_config(&mut self, body: &Value) -> Result<(), String> {
        let draft: Team =
            serde_json::from_value(body["team"].clone()).map_err(|_| tr("teams.importError"))?;
        draft.validate().map_err(error_message)?;
        self.provider = j::text(body, "provider").to_owned();
        self.project = j::text(body, "project").to_owned();
        self.project_id = j::text(body, "projectId").to_owned();
        self.native_supported = body["nativeSupported"] == true;
        self.native_enabled = body["nativeEnabled"] == true;
        self.native_names = body["nativeNames"].clone();
        self.revision = j::text(body, "revision").to_owned();
        self.saved = Some(draft.clone());
        self.draft = draft;
        Ok(())
    }

    fn assigned(&mut self, cx: &mut Cx, body: &Value) {
        self.linked = body["agentId"].as_str().map(str::to_owned);
        if body["initialPromptStarted"] != true {
            self.error = Some(format!(
                "{} {}",
                tr("teams.notStarted"),
                j::text(body, "assignmentError")
            ));
            return;
        }
        self.task.set_text(cx, "");
        let unknown = tr("teams.unknown");
        let default = tr("teams.effort.default");
        self.note = Some(tr_args(
            "teams.started",
            &[
                ("selected", j::text(body, "selectedModel")),
                (
                    "effort",
                    body["selectedEffort"].as_str().unwrap_or(&default),
                ),
                ("actual", body["reportedModel"].as_str().unwrap_or(&unknown)),
                (
                    "actualEffort",
                    body["reportedEffort"].as_str().unwrap_or(&unknown),
                ),
            ],
        ));
    }
}

impl Sheet for Teams {
    fn title(&self) -> String {
        match self.page {
            Page::Team => tr("teams.title"),
            Page::Edit(role) => role_label(role),
            Page::Effort(_) => tr("teams.effortTitle"),
            Page::Presets => tr("teams.presets"),
            Page::Import => tr("teams.import"),
            Page::Assign(role) => tr_args("teams.assignTitle", &[("role", &role_label(role))]),
        }
    }

    fn can_go_back(&self) -> bool {
        self.page != Page::Team && !self.busy
    }

    fn max_width(&self) -> f64 {
        560.0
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
        let mut top = y;
        let enabled = interactive && !self.busy;
        macro_rules! action {
            ($id:expr, $text:expr, $icon:expr) => {{
                let (r, height) = row(ui, cx, x, top, w, enabled.then_some($id), $text, None);
                ui.icon(cx, row_leading(r), $icon, 16.0, ui.p.muted);
                top += height;
            }};
        }
        macro_rules! info {
            ($text:expr) => {
                top += hint(ui, cx, x, top, w, $text, false)
            };
        }
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        if let Some(note) = &self.note {
            info!(note);
        }
        if self.busy {
            info!(&tr("teams.pending"));
            return top - y;
        }
        if self.saved.is_none() {
            action!("retry", &tr("teams.retry"), "refresh-cw");
            return top - y;
        }
        match self.page {
            Page::Team => {
                info!(&format!(
                    "{} · {}\n{}",
                    self.host, self.provider, self.project
                ));
                if self.native_enabled {
                    info!(&tr("teams.active"));
                }
                if !self.native_supported {
                    info!(&tr("teams.managedHint"));
                }
                for role in Role::ALL {
                    let assignment = self.draft.role(role);
                    let default_model = tr("teams.defaultModel");
                    let model = if assignment.model.is_empty() {
                        &default_model
                    } else {
                        &assignment.model
                    };
                    let label = format!(
                        "{} · {} · {model}",
                        role_label(role),
                        effort_label(assignment.effort)
                    );
                    action!(role.id(), &label, "chevron-right");
                }
                top += separator(ui, cx, x, top, w);
                action!("presets", &tr("teams.presets"), "sliders-horizontal");
                info!(&tr_args(
                    "teams.limit",
                    &[("limit", &self.draft.max_concurrent.to_string())]
                ));
                let half = w * 0.5;
                let (minus, h) = row(
                    ui,
                    cx,
                    x,
                    top,
                    half,
                    (enabled && self.draft.max_concurrent > 1).then_some("less"),
                    &tr("teams.less"),
                    None,
                );
                let (plus, _) = row(
                    ui,
                    cx,
                    x + half,
                    top,
                    half,
                    (enabled && self.draft.max_concurrent < MAX_CONCURRENT).then_some("more"),
                    &tr("teams.more"),
                    None,
                );
                ui.icon(cx, row_leading(minus), "minus", 16.0, ui.p.muted);
                ui.icon(cx, row_leading(plus), "plus", 16.0, ui.p.muted);
                top += h;
                top += separator(ui, cx, x, top, w);
                if !self.clean() {
                    action!(
                        "save",
                        &tr(if self.native_enabled {
                            "teams.saveActive"
                        } else {
                            "teams.save"
                        }),
                        "check"
                    );
                }
                if self.native_enabled {
                    action!("disable", &tr("teams.disable"), "x");
                } else if self.native_supported {
                    action!("activate", &tr("teams.activate"), "users");
                }
                action!("import", &tr("teams.import"), "clipboard-paste");
                action!("export", &tr("teams.export"), "copy");
            }
            Page::Edit(role) => {
                info!(&tr(&format!("teams.briefs.{}", role.id())));
                if self.native_enabled && self.native_supported {
                    let name = j::text(&self.native_names, role.id());
                    info!(name);
                    if self.reports_pending {
                        info!(&tr("teams.pending"));
                    } else {
                        if let Some(error) = &self.reports_error {
                            top += hint(ui, cx, x, top, w, error, true);
                        }
                        for report in self
                            .reports
                            .iter()
                            .filter(|title| title.starts_with(name))
                            .take(5)
                        {
                            info!(report);
                        }
                        action!("reports", &tr("teams.reports"), "refresh-cw");
                    }
                }
                info!(&tr(if self.native_supported {
                    "teams.ompModel"
                } else {
                    "teams.model"
                }));
                self.model.draw(cx, scope, rect(x, top, w, 40.0));
                top += 46.0;
                let value = effort_label(self.draft.role(role).effort);
                action!(
                    "effort",
                    &format!("{} · {value}", tr("teams.effortTitle")),
                    "chevron-right"
                );
                info!(&tr("teams.instructions"));
                self.instructions.draw(cx, scope, rect(x, top, w, 110.0));
                top += 116.0;
                action!("done", &tr("teams.done"), "check");
                if self.clean() {
                    action!("assign", &tr("teams.assign"), "plus");
                } else {
                    info!(&tr("teams.saveFirst"));
                }
            }
            Page::Effort(role) => {
                for effort in Effort::ALL {
                    let selected = self.draft.role(role).effort == effort;
                    action!(
                        effort.id(),
                        &effort_label(effort),
                        if selected { "check" } else { "chevron-right" }
                    );
                }
            }
            Page::Presets => {
                info!(&tr("teams.presetHint"));
                action!("economy", &tr("teams.economy"), "chevron-right");
                action!("balanced", &tr("teams.balanced"), "chevron-right");
                action!("quality", &tr("teams.quality"), "chevron-right");
            }
            Page::Import => {
                info!(&tr("teams.importHint"));
                self.transfer.draw(cx, scope, rect(x, top, w, 175.0));
                top += 182.0;
                action!("parse", &tr("teams.parse"), "check");
            }
            Page::Assign(role) => {
                if self.linked.is_some() {
                    action!("open", &tr("teams.open"), "chevron-right");
                }
                let settings = self.draft.role(role);
                info!(&format!(
                    "{} · {}\n{}",
                    self.host, self.provider, self.target.cwd
                ));
                info!(&tr("teams.assignmentHint"));
                info!(&tr(&format!("teams.briefs.{}", role.id())));
                if !settings.instructions.is_empty() {
                    info!(&settings.instructions);
                }
                self.task.draw(cx, scope, rect(x, top, w, 110.0));
                top += 116.0;
                action!("start", &tr("teams.start"), "play");
            }
        }
        top - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.busy {
            return SheetFlow::Stay;
        }
        self.error = None;
        self.note = None;
        if id == "sheet:back" {
            self.page = match self.page {
                Page::Assign(role) | Page::Effort(role) => Page::Edit(role),
                _ => Page::Team,
            };
            return SheetFlow::Stay;
        }
        match self.page {
            Page::Team => match id {
                "retry" => self.load(ops),
                "less" if self.draft.max_concurrent > 1 => self.draft.max_concurrent -= 1,
                "more" if self.draft.max_concurrent < MAX_CONCURRENT => {
                    self.draft.max_concurrent += 1
                }
                "presets" => self.page = Page::Presets,
                "import" => {
                    self.page = Page::Import;
                    self.transfer.focus(cx);
                }
                "save" | "activate" | "disable" | "export" => {
                    if let Err(error) = self.draft.validate() {
                        self.error = Some(error_message(error));
                    } else if id == "export" {
                        match serde_json::to_string_pretty(&self.draft) {
                            Ok(text) => {
                                cx.copy_to_clipboard(&text);
                                self.note = Some(tr("teams.copied"));
                            }
                            Err(error) => self.error = Some(error.to_string()),
                        }
                    } else if id == "disable" {
                        return self.confirm(ops, id, &tr("teams.disableHint"));
                    } else if id == "activate" || self.native_enabled {
                        return self.confirm(ops, "activate", &tr("teams.activateHint"));
                    } else {
                        self.save(ops, false);
                    }
                }
                _ => {
                    if let Some(role) = Role::ALL.into_iter().find(|role| role.id() == id) {
                        self.edit(cx, role);
                    }
                }
            },
            Page::Edit(role) => match id {
                "effort" => self.page = Page::Effort(role),
                "reports" if !self.reports_pending => self.reports(ops),
                "done" => self.page = Page::Team,
                "assign" if self.clean() => {
                    self.linked = None;
                    self.page = Page::Assign(role);
                    self.task.focus(cx);
                }
                _ => {}
            },
            Page::Effort(role) => {
                if let Some(effort) = Effort::ALL.into_iter().find(|effort| effort.id() == id) {
                    self.draft.role_mut(role).effort = effort;
                    self.page = Page::Edit(role);
                }
            }
            Page::Presets => {
                let preset = match id {
                    "economy" => Preset::Economy,
                    "balanced" => Preset::Balanced,
                    "quality" => Preset::Quality,
                    _ => return SheetFlow::Stay,
                };
                self.draft.preset(preset);
                self.page = Page::Team;
            }
            Page::Import if id == "parse" => match import(&self.transfer.text()) {
                Ok(team) => {
                    self.draft = team;
                    self.page = Page::Team;
                    self.note = Some(tr("teams.imported"));
                }
                Err(error) => self.error = Some(error),
            },
            Page::Assign(role) if id == "start" => {
                let task = self.task.text();
                if task.trim().is_empty() || task.len() > 16 * 1024 {
                    self.error = Some(tr("teams.taskError"));
                } else {
                    let settings = self.draft.role(role);
                    let default_model = tr("teams.defaultModel");
                    let model = if settings.model.is_empty() {
                        &default_model
                    } else {
                        &settings.model
                    };
                    let body = format!(
                        "{} · {model} · {}\n{}\n{}",
                        role_label(role),
                        effort_label(settings.effort),
                        self.target.cwd,
                        tr("teams.confirmAssignment")
                    );
                    return self.confirm(ops, "start", &body);
                }
            }
            Page::Assign(_) if id == "open" => {
                if let Some(id) = &self.linked {
                    let target = PanelTarget::new(
                        "agent",
                        &self.target.server_id,
                        &self.target.workspace_id,
                        &self.target.cwd,
                    )
                    .with_id(id);
                    ops.effect(UiEffect::OpenTab {
                        target,
                        placement: TabPlacement::Main,
                    });
                    return SheetFlow::Close;
                }
            }
            _ => {}
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.busy {
            return SheetFlow::Stay;
        }
        match self.page {
            Page::Edit(role) => {
                if let Some(FieldEvent::Changed(text) | FieldEvent::Returned(text)) =
                    self.model.handle_event(cx, event, scope)
                {
                    self.draft.role_mut(role).model = text;
                    self.error = None;
                }
                if let Some(FieldEvent::Changed(text) | FieldEvent::Returned(text)) =
                    self.instructions.handle_event(cx, event, scope)
                {
                    self.draft.role_mut(role).instructions = text;
                    self.error = None;
                }
            }
            Page::Import => {
                self.transfer.handle_event(cx, event, scope);
            }
            Page::Assign(_) => {
                self.task.handle_event(cx, event, scope);
            }
            _ => {}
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
        if value != &Value::Bool(true) || self.busy {
            return SheetFlow::Stay;
        }
        match (tag, self.page) {
            ("activate" | "disable", Page::Team) => self.save(ops, tag == "activate"),
            ("start", Page::Assign(role)) if self.clean() => {
                self.busy = true;
                ops.request(&self.target.server_id, json!({
                    "type":"agent.team.assign_role.request", "agentId":self.target.id, "revision":self.revision,
                    "role": role, "title": role_label(role), "task": self.task.text(),
                    "projectId": self.project_id, "provider": self.provider, "cwd": self.target.cwd,
                    "assignmentId": uuid::Uuid::new_v4().to_string(),
                }), "agent.team.assign_role.response", "assign");
            }
            _ => {}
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
        if tag == "reports" {
            self.reports_pending = false;
            self.reports_error = response_message(result);
            self.reports.clear();
            if let Ok(body) = result
                && self.reports_error.is_none()
            {
                for role in Role::ALL {
                    let name = j::text(&self.native_names, role.id());
                    if name.is_empty() {
                        continue;
                    }
                    self.reports.extend(
                        j::array(body, "subagents")
                            .iter()
                            .filter_map(|row| row["title"].as_str())
                            .filter(|title| {
                                title
                                    .strip_prefix(name)
                                    .is_some_and(|suffix| suffix.starts_with(" · "))
                            })
                            .take(5)
                            .map(str::to_owned),
                    );
                }
            }
            return SheetFlow::Stay;
        }
        self.busy = false;
        self.error = response_message(result);
        if let Ok(body) = result
            && self.error.is_none()
        {
            if tag == "assign" {
                self.assigned(cx, body);
            } else if let Err(error) = self.set_config(body) {
                self.error = Some(error);
            } else {
                if tag == "save" {
                    self.note = Some(tr(if self.native_enabled {
                        "teams.applied"
                    } else {
                        "teams.saved"
                    }));
                }
                if self.native_supported && self.native_enabled && !self.reports_pending {
                    self.reports(ops);
                }
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_import_rejects_injected_destinations_and_invalid_roles() {
        let mut doc = serde_json::to_value(Team::default()).unwrap();
        doc["project"] = json!("some-other-project");
        assert!(import(&doc.to_string()).is_err());
        doc.as_object_mut().unwrap().remove("project");
        doc["review"]["model"] = json!("provider/model\ntools: []");
        assert!(import(&doc.to_string()).is_err());
        doc["review"]["model"] = json!("provider/model");
        doc["maxConcurrent"] = json!(0);
        assert!(import(&doc.to_string()).is_err());
    }

    #[test]
    fn preset_changes_resource_budget_without_erasing_user_instructions_or_models() {
        let mut doc = Team::default();
        doc.verify.instructions = "검증할 때는 네트워크를 사용하지 마세요.".into();
        doc.verify.model = "host/worker".into();
        doc.preset(Preset::Economy);
        let economy = doc.clone();
        doc.preset(Preset::Quality);
        assert!(doc.max_concurrent > economy.max_concurrent);
        assert_eq!(doc.verify.model, economy.verify.model);
        assert_eq!(doc.verify.instructions, economy.verify.instructions);
        assert_ne!(doc.verify.effort, economy.verify.effort);
        assert_eq!(
            import(&serde_json::to_string_pretty(&doc).unwrap()).unwrap(),
            doc
        );
    }
}
