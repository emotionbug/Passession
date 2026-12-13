//! Project model comparison. Only a reviewed proposal can replace a session
//! model or the model on an unqueued mission; neither action submits work.
use super::{ConfirmSheet, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox, workflows::Body};
use crate::{
    common::{PanelTarget, UiContext, json as j, tr, tr_args},
    shell::{PaseoShell, ui::Ui},
};
use makepad_widgets::{Cx, Cx2d, Scope};
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE: usize = 8;
const KINDS: [&str; 9] = [
    "all",
    "mission",
    "session",
    "decision",
    "lead",
    "explore",
    "implement",
    "review",
    "verify",
];
fn type_name(kind: &str) -> String {
    match kind {
        "all" | "mission" | "session" | "decision" => label(&format!("kind.{kind}")),
        _ => tr(&format!("teams.roles.{kind}")),
    }
}

fn label(key: &str) -> String {
    tr(&format!("models.{key}"))
}
fn unknown() -> String {
    tr("teams.unknown")
}

// Sheet text is plain, not markup. Keep each provider-supplied identifier on
// one line and make directional overrides visible in the confirmation too.
fn plain(value: &str) -> String {
    let mut text = String::with_capacity(value.len().min(512));
    for c in value.chars().take(512) {
        if c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
            text.extend(c.escape_unicode());
        } else {
            text.push(c);
        }
    }
    text
}

fn name(value: &Value) -> String {
    value.as_str().map(plain).unwrap_or_else(unknown)
}
fn number(value: &Value) -> String {
    value
        .as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(unknown)
}
fn cost(value: &Value) -> String {
    value
        .as_f64()
        .map(|n| {
            if n > 0. && n < 0.0001 {
                "<$0.0001".into()
            } else {
                format!("${n:.4}")
            }
        })
        .unwrap_or_else(unknown)
}
fn seconds(ms: Option<u64>) -> String {
    ms.map(|n| format!("{:.1}", n as f64 / 1_000.))
        .unwrap_or_else(unknown)
}
fn quota(row: &Value) -> String {
    let percent = row["left"]
        .as_u64()
        .map(|p| format!("{p}%"))
        .unwrap_or_else(unknown);
    tr_args("models.remaining", &[("left", &percent)])
}
fn title(row: &Value) -> String {
    format!("{} · {}", name(&row["provider"]), name(&row["model"]))
}
fn card_title(row: &Value) -> String {
    format!("#{} · {}", number(&row["id"]), name(&row["title"]))
}

fn success(stats: &Value) -> Option<u64> {
    let n = stats["completed"].as_u64()?;
    let denominator = n.checked_add(stats["failed"].as_u64()?)?;
    n.checked_mul(100)?.checked_div(denominator)
}

fn summary(stats: &Value) -> String {
    let rate = success(stats)
        .map(|n| format!("{n}%"))
        .unwrap_or_else(unknown);
    tr_args(
        "models.summary",
        &[
            ("rate", &rate),
            ("ok", &number(&stats["completed"])),
            ("fail", &number(&stats["failed"])),
            ("retries", &number(&stats["retries"])),
        ],
    )
}

fn measurements(row: &Value) -> String {
    tr_args(
        "models.measurements",
        &[
            ("seconds", &seconds(row["ms"].as_u64())),
            ("tokens", &number(&row["tokens"])),
            ("usd", &cost(&row["usd"])),
        ],
    )
}

fn detail(body: &mut Body, stats: &Value) {
    body.note(&summary(stats), false);
    body.note(&measurements(stats), false);
    let mean = stats["ms"]
        .as_u64()
        .zip(stats["timeSamples"].as_u64())
        .and_then(|(n, d)| n.checked_div(d));
    body.note(
        &tr_args(
            "models.coverage",
            &[
                ("mean", &seconds(mean)),
                ("total", &number(&stats["samples"])),
                ("times", &number(&stats["timeSamples"])),
                ("tokens", &number(&stats["tokenSamples"])),
                ("costs", &number(&stats["costSamples"])),
            ],
        ),
        false,
    );
    if stats["retryUsd"].is_number() {
        body.note(
            &tr_args("models.retryCost", &[("cost", &cost(&stats["retryUsd"]))]),
            false,
        );
    }
}

fn candidate(choice: &Value) -> String {
    format!(
        "{} · {} · {}",
        name(&choice["model"]),
        label(&format!("source.{}", j::text(choice, "source"))),
        quota(choice)
    )
}

