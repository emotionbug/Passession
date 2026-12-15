//! Project OMP profiles. Import opens an inactive draft; only a separate, confirmed
//! activation changes launches. The clipboard never includes host configuration.
use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops, desk, teams::EffortCatalog,
    workflows::Body,
};
use crate::common::{PanelTarget, UiContext, json as j, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

const ROLES: &[&str] = &[
    "minimal",
    "development",
    "research",
    "orchestrator",
    "review",
    "autonomous",
    "custom",
];
const LOADS: &[&str] = &["history", "essential", "discoverable", "disabled"];

fn label(id: &str) -> String {
    tr(&format!("ompProfiles.{id}"))
}

fn option(group: &str, value: &str) -> String {
    if group == "effort" && !value.is_empty() {
        let key = format!("ompProfiles.effort.{value}");
        return crate::common::i18n::with_translation(&key, |text| {
            if text == key || value == "default" {
                value
            } else {
                text
            }
            .to_owned()
        });
    }
    let value = if value.is_empty() { "default" } else { value };
    label(&format!("{group}.{value}"))
}

// One immutable set per open picker. Neither loading nor choosing a different
// catalog model is permission to overwrite an existing profile or rule.
#[derive(Default)]
pub(super) struct EffortPicker {
    ids: Vec<String>,
    unavailable: bool,
}

impl EffortPicker {
    pub(super) fn request(ops: &mut SheetOps, target: &PanelTarget) {
        ops.request(
            &target.server_id,
            json!({"type":"get_providers_snapshot_request","cwd":target.cwd}),
            "get_providers_snapshot_response",
            "efforts",
        );
    }

    pub(super) fn new(
        payload: Option<&Value>,
        provider: &str,
        model: &str,
        selected: &str,
    ) -> Self {
        let catalog = payload.and_then(|p| EffortCatalog::from_snapshot(p, provider));
        let mut ids = vec![String::new()];
        if let Some(catalog) = &catalog {
            ids.extend(catalog.ids(model.trim()).map(str::to_owned));
        }
        if psess_protocol::providers::valid_omp_effort(selected)
            && !ids.iter().any(|id| id == selected)
        {
            ids.push(selected.to_owned());
        }
        Self {
            ids,
            unavailable: catalog.is_none() && !provider.is_empty(),
        }
    }

    pub(super) fn draw(&self, body: &mut Body, selected: &str, inherit: &str) {
        if self.unavailable {
            body.note(&tr("handoff.noModels"), true);
            body.action("efforts", "refresh-cw", &tr("teams.retry"));
        }
        for (i, value) in self.ids.iter().enumerate() {
            let name;
            let title = if value.is_empty() {
                inherit
            } else {
                name = option("effort", value);
                &name
            };
            body.action(
                &format!("effort:{i}"),
                if selected == value {
                    "check"
                } else {
                    "chevron-right"
                },
                title,
            );
        }
    }

    pub(super) fn pick(&self, id: &str) -> Option<&str> {
        let i = id.strip_prefix("effort:")?.parse::<usize>().ok()?;
        self.ids.get(i).map(String::as_str)
    }
}

fn lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

fn number(text: &str) -> Result<u32, String> {
    match text.trim() {
        "" => Ok(0),
        n => n.parse().map_err(|_| label("integer")),
    }
}

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, _)) = super::inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Profiles {
        host: host.display_label(),
        target,
        data: Value::Null,
        page: Page::List,
        pending: false,
        error: None,
        note: None,
        draft: None,
        efforts: EffortPicker::default(),
        transfer: Field::new("", &tr("teams.paste")).multiline(),
    };
    let mut ops = SheetOps::new(ui);
    sheet.send(&mut ops, "list", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    List,
    Details(usize),
    Import,
    Edit,
    Role,
    Effort,
    Tools,
    Limits,
}

struct Draft {
    original: Option<String>,
    name: Field,
    role: String,
    effort: String,
    model: Field,
    instructions: Field,
    tools: String,
    inherit_mcp: bool,
    mcp: Field,
    skills: bool,
    skill_names: Field,
    files: Field,
    context: Field,
    concurrency: Field,
    budget: Field,
    requests: Field,
}

