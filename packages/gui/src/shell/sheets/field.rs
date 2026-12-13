//! Compact project commands. A notification is only a navigation hint; it never
//! carries authority to stop work, import text, or visit a URL.
mod continuation;

use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body,
};
use crate::common::{
    PanelTarget, UiContext, UiEffect, json as j,
    paint::rect,
    tr,
    widgets::{STATUS_BUCKET_ORDER, agent_live_status_bucket},
};
use crate::features::composer;
use crate::shell::{PaseoShell, activity, hosts, sidebar, ui::Ui};
use makepad_widgets::*;
use paseo_gui_core::{CoreError, CoreState};
use paseo_protocol::helpers::service_preview_url;
use serde_json::{Value, json};
use std::{cmp::Reverse, collections::HashSet, sync::Arc};

fn label(key: &str) -> String {
    tr(&format!("field.{key}"))
}
fn unavailable() -> String {
    tr("work.unavailable")
}

fn display(value: &str) -> String {
    value
        .chars()
        .take(256)
        .flat_map(char::escape_debug)
        .collect()
}

fn name(agent: &Value) -> String {
    let name = j::text(agent, "title").trim();
    if name.is_empty() {
        tr("sessionNavigation.untitled")
    } else {
        display(name)
    }
}

fn active_turn(agent: &Value) -> Option<&str> {
    agent["activeTurn"]["turnId"]
        .as_str()
        .filter(|id| !id.is_empty())
}

fn supported(host: hosts::Host<'_>) -> bool {
    host.supports("agentStudio") && host.supports("agentDesk")
}

/// Mobile OS taps use the shell's existing deduplicated route queue. `None`
/// keeps legacy navigation on older hosts; `Some(false)` waits for live rows.
pub(crate) fn notification(
    shell: &mut PaseoShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    server: &str,
    id: &str,
) -> Option<bool> {
    if server.is_empty()
        || id.is_empty()
        || server.len() > 256
        || id.len() > 256
        || server.chars().chain(id.chars()).any(char::is_control)
    {
        return Some(true);
    }
    let Some(host) = activity::exact_host(&ui.state, server) else {
        // Do not treat a connection alias as a notification's server identity.
        return Some(hosts::host(&ui.state, server).is_some());
    };
    if !host.connected() {
        return Some(false);
    }
    if !supported(host) {
        return None;
    }
    if host.loading()
        || !j::array(host.0, "loadingLists").is_empty()
        || (host.1.is_none() && host.list_errors().is_empty())
    {
        return Some(false);
    }
    if let Some(target) = inbox::session(&ui.state, server, id)
        && host.0["live"] == true
    {
        if target.workspace_id.is_empty() {
            // Standalone sessions have no project commands; retain chat navigation.
            return None;
        }
        desk::open(shell, cx, ui, target, "field");
    } else {
        ui.toast(unavailable(), true);
    }
    Some(true)
}

struct Binding {
    target: PanelTarget,
    generation: u64,
    project: String,
    root: String,
    provider: String,
    created: String,
    title: String,
    status: String,
    host: String,
    turn: Option<String>,
}

impl Binding {
    fn new(state: &CoreState, target: &PanelTarget) -> Option<Self> {
        let (host, agent) = inbox::session_owner(state, target)?;
        let workspace = host.workspace(&target.workspace_id)?;
        let root = workspace["workspaceDirectory"].as_str()?;
        if !supported(host)
            || host.0["live"] != true
            || target.cwd.is_empty()
            || root.is_empty()
            || !workspace["archivingAt"].is_null()
        {
            return None;
        }
        Some(Self {
            target: target.clone(),
            generation: host.0["connectionGeneration"].as_u64()?,
            project: desk::project(host, target)?.to_owned(),
            root: root.to_owned(),
            provider: agent["provider"].as_str()?.to_owned(),
            created: agent["createdAt"].as_str()?.to_owned(),
            title: name(agent),
            status: display(&sidebar::agent_status_label(
                agent,
                agent_live_status_bucket(agent),
            )),
            host: display(&host.display_label()),
            turn: active_turn(agent)
                .filter(|_| host.supports("turnScopedStop"))
                .map(str::to_owned),
        })
    }

