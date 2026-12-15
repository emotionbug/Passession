//! Local exchange of portable definitions. Never import a host identity, run or activation.
use super::inbox::session_owner;
use super::teams::{EffortCatalog, effort_label, error_message as invalid_team};
use super::workflows::{self, Body, Editor};
use super::{ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, desk};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args};
use crate::shell::{PsessShell, ShellRegion, response_message, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreState};
use psess_protocol::agent_team::{Effort, MAX_CONCURRENT, MAX_DOCUMENT_BYTES, Preset, Role, Team};
use psess_protocol::workflows::{
    FEATURE, MAX_STEPS, MAX_WORKFLOWS, WorkflowDefinition, WorkflowStep,
};
use serde_json::{Value, json};

const MAX_BYTES: usize = 320 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Workflow,
    Team,
    Profile,
}

impl Kind {
    fn area(self) -> &'static str {
        match self {
            Self::Workflow => "workflows",
            Self::Team => "teams",
            Self::Profile => "profiles",
        }
    }

    fn title(self) -> String {
        tr(&format!("templates.{}", self.area()))
    }

    fn feature(self) -> &'static str {
        match self {
            Self::Workflow => FEATURE,
            Self::Team => "agentTeams",
            Self::Profile => "agentDesk",
        }
    }
}

const CATALOG: &[(Kind, &[&str])] = &[
    (Kind::Workflow, &["triage", "handover", "independent"]),
    (Kind::Team, &["migration", "regression"]),
    (Kind::Profile, &["audit", "coordinate", "research"]),
];

fn starter(kind: Kind, key: &str) -> Value {
    let text = |part: &str| tr(&format!("templates.{key}.{part}"));
    match kind {
        Kind::Workflow => {
            let providers = match key {
                "independent" => ["omp", "codex", "claude"],
                _ => ["omp"; 3],
            };
            let steps = providers
                .into_iter()
                .zip(["first", "next", "last"])
                .map(|(provider, part)| WorkflowStep {
                    provider: provider.into(),
                    prompt: text(part),
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            json!({"name":text("name"), "steps":steps})
        }
        Kind::Team => {
            let mut team = Team::default();
            if key == "migration" {
                team.preset(Preset::Quality);
            }
            for role in Role::ALL {
                team.role_mut(role).instructions = text(role.id());
            }
            json!(team)
        }
        Kind::Profile => {
            let (role, effort, concurrency) = match key {
                "coordinate" => ("orchestrator", "high", 3),
                "audit" => ("review", "high", 1),
                _ => ("research", "medium", 1),
            };
            json!({"name":text("name"), "role":role, "instructions":text("instructions"),
                "effort":effort, "concurrency":concurrency, "mcp":[], "tools":"essential"})
        }
    }
}

fn invalid() -> String {
    tr("templates.invalid")
}

fn valid_selector(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 256
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_alphanumeric() || "_-.+/@:".contains(c))
            && (s.strip_prefix('@').is_some_and(|id| !id.is_empty())
                || s.split_once('/')
                    .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())))
}

fn valid_names(value: &Value, files: bool) -> bool {
    let Some(items) = value.as_array().filter(|items| items.len() <= 32) else {
        return false;
    };
    items.iter().enumerate().all(|(index, item)| {
        let Some(s) = item.as_str() else { return false };
        if s.is_empty() || items[..index].contains(item) {
            return false;
        }
        if files {
            return s.len() <= 256
                && s.split('/').all(|part| {
                    !part.is_empty()
                        && part == part.trim()
                        && !part.ends_with('.')
                        && !part.eq_ignore_ascii_case(".git")
                        && part
                            .chars()
                            .all(|c| c.is_alphanumeric() || "_-. +()".contains(c))
                });
        }
        s.len() <= 128
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_alphanumeric() || "_-./@".contains(c))
    })
}