impl Draft {
    fn new(profile: &Value, existing: bool) -> Self {
        let name = j::text(profile, "name");
        let list = |key| {
            let text = j::array(profile, key)
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            Field::new(&text, &label("onePerLine")).multiline()
        };
        let limit = |key: &str| {
            let n = profile[key].as_u64().unwrap_or(0);
            Field::new(&if n == 0 { String::new() } else { n.to_string() }, "0")
        };
        Self {
            original: existing.then(|| name.to_owned()),
            name: Field::new(name, &label("name")),
            role: profile["role"].as_str().unwrap_or("custom").into(),
            effort: j::text(profile, "effort").into(),
            model: Field::new(j::text(profile, "model"), &tr("teams.defaultModel")),
            instructions: Field::new(j::text(profile, "instructions"), &tr("teams.instructions"))
                .multiline(),
            tools: profile["tools"].as_str().unwrap_or("history").into(),
            inherit_mcp: !profile["mcp"].is_array(),
            mcp: list("mcp"),
            skills: profile["skills"] != false,
            skill_names: list("skillNames"),
            files: list("files"),
            context: limit("context"),
            concurrency: limit("concurrency"),
            budget: limit("budget"),
            requests: limit("requests"),
        }
    }

    fn value(&self) -> Result<Value, String> {
        let name = self.name.text();
        if name.trim().is_empty() || name.trim().len() > 64 {
            return Err(label("nameError"));
        }
        let mut value = json!({
            "name":name.trim(), "role":self.role, "model":self.model.text().trim(),
            "effort":self.effort, "instructions":self.instructions.text(), "tools":self.tools,
            "skills":self.skills, "skillNames":lines(&self.skill_names.text()), "files":lines(&self.files.text()),
            "budget":number(&self.budget.text())?, "requests":number(&self.requests.text())?,
            "context":number(&self.context.text())?, "concurrency":number(&self.concurrency.text())?
        });
        if !self.inherit_mcp {
            value["mcp"] = json!(lines(&self.mcp.text()));
        }
        Ok(value)
    }

    fn draw(&mut self, body: &mut Body, scope: &mut Scope, page: Page) {
        match page {
            Page::Edit => {
                body.field(scope, &mut self.name, &label("name"), false);
                body.action("role", "chevron-right", &option("roles", &self.role));
                body.note(&option("brief", &self.role), false);
                body.field(scope, &mut self.model, &tr("teams.ompModel"), false);
                body.action(
                    "effort",
                    "chevron-right",
                    &format!(
                        "{} · {}",
                        tr("teams.effortTitle"),
                        option("effort", &self.effort)
                    ),
                );
                body.field(
                    scope,
                    &mut self.instructions,
                    &tr("teams.instructions"),
                    true,
                );
                body.action(
                    "tools",
                    "chevron-right",
                    &format!("{} · {}", label("load"), option("tools", &self.tools)),
                );
                body.action("limits", "chevron-right", &label("limits"));
                body.divider();
                body.note(&label("saveHint"), false);
                body.action("save", "check", &label("save"));
            }
            Page::Limits => {
                body.note(&label("limitsHint"), false);
                body.field(scope, &mut self.context, &label("context"), false);
                body.field(scope, &mut self.requests, &label("requests"), false);
                body.field(scope, &mut self.budget, &label("budget"), false);
                body.field(scope, &mut self.concurrency, &label("concurrency"), false);
                body.field(scope, &mut self.files, &label("files"), true);
                body.note(&label("scope"), false);
                body.action("done", "check", &label("done"));
            }
            Page::Tools => {
                body.note(&label("loadHint"), false);
                for mode in LOADS {
                    body.action(
                        mode,
                        if self.tools == *mode {
                            "check"
                        } else {
                            "chevron-right"
                        },
                        &option("tools", mode),
                    );
                }
                body.divider();
                body.action(
                    "mcp",
                    "sliders-horizontal",
                    &label(if self.inherit_mcp {
                        "mcpInherit"
                    } else {
                        "mcpSelected"
                    }),
                );
                if !self.inherit_mcp {
                    body.field(scope, &mut self.mcp, &label("mcpNames"), true);
                }
                body.action(
                    "skills",
                    "book-open",
                    &label(if self.skills { "skillsOn" } else { "skillsOff" }),
                );
                if self.skills {
                    body.field(scope, &mut self.skill_names, &label("skillNames"), true);
                }
                body.note(&label("restrictions"), false);
                body.action("done", "check", &label("done"));
            }
            Page::Role => {
                for (index, choice) in ROLES.iter().enumerate() {
                    body.action(
                        &format!("pick:{index}"),
                        if self.role == *choice {
                            "check"
                        } else {
                            "chevron-right"
                        },
                        &option("roles", choice),
                    );
                }
            }
            _ => {}
        }
    }
}

