//! Local comparison of projections from one host snapshot. Choosing a limit
//! never edits the board, requests a launch, or starts a provider catalog.
use super::{Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body};
use crate::{
    common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args},
    shell::{PaseoShell, ui::Ui},
};
use makepad_widgets::{Cx, Cx2d, Scope};
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE: usize = 6;

fn label(key: &str) -> String {
    tr(&format!("simulation.{key}"))
}

fn ids(values: &[Value]) -> String {
    values
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn title(card: &Value) -> String {
    format!("#{} · {}", card["id"], j::text(card, "title"))
}

fn duration(ms: f64) -> String {
    let seconds = (ms / 1000.).ceil() as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn metric(estimate: &Value, field: &str, jobs: Option<usize>) -> String {
    let Some(value) = estimate[field]["value"].as_f64() else {
        return label("unknown");
    };
    let count = estimate[field]["count"].as_u64().unwrap_or_default() as usize;
    let value = match field {
        "usd" if value > 0. && value < 0.0001 => "<$0.0001".into(),
        "usd" => format!("${value:.4}"),
        "ms" => duration(value),
        _ => format!("{value:.0}"),
    };
    match jobs {
        Some(total) if count < total => tr_args(
            "simulation.partial",
            &[
                ("value", &value),
                ("count", &count.to_string()),
                ("total", &total.to_string()),
            ],
        ),
        Some(_) => value,
        None => tr_args(
            "simulation.samples",
            &[("value", &value), ("count", &count.to_string())],
        ),
    }
}

fn metrics(row: &Value, jobs: Option<usize>) -> String {
    let estimate = &row["estimate"];
    tr_args(
        "simulation.metrics",
        &[
            ("time", &metric(estimate, "ms", jobs)),
            ("input", &metric(estimate, "input", jobs)),
            ("output", &metric(estimate, "output", jobs)),
            ("cost", &metric(estimate, "usd", jobs)),
        ],
    )
}

// The IDs above the strip convey the same worker count without relying on color.
fn slots(body: &mut Body, used: usize, limit: usize) {
    let width = (body.w - 24.).max(0.);
    let gap = 4.;
    let cell = (width - gap * (limit - 1) as f64) / limit as f64;
    if cell < 1. {
        return;
    }
    for i in 0..limit {
        let color = if i < used {
            body.ui.p.accent
        } else {
            body.ui.p.surface3
        };
        body.ui.fill(
            body.cx,
            rect(body.x + 12. + (cell + gap) * i as f64, body.y, cell, 6.),
            color,
            3.,
        );
    }
    body.y += 10.;
}

fn status(card: &Value) -> String {
    if let Some(gate) = card["gate"].as_str() {
        return label(&format!("gate.{gate}"));
    }
    if j::int(card, "approvals", 0) > 0 {
        return tr("missions.approval");
    }
    if card["lane"] == "running" {
        return tr(&format!("missions.outcome.{}", j::text(card, "outcome")));
    }
    if card["queued"] == true {
        return tr("missions.queued");
    }
    if card["lane"] == "backlog" {
        return label(if card["ready"] == true {
            "ready"
        } else {
            "afterReview"
        });
    }
    tr(&format!("missions.lane.{}", j::text(card, "lane")))
}

#[derive(Clone, Copy, PartialEq)]
enum List {
    Wave(usize),
    Filter(Filter, usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    Attention,
    Conflicts,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Schedule,
    Compare,
    List(List),
    Card(List, usize),
}

struct Simulation {
    target: PanelTarget,
    project: String,
    location: String,
    data: Value,
    choice: usize,
    offset: usize,
    page: Page,
    pending: bool,
    error: Option<String>,
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(project) =
        inbox::session_owner(&ui.state, &target).and_then(|(host, _)| desk::project(host, &target))
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Simulation {
        project: project.to_owned(),
        location: desk::location(ui, &target),
        target,
        data: Value::Null,
        choice: 0,
        offset: 0,
        page: Page::Schedule,
        pending: false,
        error: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.reload(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

impl Simulation {
    fn owns(&self, ops: &SheetOps) -> bool {
        inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, _)| {
            desk::project(host, &self.target) == Some(self.project.as_str())
        })
    }

    fn reload(&mut self, ops: &mut SheetOps) {
        self.page = Page::Schedule;
        self.error = None;
        self.data = Value::Null;
        self.pending = self.owns(ops)
            && desk::request(
                ops,
                &self.target,
                "simulation",
                json!({"action":"preview","projectId":self.project}),
                "preview",
            );
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn schedule(&self) -> &Value {
        &self.data["scenarios"][self.choice]
    }

    fn card(&self, id: &Value) -> Option<(usize, &Value)> {
        j::array(&self.data, "cards")
            .iter()
            .enumerate()
            .find(|(_, card)| card["id"] == *id)
    }

    fn filtered(&self, filter: Filter) -> impl Iterator<Item = (usize, &Value)> {
        let stalled = j::array(self.schedule(), "stalled");
        j::array(&self.data, "cards")
            .iter()
            .enumerate()
            .filter(move |(_, card)| match filter {
                Filter::Attention => {
                    card["lane"] == "review"
                        || j::int(card, "approvals", 0) > 0
                        || stalled.contains(&card["id"])
                }
                Filter::Conflicts => !j::array(card, "conflicts").is_empty(),
            })
    }

    fn summary(&self, body: &mut Body) {
        body.note(&self.location, false);
        body.y += desk::pair(
            body.ui,
            body.cx,
            rect(body.x, body.y, body.w, 0.),
            body.interactive,
            [
                ("reload", "refresh-cw", &tr("missions.refresh")),
                ("missions", "columns-3", &tr("desk.missions")),
            ],
        );
        let cards = j::array(&self.data, "cards");
        if cards.is_empty() {
            body.note(&tr("missions.empty"), false);
            return;
        }
        let goal = j::text(&self.data, "goal");
        if !goal.is_empty() {
            body.note(goal, false);
        }
        let schedule = self.schedule();
        let waves = j::array(schedule, "waves");
        let count = j::int(schedule, "count", 0) as usize;
        let stalled = j::array(schedule, "stalled").len();
        let review = cards.iter().filter(|card| card["lane"] == "review").count();
        let done = cards.iter().filter(|card| card["lane"] == "done").count();
        body.note(
            &tr_args(
                "simulation.progress",
                &[
                    ("done", &done.to_string()),
                    ("total", &cards.len().to_string()),
                    ("active", &self.data["active"].to_string()),
                    ("review", &review.to_string()),
                ],
            ),
            false,
        );
        if done == cards.len() {
            body.note(&label("done"), false);
            return;
        }
        let attention = self.filtered(Filter::Attention).count();
        let conflicts = self.filtered(Filter::Conflicts).count();
        if conflicts > 0 {
            body.action(
                "conflicts",
                "files",
                &tr_args("simulation.shared", &[("count", &conflicts.to_string())]),
            );
        }
        if attention > 0 {
            body.action(
                "attention",
                "list",
                &tr_args("simulation.attention", &[("count", &attention.to_string())]),
            );
        }
        if stalled != 0 {
            body.note(
                &tr_args("simulation.stalled", &[("count", &stalled.to_string())]),
                true,
            );
        } else {
            body.note(&label("finish"), false);
        }
        body.action(
            "compare",
            "sliders-horizontal",
            &tr_args(
                "simulation.choice",
                &[
                    ("board", &self.data["limit"].to_string()),
                    ("choice", &schedule["limit"].to_string()),
                ],
            ),
        );
        body.note(
            &tr_args(
                "simulation.effective",
                &[
                    ("parallel", &schedule["parallel"].to_string()),
                    ("mixed", &schedule["mixed"].to_string()),
                    ("slots", &schedule["ompSlots"].to_string()),
                ],
            ),
            false,
        );
        if count > 0 {
            body.note(
                &tr_args(
                    "simulation.forecast",
                    &[
                        ("count", &count.to_string()),
                        ("waves", &waves.len().to_string()),
                    ],
                ),
                false,
            );
            body.note(&metrics(schedule, Some(count)), false);
            body.note(&label("assumptions"), false);
            body.divider();
            if self.offset > 0 {
                body.action("prev", "chevron-left", &tr("routing.prev"));
            }
            for (i, wave) in waves.iter().enumerate().skip(self.offset).take(PAGE) {
                let jobs = j::array(wave, "ids");
                body.action(
                    &format!("wave:{i}"),
                    "columns-3",
                    &tr_args(
                        "simulation.wave",
                        &[("wave", &(i + 1).to_string()), ("ids", &ids(jobs))],
                    ),
                );
                slots(
                    body,
                    jobs.len(),
                    j::int(schedule, "limit", 1).max(1) as usize,
                );
                body.note(&metrics(wave, Some(jobs.len())), false);
            }
            if self.offset + PAGE < waves.len() {
                body.action("next", "chevron-right", &tr("routing.next"));
            }
        }
        body.note(&label("history"), false);
    }

    fn compare(&self, body: &mut Body) {
        let limits = &self.data["limits"];
        let cap = |key: &str| {
            if limits[key] == 0 {
                label("noCap")
            } else {
                limits[key].to_string()
            }
        };
        body.note(&label("unchanged"), false);
        body.note(
            &tr_args(
                "simulation.limits",
                &[
                    ("project", &cap("project")),
                    ("team", &cap("team")),
                    ("profile", &cap("profile")),
                    ("external", &limits["external"].to_string()),
                ],
            ),
            false,
        );
        if j::int(&self.data, "active", 0) > 1 {
            body.note(&label("minimum"), false);
        }
        for (i, schedule) in j::array(&self.data, "scenarios").iter().enumerate() {
            let count = j::int(schedule, "count", 0) as usize;
            let time = metric(&schedule["estimate"], "ms", Some(count));
            let mut text = tr_args(
                "simulation.option",
                &[
                    ("limit", &schedule["limit"].to_string()),
                    ("waves", &j::array(schedule, "waves").len().to_string()),
                    ("time", &time),
                ],
            );
            if schedule["limit"] == self.data["limit"] {
                text.push_str(&label("saved"));
            }
            body.action(
                &format!("choose:{i}"),
                if self.choice == i { "check" } else { "circle" },
                &text,
            );
        }
        body.note(&label("assumptions"), false);
    }

    fn clash(&self, body: &mut Body, card: &Value, clash: &Value) {
        if let Some((_, peer)) = self.card(&clash["id"]) {
            let here = &card["scopes"][j::int(clash, "here", 0) as usize];
            let there = &peer["scopes"][j::int(clash, "there", 0) as usize];
            body.note(
                &format!(
                    "{} ↔ #{} · {} · {}",
                    here.as_str().unwrap_or_default(),
                    peer["id"],
                    j::text(peer, "cwd"),
                    there.as_str().unwrap_or_default()
                ),
                false,
            );
        }
    }

    fn card_row(&self, body: &mut Body, i: usize, card: &Value) {
        body.action(&format!("card:{i}"), "chevron-right", &title(card));
        let mut detail = status(card);
        if j::array(self.schedule(), "stalled").contains(&card["id"]) && card["gate"].is_null() {
            detail = tr("missions.waiting");
        }
        if !j::array(card, "conflicts").is_empty() {
            detail.push_str(&tr("missions.overlap"));
        }
        body.note(&detail, false);
    }

    fn list(&self, body: &mut Body, list: List) {
        match list {
            List::Wave(i) => {
                let wave = &self.schedule()["waves"][i];
                let jobs = j::array(wave, "ids");
                body.note(&metrics(wave, Some(jobs.len())), false);
                body.note(&label("parallelHint"), false);
                for id in jobs {
                    if let Some((i, card)) = self.card(id) {
                        self.card_row(body, i, card);
                    }
                }
            }
            List::Filter(filter, start) => {
                if start > 0 {
                    body.action("prev", "chevron-left", &tr("routing.prev"));
                }
                let mut rows = self.filtered(filter).skip(start);
                for (i, card) in rows.by_ref().take(PAGE) {
                    self.card_row(body, i, card);
                    if filter == Filter::Conflicts
                        && let Some(clash) = j::array(card, "conflicts").first()
                    {
                        self.clash(body, card, clash);
                    }
                }
                if rows.next().is_some() {
                    body.action("next", "chevron-right", &tr("routing.next"));
                }
            }
        }
        body.action("missions", "columns-3", &tr("desk.missions"));
    }

    fn detail(&self, body: &mut Body, i: usize) {
        let card = &self.data["cards"][i];
        body.note(
            &format!(
                "{}\n{}\n{} · {}",
                title(card),
                j::text(card, "cwd"),
                j::text(card, "provider"),
                j::text(card, "model")
            ),
            false,
        );
        let stalled = j::array(self.schedule(), "stalled");
        if stalled.contains(&card["id"]) && card["gate"].is_null() {
            body.note(&tr("missions.waiting"), false);
        } else {
            body.note(&status(card), false);
        }
        if card["lane"] == "running" {
            let elapsed = duration(card["elapsed"].as_f64().unwrap_or_default());
            body.note(
                &tr_args(
                    "simulation.attempt",
                    &[
                        ("n", &card["tries"].to_string()),
                        ("time", &elapsed),
                        ("approvals", &card["approvals"].to_string()),
                    ],
                ),
                false,
            );
            if let Some(actual) = card["reported"].as_str()
                && card["model"] != actual
            {
                body.note(&tr_args("missions.actual", &[("model", actual)]), false);
            }
        } else if card["lane"] == "blocked"
            && let Some(outcome) = card["outcome"].as_str()
        {
            body.note(&tr(&format!("missions.outcome.{outcome}")), false);
        }
        if !stalled.contains(&card["id"]) && card["lane"] != "review" {
            body.note(&metrics(card, None), false);
            body.note(&label("sampleHint"), false);
        }
        body.divider();
        let deps = j::array(card, "depends");
        if !deps.is_empty() {
            body.note(&tr("missions.prerequisites"), false);
            for id in deps {
                if let Some((_, peer)) = self.card(id) {
                    let blocked = stalled.contains(id);
                    let state = if blocked && peer["gate"].is_null() {
                        tr("missions.waiting")
                    } else {
                        status(peer)
                    };
                    body.note(&format!("{} · {state}", title(peer)), blocked);
                }
            }
        }
        let scopes = j::array(card, "scopes");
        if scopes.is_empty() {
            body.note(&tr("missions.readOnly"), false);
        } else {
            body.note(
                &label(if card["omp"] == true {
                    "exact"
                } else {
                    "guidance"
                }),
                false,
            );
            for scope in scopes.iter().filter_map(Value::as_str) {
                body.note(scope, false);
            }
        }
        let clashes = j::array(card, "conflicts");
        if !clashes.is_empty() {
            body.note(&label("conflicts"), false);
            for clash in clashes {
                self.clash(body, card, clash);
            }
        }
        body.action("missions", "columns-3", &tr("desk.missions"));
    }
}

impl Sheet for Simulation {
    fn title(&self) -> String {
        match self.page {
            Page::Schedule => desk::label("simulation"),
            Page::Compare => label("compare"),
            Page::List(List::Filter(Filter::Attention, _)) => label("actions"),
            Page::List(List::Filter(Filter::Conflicts, _)) => tr("missions.scopes"),
            Page::List(List::Wave(i)) => {
                tr_args("simulation.waveTitle", &[("wave", &(i + 1).to_string())])
            }
            Page::Card(..) => tr("missions.card"),
        }
    }
    fn can_go_back(&self) -> bool {
        self.page != Page::Schedule
    }
    fn max_width(&self) -> f64 {
        620.
    }
    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        _scope: &mut Scope,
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
        if self.pending {
            body.note(&tr("missions.pending"), false);
        } else if let Some(error) = &self.error {
            body.note(error, true);
            body.action("reload", "refresh-cw", &tr("missions.refresh"));
        } else {
            match self.page {
                Page::Schedule => self.summary(&mut body),
                Page::Compare => self.compare(&mut body),
                Page::List(list) => self.list(&mut body, list),
                Page::Card(_, i) => self.detail(&mut body, i),
            }
        }
        body.y - y
    }
    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|s| s.parse::<usize>().ok())
        };
        match id {
            "sheet:back" => {
                self.page = match self.page {
                    Page::Card(list, _) => Page::List(list),
                    _ => Page::Schedule,
                }
            }
            "reload" => self.reload(ops),
            "missions" => {
                if self.owns(ops) {
                    desk::launch(ops, self.target.clone(), "missions");
                    return SheetFlow::Close;
                }
                self.error = Some(tr("work.unavailable"));
            }
            "compare" => self.page = Page::Compare,
            "attention" => self.page = Page::List(List::Filter(Filter::Attention, 0)),
            "conflicts" => self.page = Page::List(List::Filter(Filter::Conflicts, 0)),
            "prev" | "next" => {
                let advance = |n: usize| {
                    if id == "prev" {
                        n.saturating_sub(PAGE)
                    } else {
                        n + PAGE
                    }
                };
                match self.page {
                    Page::Schedule => self.offset = advance(self.offset),
                    Page::List(List::Filter(filter, n)) => {
                        self.page = Page::List(List::Filter(filter, advance(n)))
                    }
                    _ => {}
                }
            }
            _ => {
                if let Some(i) = index("choose:")
                    && i < j::array(&self.data, "scenarios").len()
                {
                    self.choice = i;
                    self.offset = 0;
                    self.page = Page::Schedule;
                } else if let Some(i) = index("wave:")
                    && i < j::array(self.schedule(), "waves").len()
                {
                    self.page = Page::List(List::Wave(i));
                } else if let Some(i) = index("card:")
                    && let Page::List(list) = self.page
                    && i < j::array(&self.data, "cards").len()
                {
                    self.page = Page::Card(list, i);
                }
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
        if tag != "preview" || !self.pending {
            return SheetFlow::Stay;
        }
        self.pending = false;
        match desk::result(ops, &self.target, result) {
            Ok(data) if self.owns(ops) && data["projectId"] == self.project => {
                if let Some(choice) = j::array(data, "scenarios")
                    .iter()
                    .position(|s| s["limit"] == data["limit"])
                {
                    self.data = data.clone();
                    self.choice = choice;
                    self.offset = 0;
                } else {
                    self.error = Some(tr("work.unavailable"));
                }
            }
            Ok(_) => self.error = Some(tr("work.unavailable")),
            Err(error) => self.error = Some(error),
        }
        SheetFlow::Stay
    }
}
