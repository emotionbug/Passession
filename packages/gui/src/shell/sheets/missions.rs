//! Project-wide mission board; each card retains its original execution directory.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk,
    hint, inbox, separator,
};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

mod planning;
use planning::{Plan, check_lines, control_target, drop_card, scope_text};

const LANES: [&str; 5] = ["backlog", "running", "review", "done", "blocked"];
const MODEL_PAGE: usize = 20;

pub(super) fn open(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    origin: desk::Origin,
) {
    let Some((host, project)) = inbox::session_owner(&ui.state, &target)
        .and_then(|(host, _)| desk::project(host, &target).map(|project| (host, project)))
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Missions {
        target,
        project: project.to_owned(),
        origin,
        resume_poll: false,
        host: host.display_label(),
        studio: host.supports("agentStudio"),
        control: host.supports("agentStudio") && host.supports("missionControl"),
        new_request: false,
        plan: Plan::new(),
        checks: Field::new("", &tr("missions.finalChecks")).multiline(),
        board: Value::Null,
        page: Page::Board,
        selected: None,
        draft: Draft::new(&Value::Null),
        goal: Field::new("", &tr("missions.goal")),
        limit: 1,
        provider: String::new(),
        models: Vec::new(),
        search: Field::new("", &tr("missions.search")),
        matched: Vec::new(),
        offset: 0,
        files: Value::Null,
        pending: false,
        error: None,
        poll: None,
        generation: 0,
        refresh: false,
    };
    let mut ops = SheetOps::new(ui);
    sheet.fetch(&mut ops, json!({"action":"get"}), "get");
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Board,
    Detail,
    Edit,
    Prerequisites,
    Providers,
    Models,
    Settings,
    Planning,
    Preview,
    Retired,
}

struct Draft {
    title: Field,
    brief: Field,
    scopes: Field,
    provider: String,
    model: String,
    depends: Vec<u64>,
}

impl Draft {
    fn new(spec: &Value) -> Self {
        Self {
            title: Field::new(j::text(spec, "title"), &tr("missions.title")),
            brief: Field::new(j::text(spec, "brief"), &tr("missions.brief")).multiline(),
            scopes: Field::new(&lines(spec, "scopes"), &tr("missions.scopes")).multiline(),
            provider: j::text(spec, "provider").to_owned(),
            model: j::text(spec, "model").to_owned(),
            depends: j::array(spec, "depends")
                .iter()
                .filter_map(Value::as_u64)
                .collect(),
        }
    }

    fn value(&self) -> Value {
        let scopes = self.scopes.text();
        let paths: Vec<_> = scopes
            .lines()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        json!({"title":self.title.text().trim(), "brief":self.brief.text().trim(),
            "scopes":paths, "provider":self.provider, "model":self.model, "depends":self.depends})
    }
}

struct Missions {
    target: PanelTarget,
    project: String,
    origin: desk::Origin,
    resume_poll: bool,
    host: String,
    studio: bool,
    control: bool,
    new_request: bool,
    plan: Plan,
    checks: Field,
    board: Value,
    page: Page,
    selected: Option<u64>,
    draft: Draft,
    goal: Field,
    limit: u64,
    provider: String,
    models: Vec<String>,
    search: Field,
    matched: Vec<usize>,
    offset: usize,
    files: Value,
    pending: bool,
    error: Option<String>,
    poll: Option<Timer>,
    generation: u64,
    refresh: bool,
}