struct Profiles {
    host: String,
    target: PanelTarget,
    data: Value,
    page: Page,
    pending: bool,
    error: Option<String>,
    note: Option<String>,
    transfer: Field,
    draft: Option<Draft>,
    efforts: EffortPicker,
}

impl Profiles {
    fn owns(&self, ops: &SheetOps, data: &Value) -> bool {
        super::inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, agent)| {
            agent["provider"] == data["provider"]
                && host
                    .workspace(&self.target.workspace_id)
                    .is_none_or(|w| w["projectId"] == data["projectId"])
        })
    }

    fn send(&mut self, ops: &mut SheetOps, action: &str, mut input: Value) {
        input["action"] = json!(action);
        input["revision"] = self.data["revision"].clone();
        if action != "list" {
            if !self.owns(ops, &self.data) {
                self.error = Some(tr("work.unavailable"));
                return;
            }
            input["projectId"] = self.data["projectId"].clone();
            input["provider"] = self.data["provider"].clone();
        }
        self.pending = desk::request(ops, &self.target, "profiles", input, action);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn confirm(&self, ops: &SheetOps, tag: &str, name: &str) -> SheetFlow {
        let title = label(tag);
        let message = format!(
            "{} · {}\n{}\n{name}\n\n{}",
            self.host,
            j::text(&self.data, "provider"),
            self.target.cwd,
            label(&format!("{tag}Hint"))
        );
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &title,
            &message,
            &title,
            tag == "delete",
            tag,
        )))
    }

    fn save(&mut self, ops: &mut SheetOps, confirmed: bool) -> SheetFlow {
        let Some(draft) = &self.draft else {
            return SheetFlow::Stay;
        };
        match draft.value() {
            Ok(profile) => {
                let name = j::text(&profile, "name");
                let create = draft.original.as_deref() != Some(name);
                if !create && self.data["active"] == name && !confirmed {
                    return self.confirm(ops, "replace", name);
                }
                self.send(
                    ops,
                    "save",
                    json!({"profile":profile,"createOnly":create,"replaceActive":confirmed}),
                );
            }
            Err(error) => self.error = Some(error),
        }
        SheetFlow::Stay
    }
}

impl Sheet for Profiles {
    fn title(&self) -> String {
        match self.page {
            Page::List | Page::Details(_) => tr("desk.profiles"),
            Page::Import => label("import"),
            Page::Edit => label("edit"),
            Page::Tools => label("load"),
            Page::Limits => label("limits"),
            Page::Role => label("role"),
            Page::Effort => tr("teams.effortTitle"),
        }
    }