    fn live<'a>(&self, state: &'a CoreState) -> Option<(hosts::Host<'a>, &'a Value)> {
        let (host, agent) = inbox::session_owner(state, &self.target)?;
        let workspace = host.workspace(&self.target.workspace_id)?;
        (supported(host)
            && host.0["live"] == true
            && host.0["connectionGeneration"] == self.generation
            && desk::project(host, &self.target) == Some(self.project.as_str())
            && workspace["archivingAt"].is_null()
            && workspace["workspaceDirectory"] == self.root
            && agent["provider"] == self.provider
            && agent["createdAt"] == self.created)
            .then_some((host, agent))
    }

    fn matches(&self, source: &Value) -> bool {
        source["agentId"].as_str() == self.target.id.as_deref()
            && source["workspaceId"] == self.target.workspace_id
            && source["cwd"] == self.target.cwd
            && source["provider"] == self.provider
            && source["createdAt"] == self.created
    }

    fn summary(&self) -> String {
        format!(
            "{} · {} · {}\n{} · {}",
            self.title,
            display(&self.provider),
            self.status,
            self.host,
            display(&self.target.cwd)
        )
    }

    fn confirm(&self, ops: &SheetOps, tag: &str, info: &str, destructive: bool) -> SheetFlow {
        let title = label(tag);
        let message = format!(
            "{}\n{}\n\n{}",
            self.summary(),
            display(self.target.id.as_deref().unwrap_or_default()),
            info
        );
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &title,
            &message,
            &title,
            destructive,
            tag,
        )))
    }

    fn current_turn(&self, state: &CoreState) -> bool {
        let Some((host, agent)) = self.live(state) else {
            return false;
        };
        self.turn.is_some()
            && host.supports("turnScopedStop")
            && self.turn.as_deref() == active_turn(agent)
    }

    fn can_stop(&self, state: &CoreState) -> bool {
        self.current_turn(state)
            && !composer::service::with(|svc| {
                svc.is_sending(&continuation::draft_key(&self.target))
            })
    }
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(session) = Binding::new(&ui.state, &target) else {
        ui.toast(unavailable(), true);
        return;
    };
    let mut sheet = Commands {
        session,
        page: Page::Home,
        ready: false,
        pending: None,
        error: None,
        note: None,
        transfer: Value::Null,
        contents: Value::Null,
        editor: None,
        services: Vec::new(),
        selected: None,
        rows: Vec::new(),
        offset: 0,
    };
    let mut ops = SheetOps::new(ui);
    sheet.send(&mut ops, "list", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(PartialEq, Copy, Clone)]
enum Page {
    Home,
    Sessions,
    Publish,
    Files,
    Receive,
    Services,
}

// Share the directory rows. Only the visible page formats titles and subtitles.
struct SessionRow {
    row: Arc<Value>,
    rank: usize,
    updated: i64,
}

impl SessionRow {
    fn agent(&self) -> &Value {
        j::agent_of(&self.row)
    }
    fn identity(&self) -> Value {
        let a = self.agent();
        json!({"agentId":a["id"],"workspaceId":a["workspaceId"],"cwd":a["cwd"],"createdAt":a["createdAt"],"provider":a["provider"]})
    }
}