fn lines(value: &Value, key: &str) -> String {
    j::array(value, key)
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

fn numbers(value: &Value, key: &str) -> String {
    j::array(value, key)
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn name(task: &Value) -> String {
    format!("#{} · {}", task["id"], j::text(&task["spec"], "title"))
}

fn lane_name(lane: &str) -> String {
    tr(&format!("missions.lane.{lane}"))
}

fn status(task: &Value) -> String {
    if task["held"] == true {
        return tr("missions.held");
    }
    if task["paused"] == true {
        return tr("missions.paused");
    }
    if task["queued"] == true {
        return tr("missions.queued");
    }
    if task["lane"] == "backlog" && task["ready"] == false {
        return tr("missions.waiting");
    }
    if let Some(attempt) = j::array(task, "attempts").last() {
        if attempt["approvals"].as_u64().unwrap_or_default() > 0 {
            return tr("missions.approval");
        }
        if task["lane"] == "running"
            || (task["lane"] == "blocked" && attempt["outcome"] != "completed")
        {
            return tr(&format!("missions.outcome.{}", j::text(attempt, "outcome")));
        }
    }
    lane_name(j::text(task, "lane"))
}

fn cancellable(attempt: &Value) -> bool {
    match j::text(attempt, "outcome") {
        "starting" => attempt["turnId"].is_null(),
        "working" => attempt["turnId"].is_string(),
        _ => false,
    }
}

fn attempt_summary(attempt: &Value, now: i64) -> String {
    let end = attempt["finishedAt"].as_i64().unwrap_or(now);
    let seconds = end
        .saturating_sub(attempt["startedAt"].as_i64().unwrap_or(end))
        .max(0)
        / 1000;
    let usage = |key: &str| {
        attempt[key]
            .as_f64()
            .map_or_else(|| tr("missions.unknown"), |n| format!("{n:.0}"))
    };
    let cost = attempt["cost"]
        .as_f64()
        .map_or_else(|| tr("missions.unknown"), |n| format!("${n:.4}"));
    let outcome = tr(&format!("missions.outcome.{}", j::text(attempt, "outcome")));
    let mut label = format!(
        "{outcome} · {} · {}\n{}",
        j::text(attempt, "provider"),
        j::text(attempt, "model"),
        tr_args(
            "missions.metrics",
            &[
                ("time", &format!("{}:{:02}", seconds / 60, seconds % 60)),
                ("input", &usage("inputTokens")),
                ("output", &usage("outputTokens")),
                ("cost", &cost)
            ]
        )
    );
    if let Some(actual) = attempt["reportedModel"].as_str()
        && attempt["model"] != actual
    {
        label.push_str(&tr_args("missions.actual", &[("model", actual)]));
    }
    label
}

fn eligible(tasks: &[Value], task: &Value, after: Option<u64>) -> bool {
    if task["lane"] != "backlog" || task["queued"] == true || task["held"] == true {
        return false;
    }
    let Some(accepted) = after else {
        return task["ready"] == true;
    };
    let deps = j::array(&task["spec"], "depends");
    deps.iter().any(|id| *id == accepted)
        && deps.iter().all(|id| {
            *id == accepted
                || tasks
                    .iter()
                    .any(|other| other["id"] == *id && other["lane"] == "done")
        })
}

impl Missions {
    fn tasks(&self) -> &[Value] {
        j::array(&self.board, "tasks")
    }

    fn card(&self) -> Option<&Value> {
        let selected = self.selected?;
        self.tasks().iter().find(|task| task["id"] == selected)
    }

    fn local(&self, task: &Value) -> bool {
        task["workspaceId"] == self.target.workspace_id && task["cwd"] == self.target.cwd
    }

    fn targets(&self, action: &str) -> impl Iterator<Item = &Value> {
        let all = action == "cancelAll";
        let resume = action == "resume";
        self.tasks().iter().filter(move |task| {
            self.local(task)
                && ((task["queued"] == true && (all || (task["paused"] == true) == resume))
                    || (all && task["lane"] == "running"))
        })
    }

    fn batch(&mut self, ops: &mut SheetOps, action: &str) {
        let targets: Vec<_> = self.targets(action).map(control_target).collect();
        self.fetch(ops, json!({"action":action,"targets":targets}), action);
    }

    fn stop_plan(&mut self, ops: &mut SheetOps) {
        if let Some(id) = self.plan.request.take() {
            desk::request(
                ops,
                &self.target,
                "missions",
                json!({"action":"stopPlan","planId":id}),
                "stopPlan",
            );
        }
    }

    fn ready(&self, after: Option<u64>) -> impl Iterator<Item = &Value> {
        self.tasks()
            .iter()
            .filter(move |task| self.local(task) && eligible(self.tasks(), task, after))
    }

    fn cancel_poll(&mut self, cx: &mut Cx) {
        self.generation += 1;
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
        self.refresh = false;
    }

    fn schedule(&mut self, cx: &mut Cx) {
        self.cancel_poll(cx);
        if !self.pending
            && self.error.is_none()
            && matches!(self.page, Page::Board | Page::Detail)
            && self
                .tasks()
                .iter()
                .any(|task| task["lane"] == "running" || task["queued"] == true)
        {
            self.poll = Some(cx.start_timeout(2.0));
        }
    }

    fn fetch(&mut self, ops: &mut SheetOps, mut input: Value, tag: &str) {
        if !self.same_project(ops) {
            self.error = Some(tr("work.unavailable"));
            return;
        }
        if tag != "get" {
            input["revision"] = self.board["revision"].clone();
        }
        self.pending = desk::request(ops, &self.target, "missions", input, tag);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn same_project(&self, ops: &SheetOps) -> bool {
        inbox::live_host(&ops.state, &self.target.server_id)
            .and_then(|host| desk::project(host, &self.target))
            == Some(self.project.as_str())
    }

    fn filter(&mut self, query: &str) {
        let query = query.trim().to_lowercase();
        self.offset = 0;
        self.matched.clear();
        self.matched
            .extend(self.models.iter().enumerate().filter_map(|(i, model)| {
                (query.is_empty() || model.to_lowercase().contains(&query)).then_some(i)
            }));
    }

    fn confirm(&self, ops: &SheetOps, command: &str) -> SheetFlow {
        let label = tr(&format!("missions.{command}"));
        let mut message = format!("{}\n{}\n", self.host, self.target.cwd);
        let destructive = matches!(command, "cancel" | "remove" | "cancelAll")
            || (command == "applyRevision" && !self.plan.stops().is_empty());
        if matches!(command, "plan" | "replan") {
            message.push_str(&format!(
                "{} · {}\n{}",
                self.plan.provider,
                self.plan.model,
                tr(if command == "replan" {
                    "missions.replanHint"
                } else {
                    "missions.planHint"
                })
            ));
        } else if matches!(command, "appendPlan" | "applyRevision") {
            if command == "applyRevision" {
                message.push_str(&tr("missions.applyHint"));
                for row in self.plan.stops() {
                    if let Some(card) = self.tasks().iter().find(|task| task["id"] == row["id"]) {
                        message.push_str(&format!(
                            "\n{} · {} · {}\n{}",
                            tr("missions.retire"),
                            name(card),
                            status(card),
                            j::text(row, "reason")
                        ));
                    }
                }
            } else {
                message.push_str(&tr("missions.appendHint"));
            }
            for task in j::array(&self.plan.data, "cards") {
                message.push_str(&format!(
                    "\n{}\n{} · {}\n{}",
                    name(task),
                    j::text(&task["spec"], "provider"),
                    j::text(&task["spec"], "model"),
                    scope_text(&task["spec"])
                ));
            }
        } else if matches!(command, "resume" | "cancelAll") {
            message.push_str(&tr(if destructive {
                "missions.cancelAllHint"
            } else {
                "missions.resumeHint"
            }));
            for task in self.targets(command) {
                message.push_str(&format!(
                    "\n{} · {} · {}",
                    name(task),
                    status(task),
                    j::text(&task["spec"], "model")
                ));
                if !destructive {
                    message.push_str(&format!("\n{}", scope_text(&task["spec"])));
                }
            }
        } else if destructive {
            if let Some(task) = self.card() {
                message.push_str(&name(task));
            }
            message.push_str(&tr(&format!("missions.{command}Hint")));
        } else {
            message.push_str(&tr("missions.startHint"));
            let mut add = |task: &Value| {
                let spec = &task["spec"];
                message.push_str(&format!(
                    "\n\n{}\n{} · {}\n{}",
                    name(task),
                    j::text(spec, "provider"),
                    j::text(spec, "model"),
                    scope_text(spec)
                ));
            };
            if matches!(command, "start" | "retry") {
                if let Some(task) = self.card() {
                    add(task);
                }
            } else {
                let after = if command == "approveNext" {
                    self.selected
                } else {
                    None
                };
                for task in self.ready(after) {
                    add(task);
                }
            }
        }
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &label,
            &message,
            &label,
            destructive,
            command,
        )))
    }

    fn draw_lanes(&self, ui: &mut Ui, cx: &mut Cx2d, bounds: Rect, active: bool) -> f64 {
        let columns = !ui.compact && bounds.size.x >= 920.0;
        let w = bounds.size.x / if columns { LANES.len() as f64 } else { 1.0 };
        let mut bottom = bounds.pos.y;
        let list = desk::ListRows::new(ui, cx);
        let lanes = if columns {
            LANES
        } else {
            ["running", "review", "blocked", "backlog", "done"]
        };
        for (i, lane) in lanes.into_iter().enumerate() {
            let x = bounds.pos.x + if columns { i as f64 * w } else { 0.0 };
            let mut top = if columns { bounds.pos.y } else { bottom };
            let cards = self.tasks().iter().filter(|task| task["lane"] == lane);
            let count = cards.clone().count();
            if !columns && count == 0 {
                continue;
            }
            let label = format!("{} · {count}", lane_name(lane));
            top += separator(ui, cx, x, top, w);
            top += hint(ui, cx, x, top, w, &label, false);
            for task in cards {
                let bounds = rect(x, top, w, list.height);
                top += list.height;
                if ui.hits.clip_bounds(bounds).size.y <= 0.0 {
                    continue;
                }
                let hit = format!("card:{}", task["id"]);
                let mut detail = status(task);
                if !j::array(task, "conflicts").is_empty() {
                    detail.push_str(&tr("missions.overlap"));
                }
                detail.push_str(" · ");
                detail.push_str(j::text(&task["spec"], "model"));
                list.draw(
                    ui,
                    cx,
                    bounds,
                    active.then_some(hit.as_str()),
                    (!self.local(task)).then_some("folder"),
                    &name(task),
                    &detail,
                );
            }
            bottom = bottom.max(top);
        }
        bottom - bounds.pos.y
    }
}

