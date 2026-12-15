//! Project-scoped team editing, native OMP setup, and explicit linked assignments.
use super::inbox::{open_destination, session_owner};
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, action_label, apply_ops, hint,
    separator,
};
use crate::common::{
    PanelTarget, TabPlacement, UiContext, UiEffect, json as j, paint::rect, tr, tr_args,
};
use crate::features::composer::agent_form;
use crate::shell::{PsessShell, response_message, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreState};
use psess_protocol::agent_team::{
    Effort, InvalidTeam, MAX_CONCURRENT, MAX_DOCUMENT_BYTES, Preset, Role, Team,
};
use psess_protocol::providers::valid_omp_effort;
use serde_json::{Value, json};
use std::collections::HashMap;

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, agent)) = session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    if !host.supports("agentTeams") {
        ui.toast(tr("teams.update"), true);
        return;
    }
    let mut sheet = Teams::new(target, host.display_label());
    sheet.supports_policy = host.supports("agentDesk");
    sheet.provider = j::text(agent, "provider").to_owned();
    if let Some(workspace) = host.workspace(&sheet.target.workspace_id) {
        sheet.project_id = j::text(workspace, "projectId").to_owned();
    }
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

pub(super) fn effort_label(id: &str) -> String {
    let key = format!("teams.effort.{id}");
    crate::common::i18n::with_translation(&key, |label| {
        if label == key { id } else { label }.to_owned()
    })
}

/// A selector belongs to one host profile, not to all profiles of the same family.
pub(super) struct EffortCatalog {
    models: HashMap<String, Vec<String>>,
    unbound: Vec<String>,
    default_model: Option<String>,
}

impl EffortCatalog {
    pub(super) fn from_snapshot(payload: &Value, provider: &str) -> Option<Self> {
        let entry = agent_form::provider_entries(payload)
            .into_iter()
            .find(|entry| entry["provider"] == provider)?;
        if entry["status"] != "ready" || entry["enabled"] == false {
            return None;
        }
        let rows = entry["models"].as_array()?;
        let mut models = HashMap::with_capacity(rows.len());
        let mut unbound = Vec::new();
        let mut default_model = None;
        for model in rows {
            let id = j::text(model, "id");
            if model["isDefault"] == true && default_model.is_none() {
                default_model = Some(id.to_owned());
            }
            if id.is_empty() || id == "default" || model["isSelectable"] == false {
                continue;
            }
            let mut options = Vec::new();
            for option in j::array(model, "thinkingOptions") {
                let effort = j::text(option, "id");
                if !valid_omp_effort(effort) || options.iter().any(|id| id == effort) {
                    continue;
                }
                options.push(effort.to_owned());
                if !unbound.iter().any(|id| id == effort) {
                    unbound.push(effort.to_owned());
                }
            }
            models.insert(id.to_owned(), options);
        }
        Some(Self {
            models,
            unbound,
            default_model,
        })
    }

    /// Only an unbound selector can use the provider-wide union. An unmatched
    /// explicit model must not inherit the efforts of some other model.
    pub(super) fn ids<'a>(&'a self, model: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        let options = if model.is_empty() || model.starts_with('@') {
            self.unbound.as_slice()
        } else {
            self.models.get(model).map_or(&[][..], Vec::as_slice)
        };
        options.iter().map(String::as_str)
    }

    pub(super) fn team_ids(&self, model: &str) -> impl Iterator<Item = &str> {
        let selector = if model.is_empty() {
            self.default_model.as_deref().unwrap_or_default()
        } else {
            model
        };
        self.ids(selector).filter(|id| *id != "default")
    }

    pub(super) fn request(ops: &mut SheetOps, target: &PanelTarget) {
        ops.request(
            &target.server_id,
            json!({"type":"get_providers_snapshot_request", "cwd":target.cwd}),
            "get_providers_snapshot_response",
            "team.catalog",
        );
    }

    pub(super) fn for_session(
        result: &Result<Value, CoreError>,
        state: &CoreState,
        target: &PanelTarget,
        provider: &str,
    ) -> Result<Self, String> {
        if let Some(error) = response_message(result) {
            return Err(error);
        }
        let (_, agent) = session_owner(state, target)
            .filter(|(_, agent)| agent["provider"] == provider)
            .ok_or_else(|| tr("work.unavailable"))?;
        let mut catalog = result
            .as_ref()
            .ok()
            .and_then(|body| Self::from_snapshot(body, provider))
            .ok_or_else(|| tr("handoff.noModels"))?;
        if catalog.default_model.is_none() {
            let parent = j::text(&agent["runtimeInfo"], "model");
            if !parent.is_empty() {
                catalog.default_model = Some(parent.to_owned());
            } else if catalog.models.len() == 1 {
                catalog.default_model = catalog.models.keys().next().cloned();
            }
        }
        Ok(catalog)
    }
}