fn sessions(host: hosts::Host<'_>, project: &str) -> Vec<SessionRow> {
    let workspaces: HashSet<_> = host
        .workspaces()
        .iter()
        .filter(|w| {
            w["projectId"] == project && w["archivedAt"].is_null() && w["archivingAt"].is_null()
        })
        .filter_map(|w| w["id"].as_str())
        .collect();
    let Some(directory) = host.1 else {
        return Vec::new();
    };
    let mut rows: Vec<_> = directory
        .agents
        .iter()
        .filter_map(|row| {
            let a = j::agent_of(row);
            if hosts::is_archived(a)
                || a["internal"] == true
                || j::text(a, "id").is_empty()
                || !workspaces.contains(j::text(a, "workspaceId"))
            {
                return None;
            }
            let bucket = agent_live_status_bucket(a);
            let rank = STATUS_BUCKET_ORDER.iter().position(|&b| b == bucket)?;
            Some(SessionRow {
                row: Arc::clone(row),
                rank,
                updated: sidebar::time_ms(a, "updatedAt"),
            })
        })
        .collect();
    rows.sort_unstable_by_key(|r| (r.rank, Reverse(r.updated)));
    rows
}

struct Commands {
    session: Binding,
    page: Page,
    ready: bool,
    pending: Option<&'static str>,
    error: Option<String>,
    note: Option<String>,
    transfer: Value,
    contents: Value,
    editor: Option<continuation::Editor>,
    services: Vec<Value>,
    selected: Option<usize>,
    rows: Vec<SessionRow>,
    offset: usize,
}

const PAGE: usize = 16;

impl Commands {
    fn send(&mut self, ops: &mut SheetOps, tag: &'static str, mut input: Value) {
        let session = &self.session;
        input["action"] = json!(tag);
        input["projectId"] = json!(session.project);
        input["root"] = json!(session.root);
        input["provider"] = json!(session.provider);
        input["createdAt"] = json!(session.created);
        if matches!(tag, "inspect" | "consume" | "clear") {
            input["id"] = self.transfer["id"].clone();
        }
        if session.live(&ops.state).is_some()
            && desk::request(ops, &session.target, "field", input, tag)
        {
            self.pending = Some(tag);
        } else {
            self.error = Some(unavailable());
        }
    }

    fn resolve(&self, state: &CoreState, source: &Value) -> Option<Binding> {
        let target = inbox::session(
            state,
            &self.session.target.server_id,
            source["agentId"].as_str()?,
        )?;
        let next = Binding::new(state, &target)?;
        (next.project == self.session.project
            && next.generation == self.session.generation
            && next.matches(source))
        .then_some(next)
    }

    fn stop(&mut self, ops: &mut SheetOps) {
        if !self.session.can_stop(&ops.state) {
            self.error = Some(label("turnChanged"));
            return;
        }
        // Use the composer barrier as well as the daemon turn fence. Do not let
        // an in-flight local send introduce a different expectedMessageId.
        let target = self.session.target.clone();
        let turn = self.session.turn.clone();
        ops.run(move |_, _, ui| {
            if let Some((_, agent)) = inbox::session_owner(&ui.state, &target)
                && let Some(id) = target.id.as_deref()
                && active_turn(agent) == turn.as_deref()
            {
                composer::request_stop(ui, &target.server_id, id, agent);
            }
        });
        self.note = Some(label("requested"));
    }

    fn home(&self, b: &mut Body) {
        if self.ready {
            b.note(&self.session.summary(), false);
            b.y += desk::pair(
                b.ui,
                b.cx,
                rect(b.x, b.y, b.w, 0.0),
                b.interactive,
                [
                    ("open", "arrow-right", &label("open")),
                    ("review", "circle-check", &tr("work.review")),
                ],
            );
            if self.session.turn.is_some() {
                b.action("stop", "square", &label("stop"));
            }
            b.action("sessions", "layers", &label("sessions"));
            b.divider();
            if self.transfer.is_object() {
                b.action("inspect", "arrow-right", &label("receive"));
                b.action("clear", "trash-2", &label("clear"));
            } else {
                b.action("publishForm", "arrow-right", &label("share"));
            }
            b.action("services", "external-link", &label("services"));
        }
        b.action("refresh", "refresh-cw", &label("refresh"));
    }