// Profiles have no public protocol type. Only copy declarative fields, never a
// list response, an activation flag, MCP configuration or file contents.
fn validate_profile(profile: &Value) -> Result<(), String> {
    let object = profile.as_object().ok_or_else(invalid)?;
    let name = j::text(profile, "name");
    if name.trim().is_empty()
        || name != name.trim()
        || name.len() > 64
        || name.chars().any(char::is_control)
    {
        return Err(tr("templates.invalidName"));
    }
    if !matches!(
        j::text(profile, "role"),
        "minimal"
            | "development"
            | "research"
            | "orchestrator"
            | "review"
            | "autonomous"
            | "custom"
    ) {
        return Err(tr("templates.invalidProfile"));
    }
    for (key, value) in object {
        let valid = match key.as_str() {
            "name" | "role" => true,
            "model" => value.as_str().is_some_and(valid_selector),
            "instructions" => value
                .as_str()
                .is_some_and(|s| s.len() <= 4096 && !s.contains('\0')),
            "effort" => value
                .as_str()
                .is_some_and(|id| id.is_empty() || psess_protocol::providers::valid_omp_effort(id)),
            "tools" => matches!(
                value.as_str(),
                Some("history" | "essential" | "discoverable" | "disabled")
            ),
            "skills" => value.is_boolean(),
            "context" => matches!(value.as_u64(), Some(0 | 4096..=2_000_000)),
            "budget" | "requests" => matches!(value.as_u64(), Some(0..=10_000)),
            "concurrency" => matches!(value.as_u64(), Some(0..=32)),
            "mcp" | "skillNames" | "files" => valid_names(value, key == "files"),
            _ => false,
        };
        if !valid {
            return Err(tr("templates.invalidProfile"));
        }
    }
    Ok(())
}

struct TeamDraft {
    team: Team,
    role: Role,
    model: Field,
    instructions: Field,
    catalog: Option<EffortCatalog>,
    manual_effort: Field,
}

impl TeamDraft {
    fn new(team: Team) -> Self {
        Self {
            model: Field::new(&team.lead.model, &tr("teams.defaultModel")),
            catalog: None,
            manual_effort: Field::new(
                team.lead.effort.selection().unwrap_or_default(),
                &tr("teams.effort.default"),
            ),
            instructions: Field::new(&team.lead.instructions, &tr("teams.instructions"))
                .multiline(),
            team,
            role: Role::Lead,
        }
    }

    fn capture(&mut self) {
        let role = self.team.role_mut(self.role);
        role.model = self.model.text().trim().to_owned();
        role.instructions = self.instructions.text();
        if self.catalog.is_none() {
            let id = self.manual_effort.text();
            role.effort = if id.is_empty() {
                Effort::default()
            } else {
                Effort(id)
            };
        }
    }

    fn validate(&mut self) -> Result<(), String> {
        self.capture();
        self.team.validate().map_err(invalid_team)
    }

    fn change(&mut self, cx: &mut Cx, id: &str) {
        match id {
            "less" if self.team.max_concurrent > 1 => self.team.max_concurrent -= 1,
            "more" if self.team.max_concurrent < MAX_CONCURRENT => self.team.max_concurrent += 1,
            "effort" => {
                self.capture();
                if let Some(catalog) = &self.catalog {
                    let assignment = self.team.role_mut(self.role);
                    let mut ids = catalog.team_ids(&assignment.model);
                    let next = match assignment.effort.selection() {
                        Some(current) => ids.skip_while(|id| *id != current).nth(1),
                        None => ids.next(),
                    };
                    assignment.effort = next.map(|id| Effort(id.to_owned())).unwrap_or_default();
                }
            }
            _ => {
                if let Some(role) = Role::ALL.into_iter().find(|role| role.id() == id) {
                    self.capture();
                    self.role = role;
                    let assignment = self.team.role(role);
                    self.model.set_text(cx, &assignment.model);
                    self.instructions.set_text(cx, &assignment.instructions);
                    self.manual_effort
                        .set_text(cx, assignment.effort.selection().unwrap_or_default());
                }
            }
        }
    }

    fn draw(&mut self, body: &mut Body, scope: &mut Scope) {
        body.note(
            &tr_args(
                "teams.limit",
                &[("limit", &self.team.max_concurrent.to_string())],
            ),
            false,
        );
        if self.team.max_concurrent > 1 {
            body.action("less", "minus", &tr("teams.less"));
        }
        if self.team.max_concurrent < MAX_CONCURRENT {
            body.action("more", "plus", &tr("teams.more"));
        }
        body.divider();
        for role in Role::ALL {
            let name = tr(&format!("teams.roles.{}", role.id()));
            let effort = effort_label(&self.team.role(role).effort.0);
            let icon = if self.role == role {
                "check"
            } else {
                "chevron-right"
            };
            body.action(role.id(), icon, &format!("{name} · {effort}"));
        }
        body.divider();
        body.note(&tr(&format!("teams.briefs.{}", self.role.id())), false);
        body.field(scope, &mut self.model, &tr("teams.model"), false);
        body.field(
            scope,
            &mut self.instructions,
            &tr("teams.instructions"),
            true,
        );
        if self.catalog.is_some() {
            body.action("effort", "rotate-ccw", &tr("templates.effort"));
        } else {
            body.field(
                scope,
                &mut self.manual_effort,
                &tr("teams.effortTitle"),
                false,
            );
            body.action("team.retry", "refresh-cw", &tr("teams.retry"));
        }
        body.note(&tr("templates.teamHint"), false);
    }
}