    fn can_go_back(&self) -> bool {
        !self.pending && self.page != Page::List
    }
    fn max_width(&self) -> f64 {
        570.0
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
        } else if self.data.is_null() {
            body.action("list", "refresh-cw", &tr("teams.retry"));
        } else {
            match self.page {
                Page::List => {
                    body.note(
                        &format!(
                            "{} · {}\n{}",
                            self.host,
                            j::text(&self.data, "provider"),
                            self.target.cwd
                        ),
                        false,
                    );
                    body.note(&label("intro"), false);
                    if self.data["supported"] != true {
                        body.note(&label("unsupported"), true);
                    }
                    if let Some(name) = self.data["active"].as_str() {
                        body.note(&tr_args("ompProfiles.active", &[("name", name)]), false);
                        body.action("disable", "x", &label("disable"));
                    } else {
                        body.note(&label("inactive"), false);
                    }
                    body.divider();
                    for (i, p) in j::array(&self.data, "profiles").iter().enumerate() {
                        let icon = if p["name"] == self.data["active"] {
                            "check"
                        } else {
                            "chevron-right"
                        };
                        let name = j::text(p, "name");
                        let role = option("roles", j::text(p, "role"));
                        let title = if name == role {
                            role
                        } else {
                            format!("{name} · {role}")
                        };
                        body.action(&format!("entry:{i}"), icon, &title);
                    }
                    body.action("new", "plus", &label("new"));
                    body.action("import", "clipboard", &label("import"));
                    body.action("list", "refresh-cw", &label("reload"));
                    body.divider();
                    body.action("teams", "users", &tr("teams.title"));
                    body.action("routing", "waypoints", &tr("desk.routing"));
                    body.action("library", "book-open", &tr("desk.library"));
                    body.action("templates", "layers", &tr("desk.templates"));
                }
                Page::Details(index) => {
                    let p = &self.data["profiles"][index];
                    let role = j::text(p, "role");
                    body.note(
                        &format!("{} · {}", j::text(p, "name"), option("roles", role)),
                        false,
                    );
                    body.note(&option("brief", role), false);
                    let model = j::text(p, "model");
                    let model = if model.is_empty() {
                        tr("teams.defaultModel")
                    } else {
                        model.to_owned()
                    };
                    body.note(
                        &format!(
                            "{model} · {}\n{}",
                            option("effort", j::text(p, "effort")),
                            option("tools", j::text(p, "tools"))
                        ),
                        false,
                    );
                    let servers = if p["mcp"].is_array() {
                        label("mcpSelected")
                    } else {
                        label("mcpInherit")
                    };
                    let skills = label(if p["skills"] == true {
                        "skillsOn"
                    } else {
                        "skillsOff"
                    });
                    body.note(&format!("{servers} · {skills}"), false);
                    for key in ["mcp", "skillNames", "files"] {
                        let names = j::array(p, key);
                        if !names.is_empty() {
                            let heading = label(match key {
                                "mcp" => "mcpSelected",
                                "skillNames" => "skillsOn",
                                _ => "files",
                            });
                            let preview = names
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("\n");
                            body.note(&format!("{heading} · {}\n{preview}", names.len()), false);
                        }
                    }
                    if !j::array(p, "files").is_empty() {
                        body.note(&label("scope"), false);
                    }
                    for key in ["context", "requests", "budget", "concurrency"] {
                        if let Some(n) = p[key].as_u64().filter(|n| *n > 0) {
                            body.note(&format!("{}: {n}", label(key)), false);
                        }
                    }
                    let instructions = j::text(p, "instructions");
                    if !instructions.is_empty() {
                        body.note(instructions, false);
                    }
                    body.action("edit", "pencil", &label("edit"));
                    if p["name"] == self.data["active"] {
                        body.action("disable", "x", &label("disable"));
                    } else if self.data["supported"] == true {
                        body.action("activate", "check", &label("activate"));
                    } else {
                        body.note(&label("unsupported"), true);
                    }
                    body.action("export", "copy", &label("export"));
                    if p["name"] != self.data["active"] {
                        body.action("delete", "trash-2", &label("delete"));
                    }
                }
                Page::Import => {
                    body.field(scope, &mut self.transfer, &label("importHint"), true);
                    body.action("preview", "check", &label("preview"));
                }
                Page::Effort => {
                    if let Some(draft) = &self.draft {
                        self.efforts
                            .draw(&mut body, &draft.effort, &label("effort.default"));
                    }
                }
                page => {
                    if let Some(draft) = &mut self.draft {
                        draft.draw(&mut body, scope, page);
                    }
                }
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
        match id {
            "sheet:back" | "done" => {
                self.page = match self.page {
                    Page::Role | Page::Effort | Page::Limits | Page::Tools => Page::Edit,
                    _ => {
                        self.draft = None;
                        Page::List
                    }
                };
            }
            "list" => self.send(ops, "list", json!({})),
            "new" => {
                self.draft = Some(Draft::new(&Value::Null, false));
                self.page = Page::Edit;
            }
            "import" => {
                self.page = Page::Import;
                self.transfer.focus(cx);
            }
            "preview" => {
                let text = self.transfer.text();
                if text.len() > 64 * 1024 {
                    self.error = Some(tr("teams.sizeError"));
                } else if let Ok(profile) = serde_json::from_str::<Value>(&text) {
                    self.send(ops, "preview", json!({"profile":profile}));
                } else {
                    self.error = Some(label("invalid"));
                }
            }
            "disable" => return self.confirm(ops, id, j::text(&self.data, "active")),
            "save" => return self.save(ops, false),
            "effort" | "efforts" => {
                if !self.owns(ops, &self.data) {
                    self.error = Some(tr("work.unavailable"));
                } else if let Some(draft) = &self.draft {
                    self.page = Page::Effort;
                    if self.data["supported"] == true || self.data["omp"] == true {
                        self.pending = true;
                        EffortPicker::request(ops, &self.target);
                    } else {
                        self.efforts = EffortPicker::new(None, "", "", &draft.effort);
                    }
                }
            }
            "teams" | "routing" | "library" | "templates" => {
                let area = match id {
                    "teams" => "teams",
                    "routing" => "routing",
                    "library" => "library",
                    _ => "templates",
                };
                desk::launch(ops, self.target.clone(), area);
                return SheetFlow::Close;
            }
            _ => match self.page {
                Page::List => {
                    if let Some(index) = id
                        .strip_prefix("entry:")
                        .and_then(|s| s.parse::<usize>().ok())
                        && index < j::array(&self.data, "profiles").len()
                    {
                        self.page = Page::Details(index);
                    }
                }
                Page::Details(index) => {
                    let profile = &self.data["profiles"][index];
                    match id {
                        "edit" => {
                            self.draft = Some(Draft::new(profile, true));
                            self.page = Page::Edit;
                        }
                        "activate" | "delete" | "export" => {
                            return self.confirm(ops, id, j::text(profile, "name"));
                        }
                        _ => {}
                    }
                }
                _ => {
                    if let Some(draft) = &mut self.draft {
                        match id {
                            "role" => self.page = Page::Role,
                            "tools" => self.page = Page::Tools,
                            "limits" => self.page = Page::Limits,
                            "skills" => draft.skills = !draft.skills,
                            "mcp" => draft.inherit_mcp = !draft.inherit_mcp,
                            mode if LOADS.contains(&mode) => draft.tools = mode.into(),
                            _ if self.page == Page::Role => {
                                if let Some(choice) = id
                                    .strip_prefix("pick:")
                                    .and_then(|s| s.parse::<usize>().ok())
                                    .and_then(|i| ROLES.get(i))
                                {
                                    draft.role = (*choice).into();
                                    self.page = Page::Edit;
                                }
                            }
                            _ if self.page == Page::Effort => {
                                if let Some(choice) = self.efforts.pick(id) {
                                    choice.clone_into(&mut draft.effort);
                                    self.page = Page::Edit;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            },
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        let mut handle = |field: &mut Field| {
            field.handle_event(cx, event, scope);
        };
        if self.page == Page::Import {
            handle(&mut self.transfer);
        }
        if let Some(d) = &mut self.draft {
            match self.page {
                Page::Edit => {
                    handle(&mut d.name);
                    handle(&mut d.model);
                    handle(&mut d.instructions);
                }
                Page::Tools => {
                    if !d.inherit_mcp {
                        handle(&mut d.mcp);
                    }
                    if d.skills {
                        handle(&mut d.skill_names);
                    }
                }
                Page::Limits => {
                    handle(&mut d.context);
                    handle(&mut d.requests);
                    handle(&mut d.budget);
                    handle(&mut d.concurrency);
                    handle(&mut d.files);
                }
                _ => {}
            }
        }
        SheetFlow::Stay
    }

    fn on_deliver(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if value != &Value::Bool(true) || self.pending {
            return SheetFlow::Stay;
        }
        match (tag, self.page) {
            ("replace", Page::Edit) => return self.save(ops, true),
            ("disable", _) => self.send(ops, tag, json!({})),
            ("activate" | "delete", Page::Details(i)) => {
                self.send(ops, tag, json!({"name":self.data["profiles"][i]["name"]}))
            }
            ("export", Page::Details(i)) => {
                match serde_json::to_string_pretty(&self.data["profiles"][i]) {
                    Ok(text) => {
                        cx.copy_to_clipboard(&text);
                        self.note = Some(label("copied"));
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            _ => {}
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
            if !self.owns(ops, &self.data) {
                self.error = Some(tr("work.unavailable"));
                self.page = Page::Edit;
            } else if let Some(draft) = &self.draft {
                self.efforts = EffortPicker::new(
                    result.as_ref().ok(),
                    j::text(&self.data, "provider"),
                    &draft.model.text(),
                    &draft.effort,
                );
            }
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(error),
            Ok(_) if tag != "list" && !self.owns(ops, &self.data) => {
                self.error = Some(tr("work.unavailable"));
            }
            Ok(data) if tag == "preview" => {
                self.draft = Some(Draft::new(&data["profile"], false));
                self.page = Page::Edit;
                self.note = Some(label("previewHint"));
            }
            Ok(data)
                if !self.owns(ops, data)
                    || (tag != "list" && data["projectId"] != self.data["projectId"]) =>
            {
                self.error = Some(tr("work.unavailable"));
            }
            Ok(data) => {
                self.data = data.clone();
                self.page = Page::List;
                self.draft = None;
                if tag != "list" {
                    self.note = Some(label("saved"));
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
    fn effort_picker_scopes_catalog_to_provider_and_model_but_keeps_saved_choices() {
        let snapshot = json!({"compactSnapshot":{
            "entries":[
                {"provider":"omp","status":"ready","models":[{"id":"router/vendor/a:free","thinkingSet":1}]},
                {"provider":"work","status":"ready","models":[
                    {"id":"router/vendor/a:free","thinkingSet":0},
                    {"id":"router/vendor/b","thinkingSet":1}
                ]}
            ],
            "thinkingSets":[
                {"options":[{"id":"adaptive-v2"},{"id":"--bad"}]},
                {"options":[{"id":"deep_plus"}]}
            ]
        }});
        let selected = EffortPicker::new(Some(&snapshot), "work", "router/vendor/a:free", "legacy");
        assert_eq!(selected.ids, ["", "adaptive-v2", "legacy"]);
        assert_eq!(selected.pick("effort:1"), Some("adaptive-v2"));
        assert_eq!(selected.pick("effort:0"), Some(""));
        let unbound = EffortPicker::new(Some(&snapshot), "work", "@plan", "adaptive-v2");
        assert!(unbound.ids.iter().any(|id| id == "deep_plus"));
        assert_eq!(
            unbound.ids.iter().filter(|id| *id == "adaptive-v2").count(),
            1
        );
        let offline = EffortPicker::new(None, "work", "", "legacy");
        assert!(offline.unavailable);
        assert_eq!(offline.ids, ["", "legacy"]);
    }

    #[test]
    fn import_preserves_explicit_empty_mcp_and_never_targets_an_existing_profile() {
        let p = json!({"name":"Review","role":"review","mcp":[],"skills":false,"files":["src/main.rs"],"requests":40});
        let draft = Draft::new(&p, false);
        let saved = draft.value().unwrap();
        assert!(draft.original.is_none());
        assert_eq!(saved["mcp"], json!([]));
        assert_eq!(saved["skills"], false);
        assert_eq!(saved["files"], p["files"]);
        assert_eq!(saved["requests"], 40);
        let inherited = Draft::new(&json!({"name":"Default","role":"custom"}), true)
            .value()
            .unwrap();
        assert!(inherited.get("mcp").is_none());
    }
}