pub(super) fn error_message(error: InvalidTeam) -> String {
    match error {
        InvalidTeam::Version => tr("teams.versionError"),
        InvalidTeam::Concurrency => tr("teams.limitError"),
        InvalidTeam::Model(role) => tr_args("teams.modelError", &[("role", &role_label(role))]),
        InvalidTeam::Effort(role) => tr_args("teams.effortError", &[("role", &role_label(role))]),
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

struct RoleDraft {
    task: Field,
    files: Field,
    reviewed_model: Option<String>,
    linked: Option<String>,
}

struct Teams {
    target: PanelTarget,
    host: String,
    provider: String,
    project: String,
    project_id: String,
    native_supported: bool,
    supports_policy: bool,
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
    catalog: Option<EffortCatalog>,
    model: Field,
    instructions: Field,
    assignments: [Option<RoleDraft>; Role::ALL.len()],
    transfer: Field,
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
            supports_policy: false,
            native_enabled: false,
            native_names: Value::Null,
            draft: Team::default(),
            saved: None,
            revision: String::new(),
            busy: false,
            error: None,
            note: None,
            page: Page::Team,
            catalog: None,
            model: Field::new("", &tr("teams.defaultModel")),
            instructions: Field::new("", &tr("teams.instructions")).multiline(),
            assignments: Role::ALL.map(|_| None),
            transfer: Field::new("", &tr("teams.paste")).multiline(),
        }
    }

    fn assignment(&mut self, role: Role) -> &mut RoleDraft {
        self.assignments[role as usize].get_or_insert_with(|| RoleDraft {
            task: Field::new("", &tr("teams.task")).multiline(),
            files: Field::new("", &tr("ompProfiles.files")).multiline(),
            reviewed_model: None,
            linked: None,
        })
    }

    fn owns(&self, state: &CoreState, project: &str, provider: &str) -> bool {
        let Some((host, agent)) = session_owner(state, &self.target) else {
            return false;
        };
        host.supports("agentTeams")
            && agent["provider"] == provider
            && host
                .workspace(&self.target.workspace_id)
                .is_none_or(|workspace| workspace["projectId"] == project)
    }

    fn can_apply(&mut self, state: &CoreState) -> bool {
        if self.owns(state, &self.project_id, &self.provider) {
            return true;
        }
        self.error = Some(tr("work.unavailable"));
        false
    }

    fn load(&mut self, ops: &mut SheetOps) {
        self.busy = true;
        ops.request(
            &self.target.server_id,
            json!({"type":"agent.team.get_config.request", "agentId":self.target.id, "providerEfforts":true}),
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
        if !self.can_apply(&ops.state) {
            return;
        }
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

    fn confirm_assignment(&mut self, ops: &SheetOps, role: Role, report: &Value) -> SheetFlow {
        let settings = self.draft.role(role);
        let model = if settings.model.is_empty() {
            j::text(report, "defaultModel")
        } else {
            &settings.model
        };
        if model.is_empty() {
            self.error = Some(tr("teams.chooseModel"));
            return SheetFlow::Stay;
        }
        if j::array(report, "catalog")
            .iter()
            .any(|row| row["id"] == model && row["left"] == 0)
        {
            self.error = Some(tr("routing.exhausted"));
            return SheetFlow::Stay;
        }
        let advisory = if report.is_null() {
            tr("routing.noCheck")
        } else {
            super::routing::advisory(report, role, model)
        };
        let mut body = format!(
            "{} · {model} · {}\n{}\n{advisory}\n{}",
            role_label(role),
            effort_label(&settings.effort.0),
            self.target.cwd,
            tr("teams.confirmAssignment")
        );
        let reviewed = model.to_owned();
        let assignment = self.assignment(role);
        if role == Role::Implement {
            let files = assignment.files.text();
            if !files.trim().is_empty() {
                body.push_str("\n\n");
                body.push_str(&tr("ompProfiles.files"));
                for file in files
                    .lines()
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                    .take(32)
                {
                    body.push('\n');
                    body.push_str(&file[..file.floor_char_boundary(256)]);
                }
            }
        }
        assignment.reviewed_model = Some(reviewed);
        self.confirm(ops, "start", &body)
    }

    fn set_config(&mut self, state: &CoreState, body: &Value) -> Result<(), String> {
        let project = j::text(body, "projectId");
        let provider = j::text(body, "provider");
        if project.is_empty()
            || !self.owns(state, project, provider)
            || (!self.project_id.is_empty() && self.project_id != project)
            || (!self.provider.is_empty() && self.provider != provider)
        {
            return Err(tr("work.unavailable"));
        }
        let draft: Team =
            serde_json::from_value(body["team"].clone()).map_err(|_| tr("teams.importError"))?;
        draft.validate().map_err(error_message)?;
        self.provider = provider.to_owned();
        self.project = j::text(body, "project").to_owned();
        self.project_id = project.to_owned();
        self.native_supported = body["nativeSupported"] == true;
        self.native_enabled = body["nativeEnabled"] == true;
        self.native_names = body["nativeNames"].clone();
        self.revision = j::text(body, "revision").to_owned();
        self.saved = Some(draft.clone());
        self.draft = draft;
        Ok(())
    }

    fn assigned(&mut self, cx: &mut Cx, role: Role, body: &Value) {
        let assignment = self.assignment(role);
        assignment.linked = body["agentId"].as_str().map(str::to_owned);
        if body["initialPromptStarted"] != true {
            self.error = Some(format!(
                "{} {}",
                tr("teams.notStarted"),
                j::text(body, "assignmentError")
            ));
            return;
        }
        assignment.task.set_text(cx, "");
        assignment.files.set_text(cx, "");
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
                top += action_label(
                    ui,
                    cx,
                    rect(x, top, w, 0.0),
                    enabled.then_some($id),
                    $text,
                    Some($icon),
                    false,
                    None,
                )
                .size
                .y;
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
                        effort_label(&assignment.effort.0)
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
                let minus = action_label(
                    ui,
                    cx,
                    rect(x, top, half, 0.0),
                    (enabled && self.draft.max_concurrent > 1).then_some("less"),
                    &tr("teams.less"),
                    Some("minus"),
                    false,
                    None,
                );
                let plus = action_label(
                    ui,
                    cx,
                    rect(x + half, top, half, 0.0),
                    (enabled && self.draft.max_concurrent < MAX_CONCURRENT).then_some("more"),
                    &tr("teams.more"),
                    Some("plus"),
                    false,
                    None,
                );
                top += minus.size.y.max(plus.size.y);
                top += separator(ui, cx, x, top, w);
                if self.native_enabled && !self.native_supported {
                    info!(&tr("routing.nativeOnly"));
                } else if !self.clean() {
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
                let value = effort_label(&self.draft.role(role).effort.0);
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
                let assignment = self.draft.role(role);
                let selected = assignment.effort.selection();
                action!(
                    "default",
                    &tr("teams.effort.default"),
                    if selected.is_none() {
                        "check"
                    } else {
                        "chevron-right"
                    }
                );
                if let Some(catalog) = &self.catalog {
                    for id in catalog.team_ids(&assignment.model) {
                        action!(
                            &format!("effort:{id}"),
                            &effort_label(id),
                            if selected == Some(id) {
                                "check"
                            } else {
                                "chevron-right"
                            }
                        );
                    }
                } else {
                    action!("retry", &tr("teams.retry"), "refresh-cw");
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
                if self.assignment(role).linked.is_some() {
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
                self.assignment(role)
                    .task
                    .draw(cx, scope, rect(x, top, w, 110.0));
                top += 116.0;
                if self.supports_policy && self.native_supported && role == Role::Implement {
                    info!(&tr("ompProfiles.workerFiles"));
                    self.assignment(role)
                        .files
                        .draw(cx, scope, rect(x, top, w, 88.0));
                    top += 94.0;
                } else if matches!(role, Role::Review | Role::Explore) {
                    info!(&tr(if self.supports_policy && self.native_supported {
                        "ompProfiles.reader"
                    } else {
                        "ompProfiles.advisory"
                    }));
                }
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
                "retry" => {
                    if session_owner(&ops.state, &self.target).is_some() {
                        self.load(ops);
                    } else {
                        self.error = Some(tr("work.unavailable"));
                    }
                }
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
                "effort" if self.can_apply(&ops.state) => {
                    self.page = Page::Effort(role);
                    self.busy = true;
                    EffortCatalog::request(ops, &self.target);
                }
                "reports" if !self.reports_pending && self.can_apply(&ops.state) => {
                    self.reports(ops)
                }
                "done" => self.page = Page::Team,
                "assign" if self.clean() => {
                    self.page = Page::Assign(role);
                    self.assignment(role).task.focus(cx);
                }
                _ => {}
            },
            Page::Effort(role) => {
                if id == "retry" && self.can_apply(&ops.state) {
                    self.busy = true;
                    EffortCatalog::request(ops, &self.target);
                } else if id == "default" {
                    self.draft.role_mut(role).effort = Effort::default();
                    self.page = Page::Edit(role);
                } else if let Some(effort) = id.strip_prefix("effort:")
                    && let Some(catalog) = &self.catalog
                    && catalog
                        .team_ids(&self.draft.role(role).model)
                        .any(|option| option == effort)
                {
                    self.draft.role_mut(role).effort = Effort(effort.to_owned());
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
                let task = self.assignment(role).task.text();
                if task.trim().is_empty() || task.len() > 16 * 1024 {
                    self.error = Some(tr("teams.taskError"));
                } else if session_owner(&ops.state, &self.target)
                    .is_some_and(|(host, _)| host.supports("agentDesk"))
                {
                    self.busy = super::desk::request(
                        ops,
                        &self.target,
                        "routing",
                        json!({"action":"load"}),
                        "routing",
                    );
                } else {
                    return self.confirm_assignment(ops, role, &Value::Null);
                }
            }
            Page::Assign(role) if id == "open" => {
                let linked = self.assignments[role as usize]
                    .as_ref()
                    .and_then(|draft| draft.linked.as_deref());
                let Some(target) = linked
                    .and_then(|id| super::inbox::session(&ops.state, &self.target.server_id, id))
                    .filter(|t| {
                        t.workspace_id == self.target.workspace_id && t.cwd == self.target.cwd
                    })
                else {
                    self.error = Some(tr("work.unavailable"));
                    return SheetFlow::Stay;
                };
                open_destination(
                    ops,
                    UiEffect::OpenTab {
                        target,
                        placement: TabPlacement::Main,
                    },
                );
                return SheetFlow::Close;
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
            Page::Assign(role) => {
                self.assignment(role).task.handle_event(cx, event, scope);
                if self.supports_policy && self.native_supported && role == Role::Implement {
                    self.assignment(role).files.handle_event(cx, event, scope);
                }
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
            ("start", Page::Assign(role)) if self.clean() && self.can_apply(&ops.state) => {
                let assignment = self.assignment(role);
                let Some(model) = assignment.reviewed_model.take() else {
                    self.error = Some(tr("teams.chooseModel"));
                    return SheetFlow::Stay;
                };
                let task = assignment.task.text();
                let files = assignment.files.text();
                let files: Vec<_> = files
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                self.busy = true;
                let mut request = json!({
                    "type":"agent.team.assign_role.request", "agentId":self.target.id, "revision":self.revision,
                    "expectedModel":model,
                    "role": role, "title": role_label(role), "task": task,
                    "projectId": self.project_id, "provider": self.provider, "cwd": self.target.cwd,
                    "assignmentId": uuid::Uuid::new_v4().to_string(),
                });
                if !files.is_empty() {
                    if !session_owner(&ops.state, &self.target)
                        .is_some_and(|(host, _)| host.supports("agentDesk"))
                    {
                        self.busy = false;
                        self.error = Some(tr("desk.update"));
                        return SheetFlow::Stay;
                    }
                    request["files"] = json!(files);
                }
                ops.request(
                    &self.target.server_id,
                    request,
                    "agent.team.assign_role.response",
                    "assign",
                );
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
        if tag == "team.catalog" {
            self.busy = false;
            self.catalog = None;
            if self.can_apply(&ops.state) {
                match EffortCatalog::for_session(result, &ops.state, &self.target, &self.provider) {
                    Ok(catalog) => self.catalog = Some(catalog),
                    Err(error) => self.error = Some(error),
                }
            }
            return SheetFlow::Stay;
        }
        if tag == "routing" {
            self.busy = false;
            if let Page::Assign(role) = self.page
                && self.clean()
                && self.can_apply(&ops.state)
            {
                let report = match super::desk::result(ops, &self.target, result) {
                    Ok(data)
                        if data["projectId"] == self.project_id
                            && data["provider"] == self.provider =>
                    {
                        data
                    }
                    Ok(_) => {
                        self.error = Some(tr("work.unavailable"));
                        return SheetFlow::Stay;
                    }
                    Err(_) => &Value::Null,
                };
                return self.confirm_assignment(ops, role, report);
            }
            return SheetFlow::Stay;
        }
        if tag == "reports" {
            self.reports_pending = false;
            self.reports_error = response_message(result).or_else(|| {
                let body = result.as_ref().ok()?;
                (body["parentAgentId"].as_str() != self.target.id.as_deref()
                    || !self.owns(&ops.state, &self.project_id, &self.provider))
                .then(|| tr("work.unavailable"))
            });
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
        self.error = super::desk::tool_error(result);
        if let Ok(body) = result
            && self.error.is_none()
        {
            if tag == "assign" {
                if let Page::Assign(role) = self.page {
                    self.assigned(cx, role, body);
                }
            } else if let Err(error) = self.set_config(&ops.state, body) {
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
    fn efforts_follow_the_exact_profile_and_model_in_a_compact_catalog() {
        let snapshot = json!({"compactSnapshot":{
            "thinkingSets":[{"options":[{"id":"deep-v2"},{"id":"off"},{"id":"--bad"}]},
                {"options":[{"id":"auto"},{"id":"off"}]}],
            "entries":[
                {"provider":"omp","status":"ready","models":[{"id":"p/m","thinkingSet":1}]},
                {"provider":"custom","status":"ready","models":[
                    {"id":"p/m","thinkingSet":0,"isDefault":true},
                    {"id":"p/m:high","thinkingSet":1},
                    {"id":"p/hidden","isSelectable":false,"thinkingOptions":[{"id":"hidden"}]}
                ]}
            ]
        }});
        let catalog = EffortCatalog::from_snapshot(&snapshot, "custom").unwrap();
        assert!(catalog.team_ids("").eq(["deep-v2", "off"]));
        assert!(catalog.ids("p/m").eq(["deep-v2", "off"]));
        assert!(catalog.ids("p/m:high").eq(["auto", "off"]));
        assert!(catalog.ids("@writer").eq(["deep-v2", "off", "auto"]));
        assert!(catalog.ids("p/hidden").next().is_none());
        assert!(catalog.ids("p/unknown").next().is_none());
        assert_eq!(effort_label("deep-v2"), "deep-v2");
        assert!(EffortCatalog::from_snapshot(&snapshot, "missing").is_none());
    }

    #[test]
    fn switching_roles_does_not_reassign_an_unsent_task_or_a_linked_session() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let target = PanelTarget::agent("host", "workspace", "/repo", "parent", "");
        let mut team = Teams::new(target, "host".into());
        let draft = team.assignment(Role::Implement);
        draft.task.set_text(&mut cx, "Change the parser");
        draft.linked = Some("worker".into());
        assert!(team.assignment(Role::Review).task.text().is_empty());
        assert!(team.assignment(Role::Review).linked.is_none());
        assert_eq!(
            team.assignment(Role::Implement).task.text(),
            "Change the parser"
        );
        assert_eq!(
            team.assignment(Role::Implement).linked.as_deref(),
            Some("worker")
        );
    }

    #[test]
    fn stale_project_reply_cannot_replace_an_edited_team() {
        use psess_gui_core::DirectorySnapshot;
        use std::sync::Arc;

        let mut state = CoreState::new(json!({"hosts":[{"serverId":"host","directoryKey":1,
            "status":"connected","serverInfo":{"features":{"agentTeams":true}}}]}));
        let directory = DirectorySnapshot {
            agents: [Arc::new(
                json!({"id":"parent","workspaceId":"workspace","cwd":"/repo",
                "provider":"omp"}),
            )]
            .into_iter()
            .collect(),
            workspaces: Arc::new(vec![Arc::new(
                json!({"id":"workspace","projectId":"project"}),
            )]),
            ..Default::default()
        };
        state.directories = Arc::new([(1, Arc::new(directory))].into());
        let target = PanelTarget::agent("host", "workspace", "/repo", "parent", "");
        let mut team = Teams::new(target, "host".into());
        let mut body = json!({"team":Team::default(),"provider":"omp","projectId":"project",
            "revision":"one"});
        team.set_config(&state, &body).unwrap();
        team.draft.review.instructions = "Check this change".into();
        body["projectId"] = json!("different");
        body["revision"] = json!("two");
        assert!(team.set_config(&state, &body).is_err());
        assert_eq!(team.draft.review.instructions, "Check this change");
        assert_eq!(team.revision, "one");
    }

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
