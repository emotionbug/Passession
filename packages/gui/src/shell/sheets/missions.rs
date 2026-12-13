//! Project-wide mission board; each card retains its original execution directory.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk,
    hint, inbox, separator,
};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args};
use crate::shell::{PaseoShell, ui::Ui};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

const LANES: [&str; 5] = ["backlog", "running", "review", "done", "blocked"];
const MODEL_PAGE: usize = 20;

pub(super) fn open(
    shell: &mut PaseoShell,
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
    if task["lane"] != "backlog" || task["queued"] == true {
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
        let destructive = matches!(command, "cancel" | "remove");
        if destructive {
            if let Some(task) = self.card() {
                message.push_str(&name(task));
            }
            message.push_str(&tr(&format!("missions.{command}Hint")));
        } else {
            message.push_str(&tr("missions.startHint"));
            let mut add = |task: &Value| {
                let spec = &task["spec"];
                message.push_str(&format!(
                    "\n\n{}\n{} · {}",
                    name(task),
                    j::text(spec, "provider"),
                    j::text(spec, "model")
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
        })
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
                if self.tasks().is_empty() {
                    info!(&tr("missions.empty"));
                } else {
                    if self.ready(None).next().is_some() {
                        action!("startAll", &tr("missions.startAll"), "play");
                    }
                    top += self.draw_lanes(ui, cx, rect(x, top, w, 0.0), interactive);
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
                action!("saveSettings", &tr("missions.save"), "check");
            }
            Page::Edit => {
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
                for task in self.tasks() {
                    let Some(id) = task["id"].as_u64() else {
                        continue;
                    };
                    if Some(id) != self.selected {
                        let checked = self.draft.depends.contains(&id);
                        let label = format!("{} · {}", name(task), status(task));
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
                for (i, provider) in j::array(&self.board, "providers").iter().enumerate() {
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
                    let selected =
                        self.provider == self.draft.provider && model == &self.draft.model;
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
                if queued || lane == "running" {
                    if queued || attempts.last().is_some_and(cancellable) {
                        action!("cancel", &tr("missions.cancel"), "x");
                    }
                } else {
                    if lane == "review" {
                        if self.ready(self.selected).next().is_some() {
                            action!("approveNext", &tr("missions.approveNext"), "play");
                        }
                        action!("move:done", &tr("missions.approve"), "check");
                    }
                    if matches!(lane, "backlog" | "blocked") {
                        if task["ready"] == true {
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
                    if matches!(lane, "backlog" | "done") && task["ready"] == true {
                        action!("move:review", &tr("missions.toReview"), "chevron-right");
                    }
                    if lane != "blocked" {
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
                Page::Prerequisites | Page::Providers => self.page = Page::Edit,
                Page::Edit if self.selected.is_some() => self.page = Page::Detail,
                _ => {
                    self.page = Page::Board;
                    self.selected = None;
                }
            },
            "refresh" => self.fetch(ops, json!({"action":"get"}), "get"),
            "settings" => {
                self.goal.set_text(cx, j::text(&self.board, "goal"));
                self.limit = self.board["limit"].as_u64().unwrap_or(1);
                self.page = Page::Settings;
            }
            "less" if self.limit > 1 => self.limit -= 1,
            "more" if self.limit < self.board["maxParallel"].as_u64().unwrap_or(1) => {
                self.limit += 1
            }
            "saveSettings" => self.fetch(
                ops,
                json!({"action":"settings", "goal":self.goal.text(), "limit":self.limit}),
                "settings",
            ),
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
                if let Some(provider) = index().and_then(|i| self.board["providers"][i].as_str()) {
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
                    self.draft.model.clone_from(model);
                    self.draft.provider.clone_from(&self.provider);
                    self.page = Page::Edit;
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
            Page::Settings => {
                self.goal.handle_event(cx, event, scope);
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
                    if matches!(tag, "save" | "settings" | "remove") {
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

    fn closed(&mut self, cx: &mut Cx, _ops: &mut SheetOps) {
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