fn offer(body: &mut Body, row: &Value) {
    let Some(reason) = row["reason"].as_str() else {
        return;
    };
    body.note(&label(&format!("reason.{reason}")), true);
    if let Some(reset) = row["reset"].as_str() {
        body.note(&tr_args("models.reset", &[("time", &plain(reset))]), false);
    }
    let choices = j::array(row, "choices");
    if row["busy"] == true {
        body.note(&label("busy"), false);
    } else if choices.is_empty() && reason != "account" {
        body.note(&label("noChoices"), false);
    }
    for (index, choice) in choices.iter().enumerate() {
        body.action(
            &format!("choose:{index}"),
            "arrow-right",
            &candidate(choice),
        );
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Filter,
    Models(usize),
    Model(usize, usize),
    Cards(usize),
    Card(usize, Option<usize>),
}
struct Models {
    target: PanelTarget,
    project: String,
    provider: String,
    host: String,
    page: Page,
    filter: &'static str,
    data: Value,
    pending: bool,
    error: Option<String>,
    reviewed: Option<Value>,
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, agent)) = inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(project) = desk::project(host, &target).filter(|_| host.supports("agentStudio"))
    else {
        ui.toast(tr("desk.update"), true);
        return;
    };
    let mut sheet = Models {
        target,
        project: project.into(),
        provider: j::text(agent, "provider").into(),
        host: host.display_label(),
        page: Page::Home,
        data: Value::Null,
        pending: false,
        error: None,
        reviewed: None,
        filter: "all",
    };
    let mut ops = SheetOps::new(ui);
    sheet.reload(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

impl Models {
    fn owns(&self, ops: &SheetOps) -> bool {
        inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, agent)| {
            host.supports("agentStudio")
                && desk::project(host, &self.target) == Some(self.project.as_str())
                && agent["provider"] == self.provider
        })
    }
    fn reload(&mut self, ops: &mut SheetOps) {
        self.page = Page::Home;
        self.filter = "all";
        self.error = None;
        self.reviewed = None;
        self.data = Value::Null;
        self.pending = self.owns(ops)
            && desk::request(
                ops,
                &self.target,
                "models",
                json!({"action":"load"}),
                "load",
            );
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn home(&self, body: &mut Body) {
        body.note(
            &format!(
                "{} · {}\n{}",
                plain(&self.host),
                plain(&self.target.cwd),
                title(&self.data)
            ),
            false,
        );
        let current = &self.data["current"];
        let status = j::text(&self.data, "status");
        let mut note = label(&format!("status.{status}"));
        if status == "active" {
            note.push_str(&format!(" · {}", quota(current)));
        }
        body.note(&note, false);
        offer(body, current);
        for (i, card) in j::array(&self.data, "cards")
            .iter()
            .enumerate()
            .filter(|(_, t)| t["offer"]["reason"].is_string())
            .take(4)
        {
            body.action(
                &format!("card:{i}"),
                "activity",
                &format!(
                    "{} · {}",
                    card_title(card),
                    label(&format!("reason.{}", j::text(&card["offer"], "reason")))
                ),
            );
        }
        body.divider();
        body.action("models", "activity", &label("compare"));
        body.action("cards", "history", &label("cards"));
        body.note(&label("scope"), false);
        if self.data["partial"] == true {
            body.note(&label("partial"), false);
        }
        body.divider();
        if self.data["family"] == "omp" {
            body.action("routing", "waypoints", &desk::label("routing"));
            body.action("rules", "settings-2", &desk::label("rules"));
        }
        body.action("missions", "columns-3", &desk::label("missions"));
    }
    fn list(&self, body: &mut Body, start: usize, cards: bool) {
        let rows = j::array(&self.data, if cards { "cards" } else { "metrics" });
        if rows.is_empty() {
            body.note(
                &label(if cards { "emptyCards" } else { "emptyModels" }),
                false,
            );
            return;
        }
        if !cards {
            body.action("filter", "sliders-horizontal", &type_name(self.filter));
        }
        if start > 0 {
            body.action("prev", "chevron-left", &tr("routing.prev"));
        }
        let prefix = if cards { "card" } else { "model" };
        let mut visible = rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                let stats = if cards || self.filter == "all" {
                    &row["stats"]
                } else {
                    &row["kinds"][self.filter]
                };
                stats.is_object().then_some((i, row, stats))
            })
            .skip(start);
        for (i, row, stats) in visible.by_ref().take(PAGE) {
            let text = if cards { card_title(row) } else { title(row) };
            body.action(
                &format!("{prefix}:{i}"),
                if row["offer"].is_object() {
                    "activity"
                } else {
                    "chevron-right"
                },
                &text,
            );
            body.note(&summary(stats), false);
            body.note(&measurements(stats), false);
        }
        if visible.next().is_some() {
            body.action("next", "chevron-right", &tr("routing.next"));
        }
    }
    fn model(&self, body: &mut Body, index: usize) {
        let row = &self.data["metrics"][index];
        body.note(&title(row), false);
        detail(body, &row["stats"]);
        if let Some(kinds) = row["kinds"].as_object() {
            for (kind, stats) in kinds {
                body.divider();
                body.note(&type_name(kind), false);
                detail(body, stats);
            }
        }
    }
    fn card(&self, body: &mut Body, index: usize) {
        let row = &self.data["cards"][index];
        body.note(&card_title(row), false);
        body.note(
            &format!(
                "{} · {}",
                tr(&format!("missions.lane.{}", j::text(row, "lane"))),
                title(row)
            ),
            false,
        );
        offer(body, &row["offer"]);
        body.divider();
        let attempts = j::array(row, "attempts");
        if attempts.is_empty() {
            body.note(&label("notStarted"), false);
        } else {
            detail(body, &row["stats"]);
        }
        if row["omitted"].as_u64().is_some_and(|n| n > 0) {
            body.note(
                &tr_args("models.omitted", &[("count", &number(&row["omitted"]))]),
                true,
            );
        }
        for attempt in attempts.iter().rev() {
            body.divider();
            let at = attempt["startedAt"]
                .as_i64()
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_else(unknown);
            let outcome = tr(&format!("missions.outcome.{}", j::text(attempt, "outcome")));
            body.note(
                &format!("#{} · {at} · {outcome}", number(&attempt["ordinal"])),
                false,
            );
            body.note(&title(attempt), false);
            if attempt["mixed"] == true {
                body.note(&label("mixed"), false);
            }
            if attempt["reported"].is_null() || attempt["reported"] != attempt["selected"] {
                body.note(
                    &tr_args(
                        "models.requested",
                        &[("model", &name(&attempt["selected"]))],
                    ),
                    false,
                );
            }
            body.note(&measurements(attempt), false);
            if attempt["automatic"].as_u64().is_some_and(|n| n > 0) {
                body.note(
                    &tr_args("models.auto", &[("count", &number(&attempt["automatic"]))]),
                    false,
                );
            }
        }
        body.action("missions", "columns-3", &desk::label("missions"));
    }
    fn review(&mut self, ops: &SheetOps, index: usize) -> SheetFlow {
        let (action, offer, from, scope, id) = match self.page {
            Page::Home => (
                "switch",
                &self.data["current"],
                title(&self.data),
                label("session"),
                Value::Null,
            ),
            Page::Card(i, _) => {
                let card = &self.data["cards"][i];
                (
                    "reassign",
                    &card["offer"],
                    title(card),
                    card_title(card),
                    card["id"].clone(),
                )
            }
            _ => return SheetFlow::Stay,
        };
        let Some(choice) = j::array(offer, "choices").get(index) else {
            return SheetFlow::Stay;
        };
        let title = label(action);
        let message = format!(
            "{} · {}\n{scope}\n{from} · {}\n→ {}\n\n{}",
            plain(&self.host),
            plain(&self.target.cwd),
            quota(offer),
            candidate(choice),
            label(&format!("{action}Hint"))
        );
        self.reviewed = Some(
            json!({"action":action,"confirmed":true,"proposal":offer["proposal"],"model":choice["model"],"id":id}),
        );
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops, &title, &message, &title, false, "replace",
        )))
    }
}

