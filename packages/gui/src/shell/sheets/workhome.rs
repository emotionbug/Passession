//! Project dashboard with owner preferences. Pins and suggestions are links to
//! the existing tools, never requests to act on the user's behalf.
mod editor;
mod preferences;

use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox,
    overview::{self, Dashboard, Row},
    workflows::Body,
};
use crate::common::{
    PanelTarget, UiContext, json as j, paint::rect, tr, tr_args, widgets::StatusBucket,
};
use crate::shell::{PaseoShell, hosts, ui::Ui};
use editor::Page;
use makepad_widgets::{Cx, Cx2d, Event, Scope};
use paseo_gui_core::{CoreError, CoreState};
use preferences::Preferences;
use serde_json::{Value, json};

const PAGE: usize = 16;
type Tool = (&'static str, &'static str);

fn label(key: &str) -> String {
    tr(&format!("workhome.{key}"))
}

fn pair(body: &mut Body, actions: [(&str, &str, &str); 2]) {
    body.y += desk::pair(
        body.ui,
        body.cx,
        rect(body.x, body.y, body.w, 0.0),
        body.interactive,
        actions,
    );
}

fn tool(tools: &[Tool], key: &str) -> Option<Tool> {
    tools
        .iter()
        .copied()
        .find(|&(area, _)| area == key && area != "workhome")
}

fn unavailable_pin(pin: &str) -> String {
    tr_args("workhome.unavailable", &[("tool", pin)])
}

struct Owner {
    target: PanelTarget,
    generation: u64,
    project: String,
    root: String,
    created: String,
}

impl Owner {
    fn new(state: &CoreState, target: PanelTarget) -> Option<Self> {
        let (host, agent) = inbox::session_owner(state, &target)?;
        let workspace = host.workspace(&target.workspace_id)?;
        let root = workspace["workspaceDirectory"]
            .as_str()
            .filter(|s| !s.is_empty())?;
        if !desk::tools(state, &target).any(|(key, _)| key == "workhome")
            || host.0["live"] != true
            || !workspace["archivingAt"].is_null()
        {
            return None;
        }
        Some(Self {
            generation: host.0["connectionGeneration"].as_u64()?,
            project: desk::project(host, &target)?.into(),
            root: root.into(),
            created: agent["createdAt"].as_str()?.into(),
            target,
        })
    }

    fn live<'a>(&self, state: &'a CoreState) -> Option<hosts::Host<'a>> {
        let (host, agent) = inbox::session_owner(state, &self.target)?;
        let workspace = host.workspace(&self.target.workspace_id)?;
        (host.0["live"] == true
            && host.0["connectionGeneration"] == self.generation
            && desk::project(host, &self.target) == Some(self.project.as_str())
            && workspace["workspaceDirectory"] == self.root
            && workspace["archivingAt"].is_null()
            && agent["createdAt"] == self.created
            && desk::tools(state, &self.target).any(|(id, _)| id == "workhome"))
        .then_some(host)
    }
}