    fn draw_page(&mut self, b: &mut Body, scope: &mut Scope) {
        match self.page {
            Page::Home => self.home(b),
            Page::Sessions => {
                let metrics = desk::ListRows::new(b.ui, b.cx);
                for row in self.rows.iter().skip(self.offset).take(PAGE) {
                    let agent = row.agent();
                    let id = format!("session:{}", j::text(agent, "id"));
                    let detail = format!(
                        "{} · {} · {}",
                        display(&sidebar::agent_status_label(
                            agent,
                            STATUS_BUCKET_ORDER[row.rank]
                        )),
                        display(j::text(agent, "provider")),
                        display(j::text(agent, "cwd"))
                    );
                    metrics.draw(
                        b.ui,
                        b.cx,
                        rect(b.x, b.y, b.w, metrics.height),
                        b.interactive.then_some(id.as_str()),
                        Some("chevron-right"),
                        &name(agent),
                        &detail,
                    );
                    b.y += metrics.height;
                }
                if self.offset > 0 {
                    b.action("prev", "arrow-left", &label("prev"));
                }
                if self.offset + PAGE < self.rows.len() {
                    b.action("next", "arrow-right", &label("next"));
                }
            }
            Page::Publish | Page::Files => {
                let Some(editor) = &mut self.editor else {
                    return;
                };
                if self.page == Page::Files {
                    let files = editor.files.as_deref().unwrap_or_default();
                    if files.is_empty() {
                        b.note(&label("noFiles"), false);
                    }
                    for (i, file) in files.iter().enumerate() {
                        b.action(
                            &format!("file:{i}"),
                            "file-text",
                            &continuation::position(file),
                        );
                    }
                    return;
                }
                b.note(&self.session.summary(), false);
                b.note(&label("shareHint"), false);
                if let Some(text) = &editor.draft {
                    b.note(text, false);
                    b.action("draft", "x", &label("exclude"));
                } else {
                    b.action("draft", "plus", &label("include"));
                }
                b.action("files", "folder-open", &label("files"));
                b.field(scope, &mut editor.path, &label("path"), false);
                b.field(scope, &mut editor.cursor, &label("cursor"), false);
                b.action("publish", "arrow-right", &label("publish"));
            }
            Page::Receive => {
                b.note(&self.session.summary(), false);
                b.note(&label("incoming"), false);
                if let Some(text) = self.contents["draft"].as_str() {
                    b.note(text, false);
                }
                if self.contents["file"].is_object() {
                    b.note(&continuation::position(&self.contents["file"]), false);
                }
                b.action("consume", "arrow-right", &label("consume"));
                b.action("open", "arrow-right", &label("open"));
            }
            Page::Services => {
                b.note(&self.session.summary(), false);
                b.note(&label("previewHint"), false);
                if self.services.is_empty() {
                    b.note(&label("noServices"), false);
                }
                for (i, service) in self.services.iter().enumerate() {
                    b.action(
                        &format!("service:{i}"),
                        "external-link",
                        &display(j::text(service, "name")),
                    );
                    b.note(j::text(service, "url"), false);
                }
                b.action("services", "refresh-cw", &label("refresh"));
            }
        }
    }

    fn receive(&self, cx: &mut Cx, ops: &mut SheetOps) -> bool {
        if let Some(text) = self.contents["draft"].as_str()
            && (!continuation::can_restore(&self.session.target)
                || !composer::append_shared_content(
                    cx,
                    &self.session.target,
                    text,
                    Vec::new(),
                    Vec::new(),
                ))
        {
            return false;
        }
        inbox::navigate(ops, self.session.target.clone(), false);
        let file = &self.contents["file"];
        if file.is_object() {
            inbox::navigate(ops, continuation::file_target(&self.session, file), false);
        }
        true
    }
}

impl Sheet for Commands {
    fn title(&self) -> String {
        match self.page {
            Page::Home => tr("desk.field"),
            Page::Publish => label("share"),
            Page::Receive => label("receive"),
            Page::Files => label("files"),
            Page::Sessions => label("sessions"),
            Page::Services => label("services"),
        }
    }