struct ProfileDraft {
    profile: Value,
    name: Field,
    instructions: Field,
    settings: String,
}

impl ProfileDraft {
    fn capture(&mut self) -> Result<(), String> {
        self.profile["name"] = json!(self.name.text().trim());
        let instructions = self.instructions.text();
        if self.profile.get("instructions").is_some() || !instructions.is_empty() {
            self.profile["instructions"] = Value::String(instructions);
        }
        validate_profile(&self.profile)
    }
}

enum Draft {
    Workflow(Box<Editor>),
    Team(Box<TeamDraft>),
    Profile(Box<ProfileDraft>),
}

impl Draft {
    fn parse(text: &str) -> Result<Self, String> {
        if text.len() > MAX_BYTES {
            return Err(tr("templates.tooLarge"));
        }
        let value = serde_json::from_str(text).map_err(|e| format!("{}: {e}", invalid()))?;
        Self::load(value)
    }

    fn load(value: Value) -> Result<Self, String> {
        let fields = value.as_object().ok_or_else(invalid)?;
        if let Some(steps) = fields.get("steps") {
            let steps = steps.as_array().ok_or_else(invalid)?;
            if fields.len() != 2
                || !(1..=MAX_STEPS).contains(&steps.len())
                || steps.iter().any(|step| {
                    step.as_object().is_none_or(|m| {
                        m.keys().any(|k| {
                            !matches!(
                                k.as_str(),
                                "model" | "prompt" | "provider" | "requireApproval"
                            )
                        })
                    })
                })
            {
                return Err(invalid());
            }
            let definition: WorkflowDefinition =
                serde_json::from_value(value).map_err(|_| invalid())?;
            workflows::validate_definition(&definition.name, &definition.steps)?;
            Ok(Self::Workflow(Box::new(Editor::new_copy(definition))))
        } else if fields.contains_key("version") {
            let team: Team = serde_json::from_value(value).map_err(|_| tr("teams.importError"))?;
            team.validate().map_err(invalid_team)?;
            Ok(Self::Team(Box::new(TeamDraft::new(team))))
        } else if fields.contains_key("role") {
            validate_profile(&value)?;
            let settings = fields
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "name" | "instructions"))
                .map(|(key, v)| format!("{}: {v}", tr(&format!("templates.settings.{key}"))))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(Self::Profile(Box::new(ProfileDraft {
                name: Field::new(j::text(&value, "name"), &tr("templates.name")),
                instructions: Field::new(
                    j::text(&value, "instructions"),
                    &tr("teams.instructions"),
                )
                .multiline(),
                profile: value,
                settings,
            })))
        } else {
            Err(invalid())
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Workflow(_) => Kind::Workflow,
            Self::Team(_) => Kind::Team,
            Self::Profile(_) => Kind::Profile,
        }
    }

    fn document(&mut self) -> Result<Value, String> {
        match self {
            Self::Workflow(editor) => Ok(json!(editor.definition()?)),
            Self::Team(editor) => {
                editor.validate()?;
                Ok(json!(editor.team))
            }
            Self::Profile(editor) => {
                editor.capture()?;
                Ok(editor.profile.clone())
            }
        }
    }

    fn export(&mut self) -> Result<String, String> {
        let text = serde_json::to_string_pretty(&self.document()?).map_err(|_| invalid())?;
        if self.kind() == Kind::Team && text.len() > MAX_DOCUMENT_BYTES {
            return Err(tr("teams.sizeError"));
        }
        if text.len() > MAX_BYTES {
            return Err(tr("templates.tooLarge"));
        }
        Ok(text)
    }

    fn draw(&mut self, body: &mut Body, scope: &mut Scope) {
        match self {
            Self::Workflow(editor) => {
                let automatic = editor.automatic_steps();
                if automatic > 0 {
                    body.note(
                        &tr_args("templates.automatic", &[("count", &automatic.to_string())]),
                        true,
                    );
                }
                body.editor(scope, editor);
            }
            Self::Team(editor) => editor.draw(body, scope),
            Self::Profile(editor) => {
                body.field(scope, &mut editor.name, &tr("templates.name"), false);
                body.field(
                    scope,
                    &mut editor.instructions,
                    &tr("teams.instructions"),
                    true,
                );
                body.note(&editor.settings, false);
                if editor.profile.get("mcp").is_none() {
                    body.note(&tr("templates.inheritMcp"), false);
                }
                body.note(&tr("templates.profileHint"), false);
            }
        }
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        match self {
            Self::Workflow(editor) => editor.handle_event(cx, event, scope),
            Self::Team(editor) => {
                editor.model.handle_event(cx, event, scope);
                editor.instructions.handle_event(cx, event, scope);
                if editor.catalog.is_none() {
                    editor.manual_effort.handle_event(cx, event, scope);
                }
            }
            Self::Profile(editor) => {
                editor.name.handle_event(cx, event, scope);
                editor.instructions.handle_event(cx, event, scope);
            }
        }
    }
}