impl Sheet for Models {
    fn title(&self) -> String {
        match self.page {
            Page::Home => desk::label("models"),
            Page::Cards(_) | Page::Card(..) => label("cards"),
            _ => label("compare"),
        }
    }
    fn can_go_back(&self) -> bool {
        !self.pending && self.page != Page::Home
    }
    fn max_width(&self) -> f64 {
        600.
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
        if let Some(error) = &self.error {
            body.note(error, true);
        }
        if self.pending {
            body.note(&tr("teams.pending"), false);
        } else {
            if self.page == Page::Home {
                body.action("reload", "refresh-cw", &label("refresh"));
            }
            if !self.data.is_null() {
                match self.page {
                    Page::Home => self.home(&mut body),
                    Page::Cards(i) => self.list(&mut body, i, true),
                    Page::Models(i) => self.list(&mut body, i, false),
                    Page::Card(i, _) => self.card(&mut body, i),
                    Page::Model(i, _) => self.model(&mut body, i),
                    Page::Filter => {
                        for kind in KINDS {
                            if kind == "all"
                                || j::array(&self.data, "metrics")
                                    .iter()
                                    .any(|row| row["kinds"][kind].is_object())
                            {
                                body.action(
                                    &format!("type:{kind}"),
                                    if self.filter == kind {
                                        "check"
                                    } else {
                                        "circle"
                                    },
                                    &type_name(kind),
                                );
                            }
                        }
                    }
                }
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
            "reload" => self.reload(ops),
            "sheet:back" => {
                self.page = match self.page {
                    Page::Card(_, Some(i)) => Page::Cards(i),
                    Page::Model(_, i) => Page::Models(i),
                    Page::Filter => Page::Models(0),
                    _ => Page::Home,
                }
            }
            "filter" => self.page = Page::Filter,
            "models" => self.page = Page::Models(0),
            "cards" => self.page = Page::Cards(0),
            "routing" | "rules" | "missions" => {
                let area = match id {
                    "routing" => "routing",
                    "rules" => "rules",
                    _ => "missions",
                };
                desk::launch(ops, self.target.clone(), area);
                return SheetFlow::Close;
            }
            "prev" | "next" => {
                let offset = |i: usize| {
                    if id == "prev" {
                        i.saturating_sub(PAGE)
                    } else {
                        i + PAGE
                    }
                };
                self.page = match self.page {
                    Page::Cards(i) => Page::Cards(offset(i)),
                    Page::Models(i) => Page::Models(offset(i)),
                    page => page,
                };
            }
            _ => {
                if let Some(i) = index("choose:") {
                    return self.review(ops, i);
                }
                if let Some(i) = index("card:") {
                    self.page = Page::Card(
                        i,
                        if let Page::Cards(start) = self.page {
                            Some(start)
                        } else {
                            None
                        },
                    );
                }
                if let Some(i) = index("model:")
                    && let Page::Models(start) = self.page
                {
                    self.page = Page::Model(i, start);
                }
                if let Some(kind) = id
                    .strip_prefix("type:")
                    .and_then(|name| KINDS.into_iter().find(|k| *k == name))
                {
                    self.filter = kind;
                    self.page = Page::Models(0);
                }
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
        if tag == "replace"
            && let Some(input) = self.reviewed.take()
            && value == true
            && !self.pending
        {
            self.pending =
                self.owns(ops) && desk::request(ops, &self.target, "models", input, "apply");
            self.page = Page::Home;
            self.data = Value::Null;
            if !self.pending {
                self.error = Some(tr("work.unavailable"));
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
        self.pending = false;
        match desk::result(ops, &self.target, result) {
            Err(error) if error == "Model switch not confirmed; refresh before continuing" => {
                self.error = Some(label("unconfirmed"))
            }
            Err(error) => self.error = Some(plain(&error)),
            Ok(data)
                if !self.owns(ops)
                    || data["projectId"] != self.project
                    || data["provider"] != self.provider =>
            {
                self.error = Some(tr("work.unavailable"))
            }
            Ok(data) if tag == "apply" && data["applied"] == true => {
                ops.toast(label("applied"), false);
                self.reload(ops);
            }
            Ok(data) if tag == "load" => self.data = data.clone(),
            Ok(_) => self.error = Some(tr("work.unavailable")),
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn success_excludes_incomplete_and_canceled_work() {
        assert_eq!(
            success(&json!({"completed":0,"failed":0,"samples":4})),
            None
        );
        assert_eq!(
            success(&json!({"completed":3,"failed":1,"samples":5})),
            Some(75)
        );
    }
    #[test]
    fn confirmation_cannot_be_reordered_or_grow_extra_lines() {
        let rendered = plain("svc/name\n\u{202e}other");
        assert!(!rendered.contains(['\n', '\u{202e}']));
        assert!(rendered.starts_with("svc/name"));
    }
}