    fn can_go_back(&self) -> bool {
        self.pending.is_none() && self.page != Page::Home
    }

    fn sync(&mut self, shell: &PaseoShell, _: &CoreState) {
        if self.page == Page::Files
            && let Some(editor) = &mut self.editor
            && editor.files.is_none()
        {
            editor.open_files(shell, &self.session);
        }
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
            ui,
            cx,
            x,
            y,
            w,
            interactive,
        };
        if let Some(error) = &self.error {
            b.note(error, true);
        }
        if let Some(note) = &self.note {
            b.note(note, false);
        }
        if self.pending.is_some() {
            b.note(&tr("work.loading"), false);
        } else {
            self.draw_page(&mut b, scope);
        }
        b.y - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        self.error = None;
        self.note = None;
        if id == "sheet:back" {
            if self.page == Page::Files {
                self.page = Page::Publish;
            } else {
                self.page = Page::Home;
                self.editor = None;
                self.contents = Value::Null;
                self.rows.clear();
                self.services.clear();
            }
            return SheetFlow::Stay;
        }
        let Some((host, _)) = self.session.live(&ops.state) else {
            self.error = Some(unavailable());
            return SheetFlow::Stay;
        };
        if id == "refresh" {
            self.ready = false;
            self.send(ops, "list", json!({}));
            return SheetFlow::Stay;
        }
        if !self.ready {
            return SheetFlow::Stay;
        }
        match (self.page, id) {
            (Page::Home | Page::Receive, "open") => {
                inbox::navigate(ops, self.session.target.clone(), false)
            }
            (Page::Home, "review") => desk::launch(ops, self.session.target.clone(), "review"),
            (Page::Home, "stop") => {
                if self.session.can_stop(&ops.state) {
                    let turn = display(self.session.turn.as_deref().unwrap_or_default());
                    return self.session.confirm(
                        ops,
                        "stop",
                        &format!("{}\n{turn}", label("stopHint")),
                        true,
                    );
                }
                self.error = Some(label("turnChanged"));
            }
            (Page::Home, "sessions") => {
                self.offset = 0;
                self.rows = sessions(host, &self.session.project);
                self.page = Page::Sessions;
            }
            (Page::Sessions, "prev") => self.offset = self.offset.saturating_sub(PAGE),
            (Page::Sessions, "next") if self.offset + PAGE < self.rows.len() => self.offset += PAGE,
            (Page::Sessions, _) => {
                if let Some(next) = id
                    .strip_prefix("session:")
                    .and_then(|key| self.rows.iter().find(|r| r.agent()["id"] == key))
                    .and_then(|row| self.resolve(&ops.state, &row.identity()))
                {
                    desk::launch(ops, next.target, "field");
                } else {
                    self.error = Some(unavailable());
                }
            }
            (Page::Home, "publishForm") => {
                self.editor = Some(continuation::Editor::new());
                self.page = Page::Publish;
            }
            (Page::Publish, "draft") => {
                if let Some(editor) = &mut self.editor
                    && editor.draft.take().is_none()
                {
                    match continuation::capture(&self.session.target) {
                        Ok(text) => editor.draft = Some(text),
                        Err(message) => self.error = Some(message),
                    }
                }
            }
            (Page::Publish, "files") => {
                if let Some(editor) = &mut self.editor {
                    editor.files = None;
                }
                self.page = Page::Files;
            }
            (Page::Files, _) => {
                if let Some(index) = id.strip_prefix("file:").and_then(|s| s.parse().ok())
                    && let Some(editor) = &mut self.editor
                {
                    editor.select(cx, index);
                    self.page = Page::Publish;
                }
            }
            (Page::Publish, "publish") => {
                if let Some(editor) = &self.editor {
                    match editor.contents() {
                        Err(message) => self.error = Some(message),
                        Ok(contents) => {
                            let mut info = label("shareHint");
                            if let Some(draft) = contents["draft"].as_str() {
                                info.push_str("\n\n");
                                info.push_str(draft);
                            }
                            if contents["file"].is_object() {
                                info.push_str("\n\n");
                                info.push_str(&continuation::position(&contents["file"]));
                            }
                            self.contents = contents;
                            return self.session.confirm(ops, "publish", &info, false);
                        }
                    }
                }
            }
            (Page::Home, "inspect") => {
                if let Some(session) = self.resolve(&ops.state, &self.transfer["session"]) {
                    self.session = session;
                    self.ready = false;
                    self.send(ops, "inspect", json!({}));
                } else {
                    self.error = Some(unavailable());
                }
            }
            (Page::Home, "clear") => {
                return self.session.confirm(
                    ops,
                    "clear",
                    &format!(
                        "{}\n{}",
                        label("clearHint"),
                        display(j::text(&self.transfer["session"], "agentId"))
                    ),
                    true,
                );
            }
            (Page::Receive, "consume") => {
                if self.contents["draft"].is_string()
                    && !continuation::can_restore(&self.session.target)
                {
                    self.error = Some(label("occupied"));
                } else {
                    return self
                        .session
                        .confirm(ops, "consume", &label("incoming"), false);
                }
            }
            (Page::Home | Page::Services, "services") => self.send(ops, "services", json!({})),
            (Page::Services, _) => {
                if let Some(i) = id
                    .strip_prefix("service:")
                    .and_then(|s| s.parse::<usize>().ok())
                    && let Some(service) = self.services.get(i)
                {
                    self.selected = Some(i);
                    return self.session.confirm(
                        ops,
                        "openService",
                        &format!(
                            "{}\n{}\n{}",
                            label("previewHint"),
                            display(j::text(service, "name")),
                            j::text(service, "url")
                        ),
                        false,
                    );
                }
            }
            _ => {}
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_none()
            && self.page == Page::Publish
            && let Some(editor) = &mut self.editor
        {
            editor.path.handle_event(cx, event, scope);
            editor.cursor.handle_event(cx, event, scope);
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
        if value != &Value::Bool(true) || self.pending.is_some() || !self.ready {
            return SheetFlow::Stay;
        }
        match (self.page, tag) {
            (Page::Home, "stop") => self.stop(ops),
            (Page::Home, "clear") => self.send(ops, "clear", json!({})),
            (Page::Publish, "publish") => {
                if let Some(text) = self.contents["draft"].as_str()
                    && continuation::capture(&self.session.target).as_deref() != Ok(text)
                {
                    self.error = Some(label("draftChanged"));
                } else {
                    self.send(ops, "publish", json!({"contents":self.contents}));
                }
            }
            (Page::Receive, "consume") => {
                if self.contents["draft"].is_string()
                    && !continuation::can_restore(&self.session.target)
                {
                    self.error = Some(label("occupied"));
                } else {
                    self.send(ops, "consume", json!({}));
                }
            }
            (Page::Services, "openService") => {
                if let Some(service) = self.selected.and_then(|i| self.services.get(i)) {
                    self.send(ops, "openService", json!({"service":service}));
                }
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
        if self.pending != Some(tag) {
            return SheetFlow::Stay;
        }
        self.pending = None;
        let data = match desk::result(ops, &self.session.target, result) {
            Ok(data)
                if self.session.live(&ops.state).is_some()
                    && data["projectId"] == self.session.project =>
            {
                data
            }
            Ok(_) => {
                self.error = Some(unavailable());
                return SheetFlow::Stay;
            }
            Err(error) => {
                self.error = Some(match error.as_str() {
                    "Continuation changed or expired" => label("expired"),
                    "Unsafe continuation content" => label("unsafe"),
                    "Continuation file is unavailable" => label("invalidFile"),
                    "Service preview no longer available" => label("serviceChanged"),
                    "Too many active continuations" => label("full"),
                    _ => display(&error),
                });
                return SheetFlow::Stay;
            }
        };
        match tag {
            "list" | "publish" | "clear" => {
                self.ready = true;
                self.transfer = data["transfer"].clone();
                self.page = Page::Home;
                self.contents = Value::Null;
                self.editor = None;
                if tag != "list" {
                    self.note = Some(label(if tag == "clear" {
                        "cleared"
                    } else {
                        "published"
                    }));
                }
                if let Some(current) = Binding::new(&ops.state, &self.session.target) {
                    self.session = current;
                }
            }
            "inspect" | "consume"
                if data["id"] == self.transfer["id"]
                    && self.session.matches(&self.transfer["session"])
                    && continuation::valid(&data["contents"]) =>
            {
                if tag == "inspect" {
                    self.contents = data["contents"].clone();
                    self.page = Page::Receive;
                    self.ready = true;
                } else if self.contents == data["contents"] {
                    self.transfer = Value::Null;
                    if !self.receive(cx, ops) {
                        self.error = Some(label("lateConflict"));
                        self.page = Page::Home;
                        self.contents = Value::Null;
                    }
                } else {
                    self.error = Some(label("expired"));
                }
            }
            "services" => {
                self.page = Page::Services;
                self.selected = None;
                self.services = j::array(data, "services")
                    .iter()
                    .take(64)
                    .filter(|service| service_preview_url(j::text(service, "url")).is_some())
                    .cloned()
                    .collect();
            }
            "openService" => {
                if let Some(selected) = self.selected.take().and_then(|i| self.services.get(i))
                    && data["service"] == *selected
                    && let Some(url) = service_preview_url(j::text(selected, "url"))
                {
                    ops.effect(UiEffect::OpenExternal { url: url.into() });
                } else {
                    self.error = Some(label("serviceChanged"));
                }
            }
            _ => self.error = Some(unavailable()),
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(generation: u64, created: &str, turn: &str) -> CoreState {
        let mut state = CoreState::new(
            json!({"hosts":[{"serverId":"server","status":"connected","live":true,"directoryKey":1,"connectionGeneration":generation,"serverInfo":{"features":{"agentDesk":true,"agentStudio":true,"turnScopedStop":true}}}]}),
        );
        let directory=Arc::new(paseo_gui_core::DirectorySnapshot {
            workspaces: Arc::new(vec![Arc::new(json!({"id":"w","projectId":"p","workspaceDirectory":"/repo"})),Arc::new(json!({"id":"w2","projectId":"other"}))]),
            agents: vec![json!({"id":"a","workspaceId":"w","cwd":"/repo","createdAt":created,"provider":"omp","activeTurn":{"turnId":turn}}),json!({"id":"b","workspaceId":"w2"}),json!({"id":"c","workspaceId":"w","archivedAt":"old"}),json!({"id":"d","workspaceId":"w","internal":true})].into_iter().map(Arc::new).collect(),
            ..Default::default()
        });
        state.directories = Arc::new([(1, directory)].into());
        state
    }

    #[test]
    fn field_stop_cannot_follow_a_reconnect_reused_session_or_new_turn() {
        let first = state(1, "before", "turn1");
        let session =
            Binding::new(&first, &PanelTarget::agent("server", "w", "/repo", "a", "")).unwrap();
        assert!(session.current_turn(&first));
        assert!(!session.current_turn(&state(2, "before", "turn1")));
        assert!(!session.current_turn(&state(1, "after", "turn1")));
        assert!(!session.current_turn(&state(1, "before", "turn2")));
        assert!(active_turn(&json!({"lastTurnId":"turn1"})).is_none());
    }

    #[test]
    fn field_session_choices_exclude_other_projects_archives_and_internal_agents() {
        let state = state(1, "created", "turn");
        let rows = sessions(inbox::live_host(&state, "server").unwrap(), "p");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent()["id"], "a");
    }
}