struct Owner {
    target: PanelTarget,
    project: String,
    provider: String,
    directory: String,
}

impl Owner {
    fn check(&self, state: &CoreState, kind: Kind) -> Result<(), String> {
        let (host, agent) = session_owner(state, &self.target).ok_or_else(unavailable)?;
        let workspace = host
            .workspace(&self.target.workspace_id)
            .ok_or_else(unavailable)?;
        if agent["provider"] != self.provider
            || workspace["projectId"] != self.project
            || workspace["workspaceDirectory"] != self.directory
        {
            return Err(unavailable());
        }
        if !host.supports(kind.feature()) {
            return Err(tr("templates.update"));
        }
        Ok(())
    }

    fn team_revision<'a>(&self, body: &'a Value, source: Option<&str>) -> Result<&'a str, String> {
        if body["projectId"] != self.project
            || body["provider"] != self.provider
            || !body["nativeEnabled"].is_boolean()
        {
            return Err(unavailable());
        }
        let current = body["revision"].as_str().ok_or_else(unavailable)?;
        if source.is_some_and(|revision| revision != current) {
            return Err(tr("templates.teamChanged"));
        }
        Ok(current)
    }

    fn workflow_list(&self, payload: &Value) -> Result<Vec<Value>, String> {
        let rows = payload["workflows"]
            .as_array()
            .filter(|rows| rows.len() <= MAX_WORKFLOWS)
            .ok_or_else(unavailable)?;
        rows.iter()
            .map(|row| {
                if row["workspaceId"] != self.target.workspace_id
                    || !row["definition"]["name"].is_string()
                {
                    return Err(unavailable());
                }
                // Retain the template, not the session history, prior results or checkout path.
                Ok(row["definition"].clone())
            })
            .collect()
    }
}

fn unavailable() -> String {
    tr("work.unavailable")
}

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, agent)) = session_owner(&ui.state, &target) else {
        ui.toast(unavailable(), true);
        return;
    };
    let Some(workspace) = host.workspace(&target.workspace_id) else {
        ui.toast(unavailable(), true);
        return;
    };
    let project = j::text(workspace, "projectId");
    let directory = j::text(workspace, "workspaceDirectory");
    let provider = j::text(agent, "provider");
    if project.is_empty() || directory.is_empty() || provider.is_empty() {
        ui.toast(unavailable(), true);
        return;
    }
    let owner = Owner {
        target,
        project: project.into(),
        directory: directory.into(),
        provider: provider.into(),
    };
    let sheet = Marketplace {
        location: format!("{} · {directory}", host.display_label()),
        owner,
        page: Page::Catalog,
        pending: None,
        error: None,
        team_revision: None,
        source_revision: None,
        draft: None,
        transfer: Field::new("", &tr("templates.paste")).multiline(),
    };
    shell.data.overlays.open_sheet(Box::new(sheet));
    shell.invalidate_region(cx, ShellRegion::Overlays);
}

enum Page {
    Catalog,
    Saved(Kind, Vec<Value>),
    Transfer,
    Review,
    Done(Kind),
}

struct Marketplace {
    location: String,
    owner: Owner,
    page: Page,
    pending: Option<&'static str>,
    error: Option<String>,
    team_revision: Option<String>,
    source_revision: Option<String>,
    draft: Option<Draft>,
    transfer: Field,
}

impl Marketplace {
    fn load(&mut self, ops: &mut SheetOps, kind: Kind, saving: bool) -> Result<(), String> {
        self.owner.check(&ops.state, kind)?;
        let target = &self.owner.target;
        let tag = match kind {
            Kind::Workflow => {
                ops.request(&target.server_id, json!({"type":"automation.workflow.list.request", "workspaceId":target.workspace_id}),
                    "automation.workflow.list.response", "workflow.list");
                "workflow.list"
            }
            Kind::Team => {
                let tag = if saving { "team.prepare" } else { "team.list" };
                ops.request(
                    &target.server_id,
                    json!({"type":"agent.team.get_config.request", "agentId":target.id, "providerEfforts":true}),
                    "agent.team.get_config.response",
                    tag,
                );
                tag
            }
            Kind::Profile => {
                let tag = if saving {
                    "profile.prepare"
                } else {
                    "profile.list"
                };
                if !desk::request(ops, target, "profiles", json!({"action":"list"}), tag) {
                    return Ok(());
                }
                tag
            }
        };
        self.pending = Some(tag);
        Ok(())
    }