struct WorkHome {
    owner: Owner,
    location: String,
    page: Page,
    revision: String,
    saved: Option<Preferences>,
    pending: Option<&'static str>,
    error: Option<String>,
    attached: bool,
    loading: bool,
    directory: Option<(u64, u64, &'static str)>,
    tools: Vec<Tool>,
    dashboard: Option<Dashboard>,
    limit: usize,
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = Owner::new(&ui.state, target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut home = WorkHome {
        location: desk::location(ui, &owner.target),
        owner,
        page: Page::Home,
        revision: String::new(),
        saved: None,
        pending: None,
        error: None,
        attached: true,
        loading: false,
        directory: None,
        tools: Vec::new(),
        dashboard: None,
        limit: PAGE,
    };
    let mut ops = SheetOps::new(ui);
    home.send(&mut ops, "load", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(home));
    apply_ops(shell, cx, ui, ops, Some(id));
}

// The dashboard is priority sorted. Surface one suggestion per distinct status
// rather than letting a burst of similar tasks crowd out the other actions.
fn suggestions(rows: &[Row]) -> impl Iterator<Item = (&Row, &'static str, &'static str)> {
    rows.iter()
        .enumerate()
        .filter_map(|(i, row)| {
            if i > 0 && rows[i - 1].bucket == row.bucket {
                return None;
            }
            let (key, area) = match row.bucket {
                StatusBucket::NeedsInput => ("respond", "chat"),
                StatusBucket::Failed if row.failed_job => ("jobs", "jobs"),
                StatusBucket::Failed => ("investigate", "chat"),
                StatusBucket::Attention => ("review", "review"),
                StatusBucket::Running => ("monitor", "chat"),
                StatusBucket::Done if i == 0 => ("recap", "briefing"),
                StatusBucket::Done => return None,
            };
            Some((row, key, area))
        })
        .take(3)
}

impl WorkHome {
    fn send(&mut self, ops: &mut SheetOps, action: &'static str, mut input: Value) {
        input["action"] = json!(action);
        input["projectId"] = json!(self.owner.project);
        input["root"] = json!(self.owner.root);
        input["createdAt"] = json!(self.owner.created);
        if action != "load" {
            input["revision"] = json!(self.revision);
        }
        if self.owner.live(&ops.state).is_some()
            && desk::request(ops, &self.owner.target, "workhome", input, action)
        {
            self.error = None;
            self.pending = Some(action);
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn save(&mut self, ops: &mut SheetOps, next: Preferences) {
        let mut input = json!({});
        input["preferences"] = next.value();
        self.send(ops, "save", input);
    }

    fn home(&self, body: &mut Body, saved: &Preferences) {
        body.note(&self.location, false);
        pair(
            body,
            [
                ("filters", "search", &label("filters")),
                ("customize", "sliders-horizontal", &label("customize")),
            ],
        );
        if let Some(active) = saved.current() {
            body.note(
                &format!("{} · {}", active.name, active.description()),
                false,
            );
        } else {
            body.note(&label("project"), false);
        }
        let Some(dashboard) = &self.dashboard else {
            body.note(&tr("work.loading"), false);
            return;
        };
        for section in &saved.layout.sections {
            body.divider();
            body.note(&label(section), false);
            match section.as_str() {
                "pins" => {
                    if saved.layout.pins.is_empty() {
                        body.note(&label("noPins"), false);
                    }
                    for key in &saved.layout.pins {
                        if let Some((area, icon)) = tool(&self.tools, key) {
                            body.action(&format!("tool:{area}"), icon, &desk::label(area));
                        } else {
                            body.note(&unavailable_pin(key), true);
                        }
                    }
                }
                "quick" => {
                    if dashboard.rows.is_empty() {
                        body.note(&label("noMatches"), false);
                    }
                    let list = desk::ListRows::new(body.ui, body.cx);
                    for (row, key, area) in suggestions(&dashboard.rows) {
                        let icon = if area == "jobs" {
                            "terminal"
                        } else if area == "chat" {
                            "message-square"
                        } else if let Some((_, icon)) = tool(&self.tools, area) {
                            icon
                        } else {
                            continue;
                        };
                        let hit = format!("{key}:{}", row.id);
                        list.draw(
                            body.ui,
                            body.cx,
                            rect(body.x, body.y, body.w, list.height),
                            body.interactive.then_some(hit.as_str()),
                            Some(icon),
                            &label(key),
                            &row.name,
                        );
                        body.y += list.height;
                    }
                }
                "summary" => body.note(&dashboard.counts, false),
                "usage" => body.note(&dashboard.usage, false),
                "sessions" => {
                    if dashboard.rows.is_empty() {
                        body.note(&label("noMatches"), false);
                    }
                    overview::draw_rows(body, &dashboard.rows, dashboard.more);
                }
                _ => unreachable!(),
            }
        }
        body.divider();
        body.action("reload", "refresh-cw", &label("reload"));
    }

    fn open_action(&self, ops: &mut SheetOps, key: &str, id: &str) -> Option<SheetFlow> {
        let (target, area) = if key == "tool" {
            let pins = &self.saved.as_ref()?.layout.pins;
            if !pins.iter().any(|p| p == id) {
                return None;
            }
            (self.owner.target.clone(), tool(&self.tools, id)?.0)
        } else {
            let dashboard = self.dashboard.as_ref()?;
            let (row, area) = if key == "row" {
                (dashboard.rows.iter().find(|r| r.id == id)?, "chat")
            } else {
                let (row, _, area) =
                    suggestions(&dashboard.rows).find(|(r, k, _)| *k == key && r.id == id)?;
                (row, area)
            };
            (
                row.target(
                    &ops.state,
                    &self.owner.target.server_id,
                    &self.owner.project,
                )?,
                area,
            )
        };
        if matches!(area, "chat" | "jobs") {
            inbox::navigate(ops, target, area == "jobs");
        } else if desk::tools(&ops.state, &target).any(|(a, _)| a == area) {
            desk::launch(ops, target, area);
        } else {
            return None;
        }
        Some(SheetFlow::Close)
    }

    fn confirm(&self, ops: &SheetOps, key: &str, message: &str) -> SheetFlow {
        let title = label(key);
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &title,
            &format!("{}\n\n{message}", self.location),
            &title,
            true,
            key,
        )))
    }
}

impl Sheet for WorkHome {
    fn title(&self) -> String {
        self.page.title()
    }
    fn max_width(&self) -> f64 {
        720.0
    }
    fn can_go_back(&self) -> bool {
        self.pending.is_none() && !matches!(self.page, Page::Home)
    }