impl Sheet for Missions {
    fn title(&self) -> String {
        tr(match self.page {
            Page::Board => "desk.missions",
            Page::Detail => "missions.card",
            Page::Edit if self.selected.is_none() => "missions.add",
            Page::Edit => "missions.edit",
            Page::Prerequisites => "missions.prerequisites",
            Page::Providers => "missions.provider",
            Page::Models => "missions.model",
            Page::Settings => "missions.settings",
            Page::Planning if self.plan.revising => "missions.revise",
            Page::Planning => "missions.fromChat",
            Page::Preview if self.plan.revising => "missions.comparePlan",
            Page::Preview => "missions.preview",
            Page::Retired => "missions.retired",
        })
    }

    fn sync(&mut self, _: &PsessShell, state: &psess_gui_core::CoreState) {
        if let Some((host, agent)) = inbox::session_owner(state, &self.target) {
            self.control = self.studio && host.supports("missionControl");
            self.new_request = self.control
                && !self.board.is_null()
                && agent["lastUserMessageAt"].is_string()
                && self.board["lastUserMessageAt"] != agent["lastUserMessageAt"];
        }
    }

    fn max_width(&self) -> f64 {
        if self.page == Page::Board {
            1140.0
        } else {
            600.0
        }
    }

    fn can_go_back(&self) -> bool {
        !self.pending && (self.page != Page::Board || self.origin != desk::Origin::Direct)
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
        macro_rules! action {
            ($id:expr, $label:expr, $icon:expr) => {{
                top += action_label(
                    ui,
                    cx,
                    rect(x, top, w, 0.0),
                    interactive.then_some($id),
                    $label,
                    Some($icon),
                    false,
                    None,
                )
                .size
                .y;
            }};
        }
        macro_rules! info {
            ($label:expr) => {{
                top += hint(ui, cx, x, top, w, $label, false);
            }};
        }
        macro_rules! field {
            ($field:expr, $height:expr) => {{
                $field.draw(cx, scope, rect(x, top, w, $height));
                top += $height + 6.0;
            }};
        }
        // Only the top sheet receives timers. Resume after either a Back gesture
        // or the dashboard's reverse link, not while the dashboard covers us.
        if interactive && std::mem::take(&mut self.resume_poll) {
            self.schedule(cx);
        }
        if self.pending {
            info!(&tr("missions.pending"));
            if self.plan.request.is_some() {
                action!("stopPlan", &tr("missions.stopPlan"), "x");
            }
            return top - y;
        }
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
            if !matches!(self.page, Page::Board | Page::Detail) {
                action!("refresh", &tr("missions.refreshDraft"), "refresh-cw");
            }
        }
        if self.page == Page::Board {
            top += desk::pair(
                ui,
                cx,
                rect(x, top, w, 0.0),
                interactive,
                [
                    ("overview", "layout-dashboard", &tr("desk.overview")),
                    ("refresh", "refresh-cw", &tr("missions.refresh")),
                ],
            );
        } else if self.page == Page::Detail {
            action!("refresh", &tr("missions.refresh"), "refresh-cw");
        }
        if self.board.is_null() {
            return top - y;
        }
        match self.page {
            Page::Board => {
                let count = |lane: &str| {
                    self.tasks()
                        .iter()
                        .filter(|task| task["lane"] == lane)
                        .count()
                        .to_string()
                };
                info!(&format!(
                    "{} · {}\n{}",
                    self.host,
                    self.target.cwd,
                    j::text(&self.board, "goal")
                ));
                info!(&tr_args(
                    "missions.progress",
                    &[
                        ("done", &count("done")),
                        ("total", &self.tasks().len().to_string()),
                        ("active", &count("running")),
                        ("limit", &self.board["limit"].to_string()),
                        ("review", &count("review"))
                    ]
                ));
                top += desk::pair(
                    ui,
                    cx,
                    rect(x, top, w, 0.0),
                    interactive,
                    [
                        ("add", "plus", &tr("missions.add")),
                        ("settings", "sliders-horizontal", &tr("missions.settings")),
                    ],
                );
                if self.studio {
                    top += desk::pair(
                        ui,
                        cx,
                        rect(x, top, w, 0.0),
                        interactive,
                        [
                            ("fromChat", "workflow", &tr("missions.fromChat")),
                            ("verification", "circle-check", &desk::label("verification")),
                        ],
                    );
                    top += desk::pair(
                        ui,
                        cx,
                        rect(x, top, w, 0.0),
                        interactive,
                        [
                            ("changes", "git-pull-request", &desk::label("changes")),
                            ("models", "activity", &desk::label("models")),
                        ],
                    );
                    if self.control {
                        if self.tasks().iter().any(|t| self.local(t)) {
                            if self.new_request {
                                info!(&tr("missions.newRequest"));
                            }
                            top += desk::pair(
                                ui,
                                cx,
                                rect(x, top, w, 0.0),
                                interactive,
                                [
                                    ("revise", "workflow", &tr("missions.revise")),
                                    ("simulation", "activity", &desk::label("simulation")),
                                ],
                            );
                            top += desk::pair(
                                ui,
                                cx,
                                rect(x, top, w, 0.0),
                                interactive,
                                [
                                    ("recovery", "history", &desk::label("recovery")),
                                    ("proof", "circle-check", &desk::label("proof")),
                                ],
                            );
                            if self
                                .tasks()
                                .iter()
                                .any(|t| self.local(t) && planning::needs_files(t))
                            {
                                action!("expansion", &desk::label("expansion"), "folder-open");
                            }
                        }
                        if !j::array(&self.board, "retired").is_empty() {
                            action!("retired", &tr("missions.retired"), "history");
                        }
                    }
                    if self.targets("cancelAll").next().is_some() {
                        if self.targets("resume").next().is_some() {
                            info!(&tr("missions.pauseHint"));
                            action!("resume", &tr("missions.resume"), "play");
                        } else if self.targets("pause").next().is_some() {
                            action!("pause", &tr("missions.pause"), "pause");
                        }
                        action!("cancelAll", &tr("missions.cancelAll"), "x");
                    }
                }
                if self.tasks().is_empty() {
                    info!(&tr("missions.empty"));
                } else {
                    if self.targets("resume").next().is_none() && self.ready(None).next().is_some()
                    {
                        action!("startAll", &tr("missions.startAll"), "play");
                    }
                    top += self.draw_lanes(ui, cx, rect(x, top, w, 0.0), interactive);
                }
            }
            Page::Retired => {
                info!(&tr("missions.retiredHint"));
                for task in j::array(&self.board, "retired").iter().rev() {
                    info!(&name(task));
                    action!(
                        &format!("restoreCard:{}", task["id"]),
                        &tr("missions.restoreHeld"),
                        "plus"
                    );
                }
            }
            Page::Planning => {
                info!(&tr(if self.plan.revising {
                    "missions.replanHint"
                } else {
                    "missions.planHint"
                }));
                if j::array(&self.board, "planners").is_empty() {
                    info!(&tr("missions.noPlanner"));
                    return top - y;
                }
                info!(&tr("missions.focus"));
                field!(self.plan.focus, 108.0);
                let label = if self.plan.model.is_empty() {
                    tr("missions.planner")
                } else {
                    format!(
                        "{} · {} · {}",
                        tr("missions.planner"),
                        self.plan.provider,
                        self.plan.model
                    )
                };
                action!("planner", &label, "chevron-right");
                if !self.plan.model.is_empty() {
                    if self.plan.revising {
                        action!("replan", &tr("missions.replan"), "workflow");
                    } else {
                        action!("plan", &tr("missions.plan"), "workflow");
                    }
                }
            }
            Page::Preview => {
                if self.plan.revising {
                    info!(&tr("missions.applyHint"));
                    let cards = j::array(&self.plan.data, "cards");
                    let stops = self.plan.stops();
                    let keep = |t: &&Value| {
                        self.local(t) && !cards.iter().chain(stops).any(|c| c["id"] == t["id"])
                    };
                    let kept = self.tasks().iter().filter(keep).count();
                    let edited = cards.iter().filter(|t| self.plan.is_edit(t)).count();
                    info!(&tr_args(
                        "missions.breakdown",
                        &[
                            ("keep", &kept.to_string()),
                            ("edit", &edited.to_string()),
                            ("stop", &stops.len().to_string()),
                            ("add", &(cards.len() - edited).to_string())
                        ]
                    ));
                    if self.plan.data["delta"]["revision"] != self.board["revision"] {
                        top += hint(ui, cx, x, top, w, &tr("missions.replanStale"), true);
                        return top - y;
                    }
                    if let Some(estimate) = planning::forecast(&self.plan.data["delta"]) {
                        info!(&estimate);
                    }
                    for task in self.tasks().iter().filter(keep) {
                        info!(&format!(
                            "{} · {} · {}",
                            tr("missions.keep"),
                            name(task),
                            status(task)
                        ));
                    }
                    for (i, stop) in stops.iter().enumerate() {
                        if let Some(t) = self.tasks().iter().find(|t| t["id"] == stop["id"]) {
                            top += separator(ui, cx, x, top, w);
                            top += hint(
                                ui,
                                cx,
                                x,
                                top,
                                w,
                                &format!(
                                    "{} · {} · {}\n{}",
                                    tr("missions.retire"),
                                    name(t),
                                    status(t),
                                    j::text(stop, "reason")
                                ),
                                true,
                            );
                            action!(&format!("keepCard:{i}"), &tr("missions.keep"), "check");
                        }
                    }
                } else {
                    info!(&tr("missions.appendHint"));
                }
                if self.tasks().is_empty() && j::text(&self.board, "goal").is_empty() {
                    info!(&tr("missions.goal"));
                    field!(self.goal, 52.0);
                } else {
                    info!(&format!(
                        "{} · {}",
                        tr("missions.suggestedGoal"),
                        j::text(&self.plan.data, "goal")
                    ));
                }
                info!(&tr("missions.finalChecks"));
                field!(self.checks, 108.0);
                let cards = j::array(&self.plan.data, "cards");
                for (i, task) in cards.iter().enumerate() {
                    top += separator(ui, cx, x, top, w);
                    let spec = &task["spec"];
                    if self.plan.revising {
                        if let Some(old) = self.tasks().iter().find(|t| t["id"] == task["id"]) {
                            let before = &old["spec"];
                            info!(&format!(
                                "{} · {} · {}\n{} · {}\n{}\n{} · {}\n{}",
                                tr("missions.before"),
                                name(old),
                                status(old),
                                j::text(before, "provider"),
                                j::text(before, "model"),
                                scope_text(before),
                                tr("missions.prerequisites"),
                                numbers(before, "depends"),
                                j::text(before, "brief")
                            ));
                            info!(&tr("missions.after"));
                        } else {
                            info!(&tr("missions.add"));
                        }
                    }
                    info!(&format!(
                        "{}\n{} · {}\n{}\n{} · {}\n{}",
                        name(task),
                        j::text(spec, "provider"),
                        j::text(spec, "model"),
                        scope_text(spec),
                        tr("missions.prerequisites"),
                        numbers(spec, "depends"),
                        j::text(spec, "brief")
                    ));
                    action!(
                        &format!("editPlan:{i}"),
                        &tr("missions.edit"),
                        "chevron-right"
                    );
                    if cards.len() > 1 || self.plan.revising {
                        action!(
                            &format!("dropPlan:{i}"),
                            &tr(if self.plan.is_edit(task) {
                                "missions.keep"
                            } else {
                                "missions.omitStep"
                            }),
                            "minus"
                        );
                    }
                }
                if self.plan.revising {
                    action!("applyRevision", &tr("missions.applyRevision"), "check");
                } else {
                    action!("appendPlan", &tr("missions.appendPlan"), "check");
                }
            }
            Page::Settings => {
                info!(&tr("missions.goal"));
                field!(self.goal, 52.0);
                info!(&tr_args(
                    "missions.parallel",
                    &[("limit", &self.limit.to_string())]
                ));
                if self.limit > 1 {
                    action!("less", &tr("missions.less"), "minus");
                }
                if self.limit < self.board["maxParallel"].as_u64().unwrap_or(1) {
                    action!("more", &tr("missions.more"), "plus");
                }
                info!(&tr("missions.parallelHint"));
                if self.studio {
                    info!(&tr("missions.finalChecks"));
                    field!(self.checks, 108.0);
                }
                action!("saveSettings", &tr("missions.save"), "check");
            }
            Page::Edit => {
                if self.studio && self.card().is_some_and(|task| task["queued"] == true) {
                    info!(&tr("missions.queueEditHint"));
                }
                info!(&tr("missions.title"));
                field!(self.draft.title, 52.0);
                info!(&tr("missions.brief"));
                field!(self.draft.brief, 136.0);
                let mut label = tr("missions.model");
                if !self.draft.model.is_empty() {
                    label.push_str(&format!(
                        " · {} · {}",
                        self.draft.provider, self.draft.model
                    ));
                }
                action!("provider", &label, "chevron-right");
                let deps = self
                    .draft
                    .depends
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                action!(
                    "prerequisites",
                    &format!("{}  {deps}", tr("missions.prerequisites")),
                    "chevron-right"
                );
                info!(&tr("missions.scopeHint"));
                field!(self.draft.scopes, 108.0);
                action!("save", &tr("missions.save"), "check");
            }
            Page::Prerequisites => {
                info!(&tr("missions.depHint"));
                action!("editBack", &tr("missions.backEdit"), "check");
                for task in self
                    .tasks()
                    .iter()
                    .filter(|old| {
                        !self
                            .plan
                            .stops()
                            .iter()
                            .chain(j::array(&self.plan.data, "cards"))
                            .any(|row| row["id"] == old["id"])
                    })
                    .chain(j::array(&self.plan.data, "cards"))
                {
                    let Some(id) = task["id"].as_u64() else {
                        continue;
                    };
                    if Some(id) != self.selected {
                        let checked = self.draft.depends.contains(&id);
                        let label = if task["lane"].is_null() {
                            name(task)
                        } else {
                            format!("{} · {}", name(task), status(task))
                        };
                        action!(
                            &format!("dep:{id}"),
                            &label,
                            if checked { "check" } else { "plus" }
                        );
                    }
                }
            }
            Page::Providers => {
                if j::array(&self.board, "providers").is_empty() {
                    info!(&tr("missions.noProvider"));
                }
                let providers = if self.plan.selecting {
                    "planners"
                } else {
                    "providers"
                };
                for (i, provider) in j::array(&self.board, providers).iter().enumerate() {
                    if let Some(provider) = provider.as_str() {
                        action!(&format!("provider:{i}"), provider, "chevron-right");
                    }
                }
            }
            Page::Models => {
                info!(&self.provider);
                field!(self.search, 52.0);
                if self.matched.is_empty() {
                    info!(&tr("missions.noModel"));
                }
                if self.offset > 0 {
                    action!("previous", &tr("missions.previous"), "chevron-left");
                }
                for index in self.matched.iter().skip(self.offset).take(MODEL_PAGE) {
                    let model = &self.models[*index];
                    let selected = if self.plan.selecting {
                        self.provider == self.plan.provider && model == &self.plan.model
                    } else {
                        self.provider == self.draft.provider && model == &self.draft.model
                    };
                    action!(
                        &format!("model:{index}"),
                        model,
                        if selected { "check" } else { "chevron-right" }
                    );
                }
                if self.offset + MODEL_PAGE < self.matched.len() {
                    action!("next", &tr("missions.next"), "chevron-right");
                }
            }
            Page::Detail => {
                let Some(task) = self.card() else {
                    info!(&tr("missions.gone"));
                    return top - y;
                };
                let spec = &task["spec"];
                info!(&format!(
                    "{} · {}\n{}\n{} · {}",
                    name(task),
                    status(task),
                    j::text(task, "cwd"),
                    j::text(spec, "provider"),
                    j::text(spec, "model")
                ));
                if !self.local(task) {
                    info!(&tr("missions.otherDirectory"));
                    return top - y;
                }
                if !j::array(task, "conflicts").is_empty() {
                    info!(&tr_args(
                        "missions.conflicts",
                        &[("ids", &numbers(task, "conflicts"))]
                    ));
                }
                if !j::array(spec, "depends").is_empty() {
                    info!(&format!(
                        "{} · {}",
                        tr("missions.prerequisites"),
                        numbers(spec, "depends")
                    ));
                }
                if j::array(spec, "scopes").is_empty() {
                    info!(&tr("missions.readOnly"));
                } else {
                    info!(&format!(
                        "{}\n{}",
                        tr("missions.scopes"),
                        lines(spec, "scopes")
                    ));
                }
                let attempts = j::array(task, "attempts");
                let lane = j::text(task, "lane");
                let queued = task["queued"] == true;
                if let Some(last) = attempts.last() {
                    let pending = last["approvals"].as_u64().unwrap_or_default() > 0;
                    if pending {
                        action!("openLatest", &tr("missions.openApproval"), "chevron-right");
                    }
                }
                let paused = self.targets("resume").next().is_some();
                if self.control && self.card().is_some_and(planning::needs_files) {
                    action!("expansion", &desk::label("expansion"), "folder-open");
                }
                if self.studio && lane == "backlog" {
                    if task["held"] == true {
                        action!("release", &tr("missions.release"), "check");
                    } else {
                        action!("hold", &tr("missions.hold"), "pause");
                    }
                    let mut found = false;
                    let mut earlier = false;
                    let mut later = false;
                    for row in self
                        .tasks()
                        .iter()
                        .filter(|t| t["lane"] == "backlog" && self.local(t))
                    {
                        if row["id"] == task["id"] {
                            found = true;
                        } else if found {
                            later = true;
                            break;
                        } else {
                            earlier = true;
                        }
                    }
                    if earlier {
                        action!("earlier", &tr("missions.earlier"), "chevron-left");
                    }
                    if later {
                        action!("later", &tr("missions.later"), "chevron-right");
                    }
                    if queued {
                        action!("edit", &tr("missions.edit"), "chevron-right");
                    }
                }
                if queued || lane == "running" {
                    if queued || attempts.last().is_some_and(cancellable) {
                        action!("cancel", &tr("missions.cancel"), "x");
                    }
                } else {
                    if lane == "review" {
                        if !paused && self.ready(self.selected).next().is_some() {
                            action!("approveNext", &tr("missions.approveNext"), "play");
                        }
                        action!("move:done", &tr("missions.approve"), "check");
                    }
                    if matches!(lane, "backlog" | "blocked") {
                        if !paused && task["held"] != true && task["ready"] == true {
                            if attempts.is_empty() {
                                action!("start", &tr("missions.start"), "play");
                            } else {
                                action!("retry", &tr("missions.retry"), "refresh-cw");
                            }
                        }
                        action!("edit", &tr("missions.edit"), "chevron-right");
                    }
                    if lane != "backlog" {
                        action!("move:backlog", &tr("missions.toBacklog"), "chevron-right");
                    }
                    if task["held"] != true
                        && matches!(lane, "backlog" | "done")
                        && task["ready"] == true
                    {
                        action!("move:review", &tr("missions.toReview"), "chevron-right");
                    }
                    if task["held"] != true && lane != "blocked" {
                        action!("move:blocked", &tr("missions.toBlocked"), "chevron-right");
                    }
                    action!("remove", &tr("missions.remove"), "x");
                }
                if !attempts.is_empty() {
                    top += separator(ui, cx, x, top, w);
                    info!(&tr_args(
                        "missions.attempts",
                        &[("n", &task["tries"].to_string())]
                    ));
                    for (i, attempt) in attempts.iter().enumerate().rev() {
                        if self.studio && attempt["captureUnavailable"] == true {
                            top +=
                                hint(ui, cx, x, top, w, &tr("missions.captureUnavailable"), true);
                        }
                        info!(&attempt_summary(
                            attempt,
                            self.board["now"].as_i64().unwrap_or_default()
                        ));
                        action!(&format!("open:{i}"), &tr("missions.open"), "chevron-right");
                    }
                    action!("files", &tr("missions.files"), "chevron-right");
                    if !self.files.is_null() {
                        info!(&tr("missions.filesHint"));
                        if j::array(&self.files, "paths").is_empty() {
                            info!(&tr("missions.noFiles"));
                        } else {
                            info!(&lines(&self.files, "paths"));
                        }
                        if self.files["partial"] == true {
                            info!(&tr("missions.partial"));
                        }
                    }
                }
                if !j::text(spec, "brief").is_empty() {
                    info!(j::text(spec, "brief"));
                }
            }
        }
        top - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            if id == "stopPlan" {
                self.stop_plan(ops);
            }
            return SheetFlow::Stay;
        }
        self.cancel_poll(cx);
        self.error = None;
        let index = || id.split_once(':')?.1.parse::<usize>().ok();
        match id {
            "sheet:back" if self.page == Page::Board => return SheetFlow::Close,
            "overview" => {
                if !self.same_project(ops) {
                    self.error = Some(tr("work.unavailable"));
                    return SheetFlow::Stay;
                }
                self.resume_poll = self.origin != desk::Origin::Peer;
                return self.origin.peer(ops, &self.target, "overview");
            }
            "sheet:back" => match self.page {
                Page::Models => self.page = Page::Providers,
                Page::Providers if self.plan.selecting => {
                    self.plan.selecting = false;
                    self.page = Page::Planning;
                }
                Page::Edit if self.plan.editing.take().is_some() => {
                    self.selected = None;
                    self.page = Page::Preview;
                }
                Page::Preview => {
                    self.plan.data = Value::Null;
                    self.page = Page::Planning;
                }
                Page::Prerequisites | Page::Providers => self.page = Page::Edit,
                Page::Edit if self.selected.is_some() => self.page = Page::Detail,
                _ => {
                    self.page = Page::Board;
                    self.selected = None;
                }
            },
            "refresh" => self.fetch(ops, json!({"action":"get"}), "get"),
            "changes" | "verification" | "models" if self.studio && self.same_project(ops) => {
                let area = match id {
                    "changes" => "changes",
                    "verification" => "verification",
                    _ => "models",
                };
                desk::launch(ops, self.target.clone(), area);
                return SheetFlow::Stay;
            }
            "simulation" | "expansion" | "proof" | "recovery"
                if self.control && self.same_project(ops) =>
            {
                if let Some((area, _)) = desk::catalog().find(|(area, _)| *area == id) {
                    desk::launch(ops, self.target.clone(), area);
                }
                return SheetFlow::Stay;
            }
            "retired" if self.control => self.page = Page::Retired,
            _ if self.control && id.starts_with("restoreCard:") => {
                if let Some(n) = index() {
                    self.fetch(
                        ops,
                        json!({"action":"returnToBoard","retiredId":n}),
                        "returnToBoard",
                    );
                }
            }
            _ if self.control && id.starts_with("keepCard:") => {
                if let Some(i) = index()
                    && let Some(rows) = self.plan.data["delta"]["stops"].as_array_mut()
                    && i < rows.len()
                {
                    rows.remove(i);
                    self.plan.data["delta"]["forecast"] = Value::Null;
                }
            }
            "fromChat" | "revise" if self.studio && (id == "fromChat" || self.control) => {
                self.plan = Plan::new();
                self.plan.revising = id == "revise";
                if j::array(&self.board, "planners").contains(&self.board["sessionProvider"]) {
                    self.plan.provider = j::text(&self.board, "sessionProvider").to_owned();
                    self.plan.model = j::text(&self.board, "sessionModel").to_owned();
                }
                self.page = Page::Planning;
            }
            "planner" => {
                self.plan.selecting = true;
                self.page = Page::Providers;
            }
            "pause" => self.batch(ops, id),
            "hold" | "release" | "earlier" | "later" => {
                self.fetch(ops, json!({"action":id,"id":self.selected}), id)
            }
            "resume" | "cancelAll" | "plan" | "appendPlan" => return self.confirm(ops, id),
            "replan" | "applyRevision" if self.control => return self.confirm(ops, id),
            _ if id.starts_with("editPlan:") => {
                if let Some(i) = index()
                    && let Some(task) = j::array(&self.plan.data, "cards").get(i)
                {
                    self.plan.editing = Some(i);
                    self.selected = task["id"].as_u64();
                    self.draft = Draft::new(&task["spec"]);
                    self.page = Page::Edit;
                }
            }
            _ if id.starts_with("dropPlan:") => {
                if let Some(i) = index()
                    && !drop_card(&mut self.plan.data, i)
                {
                    self.error = Some(tr("missions.requiredStep"));
                }
            }
            "settings" => {
                self.goal.set_text(cx, j::text(&self.board, "goal"));
                self.checks.set_text(cx, &lines(&self.board, "finalChecks"));
                self.limit = self.board["limit"].as_u64().unwrap_or(1);
                self.page = Page::Settings;
            }
            "less" if self.limit > 1 => self.limit -= 1,
            "more" if self.limit < self.board["maxParallel"].as_u64().unwrap_or(1) => {
                self.limit += 1
            }
            "saveSettings" => {
                let mut input =
                    json!({"action":"settings","goal":self.goal.text(),"limit":self.limit});
                if self.studio {
                    input["finalChecks"] = check_lines(&self.checks.text());
                }
                self.fetch(ops, input, "settings");
            }
            "add" | "edit" => {
                if id == "add" {
                    self.selected = None;
                }
                self.draft = Draft::new(
                    self.card()
                        .map(|card| &card["spec"])
                        .unwrap_or(&Value::Null),
                );
                self.page = Page::Edit;
            }
            "save" => {
                let spec = self.draft.value();
                if j::text(&spec, "title").is_empty() || self.draft.model.is_empty() {
                    self.error = Some(tr("missions.invalid"));
                } else if let Some(i) = self.plan.editing.take() {
                    self.plan.data["cards"][i]["spec"] = spec;
                    if self.plan.revising {
                        self.plan.data["delta"]["forecast"] = Value::Null;
                    }
                    self.selected = None;
                    self.page = Page::Preview;
                } else {
                    self.fetch(
                        ops,
                        json!({"action":"save","id":self.selected,"spec":spec}),
                        "save",
                    );
                }
            }
            "provider" => self.page = Page::Providers,
            "prerequisites" => self.page = Page::Prerequisites,
            "editBack" => self.page = Page::Edit,
            "previous" => self.offset = self.offset.saturating_sub(MODEL_PAGE),
            "next" if self.offset + MODEL_PAGE < self.matched.len() => self.offset += MODEL_PAGE,
            "startAll" | "start" | "retry" | "approveNext" | "remove" | "cancel" => {
                return self.confirm(ops, id);
            }
            "files" => self.fetch(ops, json!({"action":"files","id":self.selected}), "files"),
            _ if id.starts_with("card:") => {
                self.selected = id[5..].parse().ok();
                self.files = Value::Null;
                self.page = Page::Detail;
            }
            _ if id.starts_with("move:") => self.fetch(
                ops,
                json!({"action":"move","lane":&id[5..],"id":self.selected}),
                "move",
            ),
            _ if id.starts_with("provider:") => {
                let providers = if self.plan.selecting {
                    "planners"
                } else {
                    "providers"
                };
                if let Some(provider) = index().and_then(|i| self.board[providers][i].as_str()) {
                    self.provider = provider.to_owned();
                    self.fetch(
                        ops,
                        json!({"action":"models", "provider":self.provider}),
                        "models",
                    );
                }
            }
            _ if id.starts_with("model:") => {
                if let Some(model) = index().and_then(|i| self.models.get(i)) {
                    if self.plan.selecting {
                        self.plan.model.clone_from(model);
                        self.plan.provider.clone_from(&self.provider);
                        self.plan.selecting = false;
                        self.page = Page::Planning;
                    } else {
                        self.draft.model.clone_from(model);
                        self.draft.provider.clone_from(&self.provider);
                        self.page = Page::Edit;
                    }
                }
            }
            _ if id.starts_with("dep:") => {
                if let Ok(dep) = id[4..].parse::<u64>() {
                    if let Some(i) = self.draft.depends.iter().position(|n| *n == dep) {
                        self.draft.depends.remove(i);
                    } else {
                        self.draft.depends.push(dep);
                    }
                }
            }
            _ if id == "openLatest" || id.starts_with("open:") => {
                let worker = self.card().and_then(|task| {
                    let attempts = j::array(task, "attempts");
                    if id == "openLatest" {
                        attempts.last()
                    } else {
                        attempts.get(index()?)
                    }
                });
                let target = worker
                    .and_then(|run| {
                        inbox::session(&ops.state, &self.target.server_id, j::text(run, "agentId"))
                    })
                    .filter(|t| {
                        t.workspace_id == self.target.workspace_id && t.cwd == self.target.cwd
                    });
                if let Some(target) = target
                    && self.same_project(ops)
                    && inbox::session_owner(&ops.state, &self.target).is_some()
                {
                    inbox::navigate(ops, target, false);
                    return SheetFlow::Stay;
                }
                self.error = Some(tr("missions.workerUnavailable"));
            }
            _ => {}
        }
        self.schedule(cx);
        SheetFlow::Stay
    }

    fn on_deliver(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        value: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if !self.pending && value == true {
            let action = match tag {
                "plan" | "replan" => {
                    let request = uuid::Uuid::new_v4().to_string();
                    self.fetch(
                        ops,
                        json!({"action":tag,"planId":request,"provider":self.plan.provider,
                        "model":self.plan.model,"focus":self.plan.focus.text()}),
                        tag,
                    );
                    if self.pending {
                        self.plan.request = Some(request);
                    }
                    return SheetFlow::Stay;
                }
                "appendPlan" | "applyRevision" => {
                    if self.tasks().is_empty() && j::text(&self.board, "goal").is_empty() {
                        self.plan.data["goal"] = json!(self.goal.text().trim());
                    }
                    self.plan.data["finalChecks"] = check_lines(&self.checks.text());
                    self.fetch(ops, json!({"action":tag,"plan":self.plan.data}), tag);
                    return SheetFlow::Stay;
                }
                "resume" | "cancelAll" => {
                    self.batch(ops, tag);
                    return SheetFlow::Stay;
                }
                "start" | "retry" => "start",
                "startAll" | "approveNext" | "cancel" | "remove" => tag,
                _ => return SheetFlow::Stay,
            };
            let id = if tag == "startAll" {
                None
            } else {
                self.selected
            };
            let mut input = json!({"action":action,"id":id});
            if action == "cancel"
                && let Some(run) = self
                    .card()
                    .and_then(|task| j::array(task, "attempts").last())
            {
                input["expectedTurnId"] = run["turnId"].clone();
                input["workerId"] = run["agentId"].clone();
            }
            self.fetch(ops, input, action);
        } else {
            self.schedule(cx);
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        if self
            .poll
            .is_some_and(|timer| timer.is_event(event).is_some())
        {
            self.poll = None;
            self.refresh = true;
        }
        match self.page {
            Page::Edit => {
                self.draft.title.handle_event(cx, event, scope);
                self.draft.brief.handle_event(cx, event, scope);
                self.draft.scopes.handle_event(cx, event, scope);
            }
            Page::Planning => {
                self.plan.focus.handle_event(cx, event, scope);
            }
            Page::Settings | Page::Preview => {
                if self.page == Page::Settings
                    || (self.tasks().is_empty() && j::text(&self.board, "goal").is_empty())
                {
                    self.goal.handle_event(cx, event, scope);
                }
                if self.studio {
                    self.checks.handle_event(cx, event, scope);
                }
            }
            Page::Models => {
                if let Some(FieldEvent::Changed(query) | FieldEvent::Returned(query)) =
                    self.search.handle_event(cx, event, scope)
                {
                    self.filter(&query);
                }
            }
            _ => {}
        }
        SheetFlow::Stay
    }

    fn after_event(&mut self, _cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.refresh) && !self.pending {
            let tag = format!("poll:{}", self.generation);
            if !self.same_project(ops)
                || !desk::request(
                    ops,
                    &self.target,
                    "missions",
                    json!({"action":"get","revision":self.board["revision"]}),
                    &tag,
                )
            {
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
        if tag == "stopPlan" {
            return SheetFlow::Stay;
        }
        if matches!(tag, "plan" | "replan") && self.plan.request.take().is_none() {
            self.pending = false;
            return SheetFlow::Stay;
        }
        let poll = tag.strip_prefix("poll:");
        if let Some(generation) = poll {
            if generation.parse::<u64>().ok() != Some(self.generation) {
                return SheetFlow::Stay;
            }
        } else {
            self.pending = false;
        }
        if !self.same_project(ops) {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(error),
            Ok(data) if matches!(tag, "plan" | "replan") => {
                self.goal.set_text(cx, j::text(data, "goal"));
                self.checks.set_text(cx, &lines(data, "finalChecks"));
                self.plan.data = data.clone();
                self.page = Page::Preview;
            }
            Ok(data) if tag == "models" => {
                self.models = j::array(data, "models")
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                self.search.set_text(cx, "");
                self.filter("");
                self.page = Page::Models;
            }
            Ok(data) if tag == "files" => self.files = data.clone(),
            Ok(data) if data["unchanged"] == true => {
                self.board["now"] = data["now"].clone();
                if let Some(tasks) = self.board["tasks"].as_array_mut() {
                    for update in j::array(data, "running") {
                        if let Some(card) = tasks.iter_mut().find(|task| task["id"] == update["id"])
                            && let Some(attempt) = card["attempts"]
                                .as_array_mut()
                                .and_then(|runs| runs.last_mut())
                        {
                            attempt.clone_from(&update["attempt"]);
                        }
                    }
                }
            }
            Ok(data) => {
                self.board = data.clone();
                if tag != "get" && poll.is_none() {
                    self.files = Value::Null;
                    if matches!(tag, "appendPlan" | "applyRevision") {
                        self.plan = Plan::new();
                    }
                    if matches!(
                        tag,
                        "save"
                            | "settings"
                            | "remove"
                            | "appendPlan"
                            | "applyRevision"
                            | "returnToBoard"
                    ) {
                        self.page = Page::Board;
                        self.selected = None;
                    }
                    ops.toast(tr("missions.updated"), false);
                }
            }
        }
        self.schedule(cx);
        SheetFlow::Stay
    }

    fn closed(&mut self, cx: &mut Cx, ops: &mut SheetOps) {
        self.stop_plan(ops);
        self.cancel_poll(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_is_available_during_startup_but_never_for_unbound_working_turns() {
        let mut attempt = json!({"agentId":"worker","outcome":"starting","turnId":null});
        assert!(cancellable(&attempt));
        attempt["outcome"] = json!("working");
        assert!(!cancellable(&attempt));
        attempt["turnId"] = json!("turn");
        assert!(cancellable(&attempt));
        attempt["outcome"] = json!("replaced");
        assert!(!cancellable(&attempt));
    }

    #[test]
    fn approval_preview_does_not_promise_unrelated_or_still_blocked_cards() {
        let mut tasks = vec![
            json!({"id":1,"lane":"review"}),
            json!({"id":2,"lane":"blocked"}),
        ];
        let mut dependent = json!({"lane":"backlog","spec":{"depends":[1,2]}});
        assert!(!eligible(&tasks, &dependent, Some(1)));
        tasks[1]["lane"] = json!("done");
        assert!(eligible(&tasks, &dependent, Some(1)));
        assert!(!eligible(&tasks, &dependent, Some(3)));
        dependent["queued"] = json!(true);
        assert!(!eligible(&tasks, &dependent, Some(1)));
    }
}