    fn review(&mut self, draft: Draft, ops: &mut SheetOps) {
        if matches!(draft, Draft::Team(_)) && self.owner.check(&ops.state, Kind::Team).is_ok() {
            EffortCatalog::request(ops, &self.owner.target);
            self.pending = Some("team.catalog");
        }
        self.draft = Some(draft);
        self.page = Page::Review;
    }

    fn act(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> Result<SheetFlow, String> {
        if id == "sheet:back" {
            if matches!(self.page, Page::Transfer) && self.draft.is_some() {
                self.page = Page::Review;
            } else {
                self.draft = None;
                self.source_revision = None;
                self.page = Page::Catalog;
            }
            return Ok(SheetFlow::Stay);
        }
        match &self.page {
            Page::Catalog => {
                if id == "import" {
                    self.transfer.set_text(cx, "");
                    self.transfer.focus(cx);
                    self.page = Page::Transfer;
                } else {
                    for &(kind, keys) in CATALOG {
                        if kind.area() == id {
                            self.load(ops, kind, false)?;
                            break;
                        }
                        if keys.contains(&id) {
                            self.review(Draft::load(starter(kind, id))?, ops);
                            break;
                        }
                    }
                }
            }
            Page::Saved(kind, rows) => {
                if let Some(row) = id
                    .strip_prefix("row:")
                    .and_then(|i| i.parse::<usize>().ok())
                    .and_then(|i| rows.get(i))
                {
                    let draft = Draft::load(row.clone())?;
                    if draft.kind() != *kind {
                        return Err(invalid());
                    }
                    self.review(draft, ops);
                }
            }
            Page::Transfer if id == "parse" => {
                let draft = Draft::parse(&self.transfer.text())?;
                self.review(draft, ops);
            }
            Page::Review => {
                let draft = self.draft.as_mut().ok_or_else(invalid)?;
                match id {
                    "edit" => {
                        self.transfer.set_text(cx, &draft.export()?);
                        self.page = Page::Transfer;
                    }
                    "copy" => {
                        let text = draft.export()?;
                        cx.copy_to_clipboard(&text);
                        ops.toast(tr("templates.copied"), false);
                    }
                    "save" => {
                        let kind = draft.kind();
                        match draft {
                            Draft::Workflow(editor) => {
                                self.owner.check(&ops.state, kind)?;
                                editor.save(ops, &self.owner.target)?;
                                self.pending = Some("workflow.save");
                            }
                            Draft::Team(editor) => {
                                editor.validate()?;
                                self.load(ops, kind, true)?;
                            }
                            Draft::Profile(editor) => {
                                editor.capture()?;
                                self.load(ops, kind, true)?;
                            }
                        }
                    }
                    _ => match draft {
                        Draft::Workflow(editor) => editor.change(cx, id),
                        Draft::Team(editor) if id == "team.retry" => {
                            self.owner.check(&ops.state, Kind::Team)?;
                            editor.capture();
                            EffortCatalog::request(ops, &self.owner.target);
                            self.pending = Some("team.catalog");
                        }
                        Draft::Team(editor) => editor.change(cx, id),
                        Draft::Profile(_) => {}
                    },
                }
            }
            Page::Done(kind) if id == "open" => {
                self.owner.check(&ops.state, *kind)?;
                desk::launch(ops, self.owner.target.clone(), kind.area());
                return Ok(SheetFlow::Close);
            }
            _ => {}
        }
        Ok(SheetFlow::Stay)
    }

    fn receive(
        &mut self,
        ops: &mut SheetOps,
        tag: &str,
        result: &Result<Value, CoreError>,
    ) -> Result<SheetFlow, String> {
        let target = &self.owner.target;
        let kind = match tag {
            "workflow.list" | "workflow.save" => Kind::Workflow,
            "team.list" | "team.prepare" | "team.save" | "team.catalog" => Kind::Team,
            "profile.list" | "profile.prepare" | "profile.save" => Kind::Profile,
            _ => return Err(unavailable()),
        };
        self.owner.check(&ops.state, kind)?;
        if tag == "team.catalog" {
            let Some(Draft::Team(editor)) = &mut self.draft else {
                return Err(unavailable());
            };
            editor.catalog = Some(EffortCatalog::for_session(
                result,
                &ops.state,
                target,
                &self.owner.provider,
            )?);
            return Ok(SheetFlow::Stay);
        }
        let body = if kind == Kind::Profile {
            let data = desk::result(ops, target, result)?;
            if data["projectId"] != self.owner.project || data["provider"] != self.owner.provider {
                return Err(unavailable());
            }
            data
        } else {
            if let Some(error) = response_message(result) {
                return Err(error);
            }
            result.as_ref().map_err(|_| unavailable())?
        };
        match tag {
            "workflow.list" => self.page = Page::Saved(kind, self.owner.workflow_list(body)?),
            "team.list" => {
                let revision = self.owner.team_revision(body, None)?;
                self.source_revision = Some(revision.to_owned());
                let rows = if revision.is_empty() {
                    Vec::new()
                } else {
                    vec![body["team"].clone()]
                };
                self.page = Page::Saved(kind, rows);
            }
            "profile.list" => {
                let rows = body["profiles"]
                    .as_array()
                    .filter(|rows| rows.len() <= 32)
                    .ok_or_else(unavailable)?;
                for row in rows {
                    validate_profile(row)?;
                }
                self.page = Page::Saved(kind, rows.clone());
            }
            "team.prepare" => {
                let revision = self
                    .owner
                    .team_revision(body, self.source_revision.as_deref())?;
                self.team_revision = Some(revision.to_owned());
                let warning = tr(if body["nativeEnabled"] == true {
                    "templates.disable"
                } else {
                    "templates.replace"
                });
                let message = format!(
                    "{} · {}\n{}\n\n{warning}",
                    target.server_id,
                    self.owner.provider,
                    j::text(body, "project")
                );
                return Ok(SheetFlow::Push(Box::new(ConfirmSheet::new(
                    ops,
                    &tr("templates.teams"),
                    &message,
                    &tr("templates.confirm"),
                    !revision.is_empty(),
                    "replace",
                ))));
            }
            "profile.prepare" => {
                let Some(Draft::Profile(editor)) = self.draft.as_ref() else {
                    return Err(invalid());
                };
                let profile = &editor.profile;
                let revision = body["revision"].as_str().ok_or_else(unavailable)?;
                let rows = body["profiles"].as_array().ok_or_else(unavailable)?;
                if rows.iter().any(|row| row["name"] == profile["name"])
                    || body["active"] == profile["name"]
                {
                    return Err(tr("templates.conflict"));
                }
                if desk::request(
                    ops,
                    target,
                    "profiles",
                    json!({"action":"save", "revision":revision,
                    "createOnly":true, "profile":profile}),
                    "profile.save",
                ) {
                    self.pending = Some("profile.save");
                }
            }
            _ => {
                let saved = match self.draft.as_ref() {
                    Some(Draft::Workflow(editor)) => {
                        body["workflow"]["id"] == editor.id
                            && body["workflow"]["workspaceId"] == target.workspace_id
                            && body["workflow"]["run"].is_null()
                    }
                    Some(Draft::Team(editor)) => {
                        !self.owner.team_revision(body, None)?.is_empty()
                            && body["nativeEnabled"] == false
                            && body["team"] == json!(editor.team)
                    }
                    Some(Draft::Profile(editor)) => {
                        body["active"] != editor.profile["name"]
                            && body["profiles"].as_array().is_some_and(|rows| {
                                rows.iter().any(|row| row["name"] == editor.profile["name"])
                            })
                    }
                    None => false,
                };
                if !saved {
                    return Err(tr("shell.commands.hostRejected"));
                }
                self.draft = None;
                self.page = Page::Done(kind);
            }
        }
        Ok(SheetFlow::Stay)
    }

    fn settle(&mut self, result: Result<SheetFlow, String>) -> SheetFlow {
        match result {
            Ok(flow) => flow,
            Err(error) => {
                self.error = Some(error);
                SheetFlow::Stay
            }
        }
    }
}

impl Sheet for Marketplace {
    fn title(&self) -> String {
        match &self.page {
            Page::Catalog => tr("desk.templates"),
            Page::Saved(kind, _) | Page::Done(kind) => kind.title(),
            Page::Review => tr("templates.review"),
            Page::Transfer => tr("templates.json"),
        }
    }