    fn sync(&mut self, _: &PaseoShell, state: &CoreState) {
        let Some(host) = inbox::live_host(state, &self.owner.target.server_id) else {
            self.loading = false;
            self.attached = false;
            self.directory = None;
            return;
        };
        self.loading = host.loading() || !j::array(host.0, "loadingLists").is_empty();
        if host.0["connectionGeneration"] != self.owner.generation || host.0["live"] != true {
            self.attached = false;
            self.directory = None;
            return;
        }
        let revision = host.0["directoryKey"]
            .as_u64()
            .zip(host.1)
            .map(|(key, snapshot)| (key, snapshot.revision, crate::common::locale_tag()));
        if revision.is_some() && self.directory == revision {
            return;
        }
        self.directory = revision;
        self.attached = self.owner.live(state).is_some();
        if !self.attached {
            return;
        }
        self.tools.clear();
        self.tools
            .extend(desk::tools(state, &self.owner.target).filter(|(key, _)| *key != "workhome"));
        self.dashboard = self.saved.as_ref().map(|prefs| {
            prefs.dashboard(host, &self.owner.target, &self.owner.project, self.limit)
        });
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
        if self.loading {
            body.note(&tr("work.loading"), false);
        } else if !self.attached {
            body.note(&tr("work.unavailable"), true);
        } else if let Some(tag) = self.pending {
            body.note(
                &tr(if tag == "load" {
                    "work.loading"
                } else {
                    "teams.pending"
                }),
                false,
            );
        } else {
            if let Some(error) = &self.error {
                body.note(error, true);
                if !matches!(self.page, Page::Home) {
                    body.action("discard", "refresh-cw", &label("discard"));
                }
            }
            if let Some(saved) = &self.saved {
                if matches!(self.page, Page::Home) {
                    self.home(&mut body, saved);
                } else {
                    self.page.draw(&mut body, scope, saved, &self.tools);
                }
            } else {
                body.action("reload", "refresh-cw", &label("reload"));
                if !self.revision.is_empty() {
                    body.action("reset", "refresh-cw", &label("reset"));
                }
            }
        }
        body.y - y
    }

    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        if !self.attached || self.owner.live(&ops.state).is_none() {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        match id {
            "reset" => return self.confirm(ops, "reset", &label("resetHelp")),
            "discard" => return self.confirm(ops, "discard", &label("discardHelp")),
            "reload" => self.send(ops, "load", json!({})),
            "more" => {
                self.limit += PAGE;
                self.directory = None;
            }
            _ => {
                let Some(saved) = &self.saved else {
                    return SheetFlow::Stay;
                };
                if id == "delete"
                    && let Page::Edit(e) = &self.page
                    && let Some(i) = e.index
                {
                    return self.confirm(
                        ops,
                        "delete",
                        &tr_args("workhome.deleteHelp", &[("name", &saved.filters[i].name)]),
                    );
                }
                if matches!(self.page, Page::Home)
                    && id != "sheet:back"
                    && let Some((key, agent)) = id.split_once(':')
                {
                    if let Some(flow) = self.open_action(ops, key, agent) {
                        return flow;
                    }
                    ops.toast(tr("work.unavailable"), true);
                    return SheetFlow::Stay;
                }
                self.error = None;
                match self.page.click(id, saved, &self.tools) {
                    Ok(Some(next)) => self.save(ops, next),
                    Ok(None) => (),
                    Err(error) => self.error = Some(error),
                }
            }
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.attached
            && self.pending.is_none()
            && let Page::Edit(e) = &mut self.page
        {
            e.handle(cx, event, scope);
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
        if value != true || self.pending.is_some() {
            return SheetFlow::Stay;
        }
        match tag {
            "reset" => self.send(ops, "reset", json!({"confirmed":true})),
            "discard" => self.send(ops, "load", json!({})),
            "delete" => {
                if let Page::Edit(e) = &self.page
                    && let Some(i) = e.index
                    && let Some(mut next) = self.saved.clone()
                {
                    next.remove(i);
                    self.save(ops, next);
                }
            }
            _ => (),
        }
        SheetFlow::Stay
    }

    fn on_response(
        &mut self,
        _: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if self.pending != Some(tag) {
            return SheetFlow::Stay;
        }
        self.pending = None;
        let data = match desk::result(ops, &self.owner.target, result) {
            Ok(data)
                if self.owner.live(&ops.state).is_some()
                    && data["projectId"] == self.owner.project
                    && data["revision"].as_str().is_some_and(|rev| {
                        rev.len() == 64 && rev.bytes().all(|c| c.is_ascii_hexdigit())
                    }) =>
            {
                data
            }
            Ok(_) => {
                self.error = Some(tr("work.unavailable"));
                return SheetFlow::Stay;
            }
            Err(error) => {
                self.error = Some(match error.as_str() {
                    "Work home changed; reload before saving" => tr("desk.errors.conflict"),
                    "Invalid work home settings" => label("invalid"),
                    "Work home settings are too large" => label("tooLarge"),
                    _ => error,
                });
                return SheetFlow::Stay;
            }
        };
        let next = Preferences::parse(&data["preferences"]);
        if next.is_none() && !(tag == "load" && data.get("preferences") == Some(&Value::Null)) {
            self.error = Some(label("invalid"));
            return SheetFlow::Stay;
        }
        self.revision = j::text(data, "revision").into();
        self.saved = next;
        self.page = Page::Home;
        self.limit = PAGE;
        self.directory = None;
        if self.saved.is_none() {
            self.error = Some(label("damaged"));
        } else if tag != "load" {
            ops.toast(label("saved"), false);
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests;