    fn max_width(&self) -> f64 {
        610.0
    }

    fn can_go_back(&self) -> bool {
        self.pending.is_none() && !matches!(self.page, Page::Catalog)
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
            interactive: interactive && self.pending.is_none(),
        };
        body.note(&self.location, false);
        if let Some(error) = &self.error {
            body.note(error, true);
        }
        if self.pending.is_some() {
            body.note(&tr("teams.pending"), false);
            return body.y - y;
        }
        match &self.page {
            Page::Catalog => {
                body.note(&tr("templates.intro"), false);
                body.action("import", "clipboard-paste", &tr("templates.paste"));
                for &(kind, keys) in CATALOG {
                    body.divider();
                    body.note(&kind.title(), false);
                    for key in keys {
                        body.action(key, "plus", &tr(&format!("templates.{key}.name")));
                    }
                    body.action(
                        kind.area(),
                        "chevron-right",
                        &tr(&format!("templates.saved.{}", kind.area())),
                    );
                }
            }
            Page::Saved(kind, rows) => {
                if rows.is_empty() {
                    body.note(&tr("templates.empty"), false);
                } else {
                    body.note(&tr("templates.select"), false);
                    for (index, row) in rows.iter().enumerate() {
                        let label = if *kind == Kind::Team {
                            tr("teams.title")
                        } else {
                            j::text(row, "name").to_owned()
                        };
                        body.action(&format!("row:{index}"), "chevron-right", &label);
                    }
                }
            }
            Page::Transfer => {
                body.note(&tr("templates.format"), false);
                self.transfer.set_read_only(body.cx, !body.interactive);
                self.transfer
                    .draw(body.cx, scope, rect(x, body.y, w, 184.0));
                body.y += 190.0;
                body.action("parse", "chevron-right", &tr("templates.review"));
            }
            Page::Review => {
                if let Some(draft) = &mut self.draft {
                    body.note(&draft.kind().title(), false);
                    draft.draw(&mut body, scope);
                    body.divider();
                    body.action("edit", "pencil", &tr("templates.json"));
                    body.note(&tr("templates.private"), false);
                    body.action("copy", "copy", &tr("templates.copy"));
                    body.action(
                        "save",
                        "check",
                        &tr(&format!("templates.save.{}", draft.kind().area())),
                    );
                }
            }
            Page::Done(kind) => {
                body.note(&tr("templates.done"), false);
                body.action(
                    "open",
                    "chevron-right",
                    &tr(&format!("templates.open.{}", kind.area())),
                );
            }
        }
        body.y - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() || self.team_revision.is_some() {
            return SheetFlow::Stay;
        }
        self.error = None;
        let result = self.act(cx, id, ops);
        self.settle(result)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_none() && self.team_revision.is_none() {
            match self.page {
                Page::Transfer => {
                    self.transfer.handle_event(cx, event, scope);
                }
                Page::Review => {
                    if let Some(draft) = &mut self.draft {
                        draft.handle_event(cx, event, scope);
                    }
                }
                _ => {}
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
        if self.pending != Some(tag) {
            return SheetFlow::Stay;
        }
        self.pending = None;
        let result = self.receive(ops, tag, result);
        self.settle(result)
    }

    fn on_deliver(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag != "replace" {
            return SheetFlow::Stay;
        }
        let Some(revision) = self.team_revision.take() else {
            return SheetFlow::Stay;
        };
        let Some(Draft::Team(editor)) = &self.draft else {
            return SheetFlow::Stay;
        };
        if value == true {
            if let Err(error) = self.owner.check(&ops.state, Kind::Team) {
                self.error = Some(error);
                return SheetFlow::Stay;
            }
            let target = &self.owner.target;
            ops.request(
                &target.server_id,
                json!({"type":"agent.team.save_config.request", "agentId":target.id,
                "revision":revision, "projectId":self.owner.project, "provider":self.owner.provider,
                "nativeEnabled":false, "team":editor.team}),
                "agent.team.save_config.response",
                "team.save",
            );
            self.pending = Some("team.save");
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_create_a_fresh_workflow_with_explicit_approval_settings() {
        let document = json!({"name":"Check", "steps":[
            {"provider":"omp", "model":null, "prompt":"inspect", "requireApproval":true},
            {"provider":"codex", "model":"custom", "prompt":"review", "requireApproval":false}
        ]});
        let mut draft = Draft::load(document.clone()).unwrap();
        let mut imported = Draft::parse(&draft.export().unwrap()).unwrap();
        assert_eq!(imported.document().unwrap(), document);
        let (Draft::Workflow(original), Draft::Workflow(copy)) = (draft, imported) else {
            panic!()
        };
        assert_ne!(original.id, copy.id);
        assert_eq!(copy.automatic_steps(), 1);
    }

    #[test]
    fn never_imports_actions_or_host_configuration_as_a_definition() {
        let mut workflow = starter(Kind::Workflow, "triage");
        workflow["steps"][0]["run"] = json!(true);
        assert!(Draft::load(workflow).is_err());
        assert!(Draft::load(json!({"name":"none", "steps":[]})).is_err());
        let mut team = json!(Team::default());
        team["nativeEnabled"] = json!(true);
        assert!(Draft::load(team).is_err());
        for extra in [
            json!({"active":true}),
            json!({"mcp":[{"token":"local"}]}),
            json!({"files":["../outside"]}),
        ] {
            let mut profile = starter(Kind::Profile, "audit");
            profile
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(Draft::load(profile).is_err());
        }
    }

    fn owner() -> Owner {
        Owner {
            target: PanelTarget::agent("host", "workspace", "/repo", "agent", ""),
            project: "project".into(),
            provider: "omp".into(),
            directory: "/repo".into(),
        }
    }

    #[test]
    fn team_template_cycles_only_the_selected_models_reported_efforts() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut editor = TeamDraft::new(Team::default());
        let snapshot = json!({"entries":[{"provider":"custom","status":"ready","models":[
            {"id":"p/a","thinkingOptions":[{"id":"deep-v2"},{"id":"auto"}]},
            {"id":"p/b","thinkingOptions":[{"id":"minimal"}]}
        ]}]});
        editor.catalog = EffortCatalog::from_snapshot(&snapshot, "custom");
        editor.model.set_text(&mut cx, "p/a");
        editor.change(&mut cx, "effort");
        assert_eq!(editor.team.lead.effort.selection(), Some("deep-v2"));
        editor.change(&mut cx, "effort");
        assert_eq!(editor.team.lead.effort.selection(), Some("auto"));
        editor.model.set_text(&mut cx, "p/b");
        editor.change(&mut cx, "effort");
        assert_eq!(editor.team.lead.effort.selection(), None);
        editor.change(&mut cx, "effort");
        assert_eq!(editor.team.lead.effort.selection(), Some("minimal"));
    }

    #[test]
    fn offline_team_template_preserves_manual_ids_but_refuses_injected_options() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut editor = TeamDraft::new(Team::default());
        editor.manual_effort.set_text(&mut cx, "deep-v2");
        editor.change(&mut cx, "review");
        editor.manual_effort.set_text(&mut cx, "--config");
        assert!(editor.validate().is_err());
        editor.manual_effort.set_text(&mut cx, "");
        editor.validate().unwrap();
        assert_eq!(editor.team.lead.effort.selection(), Some("deep-v2"));
        assert_eq!(editor.team.review.effort.selection(), None);
    }

    #[test]
    fn editing_a_saved_team_cannot_overwrite_changes_from_another_client() {
        let owner = owner();
        let mut current =
            json!({"projectId":"project","provider":"omp","nativeEnabled":true,"revision":"new"});
        assert!(owner.team_revision(&current, Some("old")).is_err());
        assert_eq!(owner.team_revision(&current, Some("new")).unwrap(), "new");
        current["provider"] = json!("codex");
        assert!(owner.team_revision(&current, None).is_err());
    }

    #[test]
    fn workflow_exports_exclude_runs_and_refuse_a_different_workspace() {
        let owner = owner();
        let definition = starter(Kind::Workflow, "independent");
        let mut payload = json!({"workflows":[{"id":"host-only", "workspaceId":"workspace", "definition":definition,
            "run":{"completed":[{"output":"confidential"}]}}]});
        let rows = owner.workflow_list(&payload).unwrap();
        assert_eq!(rows, vec![definition]);
        payload["workflows"][0]["workspaceId"] = json!("other");
        assert!(owner.workflow_list(&payload).is_err());
    }

    #[test]
    fn remix_keeps_worker_limits_and_distinguishes_inherited_from_disabled_mcp() {
        let mut profile = json!({
            "name":"Repo review", "role":"review", "model":"", "effort":"",
            "requests":18, "skills":true, "skillNames":["review/docs"], "files":["src/main.rs"]
        });
        for inherited in [true, false] {
            if !inherited {
                profile["mcp"] = json!([]);
            }
            let mut draft = Draft::load(profile.clone()).unwrap();
            assert_eq!(draft.document().unwrap(), profile);
        }
    }

    #[test]
    fn bundled_documents_round_trip_without_losing_role_briefs_or_mcp_restrictions() {
        for &(kind, keys) in CATALOG {
            for key in keys {
                let document = starter(kind, key);
                let mut draft = Draft::load(document.clone()).unwrap();
                let mut imported = Draft::parse(&draft.export().unwrap()).unwrap();
                assert_eq!(imported.document().unwrap(), document);
            }
        }
    }
}
