//! Session-scoped comparisons, read-only debates, independent review and Goal Mode.

use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

use super::handoff::{Destination, destinations};
use super::workflows::Body;
use super::{ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, desk, inbox};
use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect, json as j, tr, tr_args};
use crate::shell::{PaseoShell, response_message, ui::Ui};

const MODES: [&str; 5] = ["compare", "debate", "build", "review", "goal"];

pub(crate) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut ops = SheetOps::new(ui);
    let mut sheet = Decisions::new(desk::location(ui, &target), target);
    sheet.request(&mut ops, json!({"action":"get"}), false);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

struct Decisions {
    location: String,
    target: PanelTarget,
    data: Value,
    mode: Option<&'static str>,
    studio: bool,
    expanded: Option<usize>,
    prompt: Field,
    criteria: Field,
    cost_limit: Field,
    limit: usize,
    automatic: bool,
    choices: Vec<Destination>,
    selecting: Option<usize>,
    selected: [Option<usize>; 2],
    search: Field,
    query: String,
    catalog_pending: bool,
    pending: bool,
    confirmation: Option<Value>,
    error: Option<String>,
    poll: Option<Timer>,
    refresh: bool,
    generation: u64,
}

fn label(key: &str) -> String {
    tr(&format!("decisions.{key}"))
}

fn stage_label(step: &Value) -> String {
    label(match j::text(step, "code") {
        "A1" => "debateA1",
        "B1" => "debateB1",
        "A2" => "debateA2",
        "B2" => "debateB2",
        _ => "debateS",
    })
}

fn debate_preview(settings: &Value, retry: bool) -> String {
    let mut message = label(if retry {
        "debateRetry"
    } else {
        "debateConfirm"
    });
    for (index, model) in j::array(settings, "models").iter().enumerate() {
        message.push_str(&format!(
            "\n{} · {} · {}",
            label(if index == 0 { "debateA" } else { "debateB" }),
            j::text(model, "provider"),
            j::text(model, "model")
        ));
    }
    if retry {
        let debate = &settings["debate"];
        let next = debate["completed"].as_u64().unwrap_or_default() as usize;
        if let Some(step) = j::array(debate, "steps").get(next) {
            message.push_str(&format!(
                "\n{}",
                tr_args("decisions.debateResume", &[("stage", &stage_label(step))])
            ));
        }
        if let Some(usd) = settings["estimatedCostUsd"].as_f64() {
            message.push_str(&format!(
                "\n{}",
                tr_args("decisions.costEstimate", &[("usd", &format!("{usd:.6}"))])
            ));
        }
    }
    message.push_str("\n\n");
    message.push_str(&limit_label(&settings["costLimitUsd"]));
    message.push('\n');
    message.push_str(&label("costInfo"));
    message
}

fn model_label(choice: &Destination) -> String {
    format!(
        "{} · {} · {}",
        choice.provider_label, choice.label, choice.model
    )
}

fn distinct(a: &str, b: &str) -> bool {
    let (Some(a), Some(b)) = (a.rsplit('/').next(), b.rsplit('/').next()) else {
        return false;
    };
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && !b.is_empty() && !a.eq_ignore_ascii_case(b)
}

fn cost_limit(input: &str) -> Result<Option<f64>, String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    if !input.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || input
            .split_once('.')
            .is_some_and(|(_, cents)| cents.len() > 2)
    {
        return Err(label("costError"));
    }
    input
        .parse::<f64>()
        .ok()
        .filter(|n| (0.01..=1_000_000.0).contains(n))
        .map(Some)
        .ok_or_else(|| label("costError"))
}

fn limit_label(limit: &Value) -> String {
    match limit.as_f64() {
        Some(usd) => tr_args("decisions.costCap", &[("usd", &format!("{usd:.2}"))]),
        None => label("noCostCap"),
    }
}

impl Decisions {
    fn new(location: String, target: PanelTarget) -> Self {
        Self {
            location,
            target,
            data: Value::Null,
            mode: None,
            studio: false,
            expanded: None,
            prompt: Field::new("", "").multiline(),
            criteria: Field::new("", &label("example")).multiline(),
            cost_limit: Field::new("", ""),
            limit: 3,
            automatic: false,
            choices: vec![],
            selecting: None,
            selected: [None, None],
            search: Field::new("", &tr("modelSelector.searchAllPlaceholder")),
            query: String::new(),
            catalog_pending: false,
            pending: false,
            confirmation: None,
            error: None,
            poll: None,
            refresh: false,
            generation: 0,
        }
    }

    fn mode_available(&self, mode: &str) -> bool {
        match mode {
            "review" => self.data["sourceTurn"].is_string(),
            "debate" => self.studio && self.data["debateProviders"].is_array(),
            _ => true,
        }
    }

    fn count(&self) -> usize {
        if matches!(self.mode, Some("compare" | "build" | "debate")) {
            2
        } else {
            1
        }
    }

    fn model(&self, slot: usize) -> Option<&Destination> {
        self.selected[slot].and_then(|i| self.choices.get(i))
    }

    fn suggest(&mut self) {
        let author = j::text(&self.data, "sourceModel");
        let review = self.mode == Some("review");
        let choose = |other: Option<&str>| {
            let mut models = self
                .choices
                .iter()
                .enumerate()
                .filter(|(_, c)| other.is_none_or(|name| distinct(name, &c.model)));
            let (first, provider) = models.next()?;
            if provider.is_default {
                return Some(first);
            }
            Some(
                models
                    .find(|(_, c)| c.provider == provider.provider && c.is_default)
                    .map_or(first, |(i, _)| i),
            )
        };
        self.selected[0] = choose(review.then_some(author));
        self.selected[1] = self.selected[0].and_then(|i| choose(Some(&self.choices[i].model)));
    }

    fn selectable(&self, slot: usize, choice: &Destination) -> bool {
        if self.mode == Some("review") {
            return distinct(j::text(&self.data, "sourceModel"), &choice.model);
        }
        slot == 0
            || self
                .model(0)
                .is_none_or(|m| distinct(&m.model, &choice.model))
    }

    fn select_model(&mut self, slot: usize, index: usize) {
        if !self.selectable(slot, &self.choices[index]) {
            self.error = Some(label("different"));
            return;
        }
        self.selected[slot] = Some(index);
        // Changing the author must not silently choose a new reviewer.
        if slot == 0 && self.count() == 2 && self.model(1).is_some_and(|m| !self.selectable(1, m)) {
            self.selected[1] = None;
        }
        self.error = None;
    }

    fn load_models(&mut self, ops: &mut SheetOps) {
        if self.catalog_pending {
            return;
        }
        self.catalog_pending = true;
        self.error = None;
        ops.request(
            &self.target.server_id,
            json!({"type":"get_providers_snapshot_request", "cwd":self.target.cwd}),
            "get_providers_snapshot_response",
            "catalog",
        );
    }

    fn catalog(&mut self, payload: &Value) {
        self.choices = destinations(payload);
        let debate = self.mode == Some("debate");
        let providers = j::array(
            &self.data,
            if debate {
                "debateProviders"
            } else {
                "providers"
            },
        );
        let rank =
            |choice: &Destination| providers.iter().position(|p| p == choice.provider.as_str());
        self.choices.retain(|choice| rank(choice).is_some());
        if debate {
            // Include custom OMP providers alongside the built-in one.
            self.choices.sort_by_key(rank);
        }
        self.suggest();
    }

    fn plan(&self) -> Result<Value, String> {
        let mode = self.mode.ok_or_else(|| tr("work.unavailable"))?;
        if !self.mode_available(mode) {
            return Err(tr("desk.update"));
        }
        let prompt = self.prompt.text();
        if prompt.trim().is_empty() || prompt.len() > 8192 {
            return Err(label("promptError"));
        }
        let mut models = Vec::with_capacity(self.count());
        for slot in 0..self.count() {
            let choice = self.model(slot).ok_or_else(|| tr("handoff.noModels"))?;
            models.push(json!({"provider":choice.provider,"model":choice.model}));
        }
        if models.len() == 2
            && !distinct(j::text(&models[0], "model"), j::text(&models[1], "model"))
        {
            return Err(label("different"));
        }
        let mut plan = json!({"mode":mode, "prompt":prompt.trim(), "models":models});
        if let Some(limit) = cost_limit(&self.cost_limit.text())? {
            if self.data["supportsCostLimit"] != true {
                return Err(tr("desk.update"));
            }
            plan["costLimitUsd"] = json!(limit);
        }
        if mode == "review" {
            if !self.data["sourceTurn"].is_string()
                || !distinct(
                    j::text(&self.data, "sourceModel"),
                    j::text(&plan["models"][0], "model"),
                )
            {
                return Err(label("different"));
            }
            plan["sourceTurn"] = self.data["sourceTurn"].clone();
        }
        if mode == "goal" {
            let input = self.criteria.text();
            let criteria: Vec<_> = input
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !(1..=6).contains(&criteria.len()) || criteria.iter().any(|s| s.len() > 320) {
                return Err(label("criteriaError"));
            }
            plan["criteria"] = json!(criteria);
            plan["limit"] = json!(self.limit);
            plan["automatic"] = json!(self.automatic);
        }
        Ok(plan)
    }

    fn request(&mut self, ops: &mut SheetOps, input: Value, background: bool) {
        if self.pending {
            return;
        }
        let debate = input["plan"]["mode"] == "debate"
            || (input["action"] == "retry" && self.data["run"]["mode"] == "debate");
        if debate
            && !inbox::session_owner(&ops.state, &self.target)
                .is_some_and(|(host, _)| host.supports("agentStudio"))
        {
            self.error = Some(tr("desk.update"));
            return;
        }
        self.generation += 1;
        let tag = format!("{}:{}", j::text(&input, "action"), self.generation);
        if desk::request(ops, &self.target, "decisions", input, &tag) {
            self.pending = !background;
            self.error = None;
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn stop_poll(&mut self, cx: &mut Cx) {
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
        self.refresh = false;
    }

    fn picker(&mut self, b: &mut Body<'_, '_, '_, '_>, scope: &mut Scope, slot: usize) {
        b.field(scope, &mut self.search, &label("find"), false);
        let mut matches = self
            .choices
            .iter()
            .enumerate()
            .filter(|(_, c)| self.selectable(slot, c))
            .filter(|(_, c)| {
                self.query.is_empty()
                    || [&c.provider_label, &c.model, &c.label]
                        .iter()
                        .any(|name| name.to_lowercase().contains(&self.query))
            })
            .peekable();
        if matches.peek().is_none() {
            b.note(&tr("handoff.noModels"), false)
        }
        for (i, c) in matches.by_ref().take(32) {
            let icon = if self.selected[slot] == Some(i) {
                "check"
            } else {
                "bot"
            };
            b.action(&format!("model:{i}"), icon, &model_label(c));
        }
        if matches.next().is_some() {
            b.note(&tr("handoff.searchMore"), false)
        }
    }

    fn form(&mut self, b: &mut Body<'_, '_, '_, '_>, scope: &mut Scope, mode: &str) {
        b.note(&label(&format!("{mode}Info")), false);
        if mode == "review" {
            b.note(
                &format!(
                    "{} · {}",
                    tr("reviewCenter.author"),
                    j::text(&self.data, "sourceModel")
                ),
                false,
            );
        }
        if self.catalog_pending {
            b.note(&tr("work.loading"), false);
        } else if self.choices.is_empty() {
            b.note(&tr("handoff.noModels"), true);
            b.action("reload", "refresh-cw", &tr("reviewCenter.refresh"));
        } else {
            for i in 0..self.count() {
                let title = match (mode, i) {
                    ("debate", 0) => label("debateA"),
                    ("debate", _) => label("debateB"),
                    ("build", 0) => tr("reviewCenter.author"),
                    ("build", 1) | ("review", _) => tr("reviewCenter.reviewer"),
                    _ => format!("{} {}", label("model"), i + 1),
                };
                b.action(&format!("choose:{i}"), "bot", &title);
                let name = self
                    .model(i)
                    .map(model_label)
                    .unwrap_or_else(|| label("different"));
                b.note(&name, self.model(i).is_none());
            }
        }
        b.field(
            scope,
            &mut self.prompt,
            &label(if mode == "review" { "focus" } else { "prompt" }),
            true,
        );
        if mode == "goal" {
            b.field(scope, &mut self.criteria, &label("criteria"), true);
            b.note(&label("checks"), false);
            b.action(
                "limit",
                "repeat",
                &tr_args("decisions.limit", &[("count", &self.limit.to_string())]),
            );
            let (icon, key) = if self.automatic {
                ("check", "automatic")
            } else {
                ("pause", "supervised")
            };
            b.action("automatic", icon, &label(key));
        }
        if self.data["supportsCostLimit"] == true {
            b.field(scope, &mut self.cost_limit, &label("costLimit"), false);
            b.note(&label("costInfo"), false);
        } else {
            b.note(&tr("desk.update"), true);
        }
        b.note(
            &label(if mode == "debate" {
                "debateScope"
            } else {
                "scope"
            }),
            false,
        );
        if !self.pending && !self.catalog_pending && !self.choices.is_empty() {
            if mode == "debate" && self.model(1).is_none() {
                b.note(&label("debatePair"), true);
            } else {
                b.action("start", "play", &label("start"));
            }
        }
    }

    fn attempt(&self, b: &mut Body<'_, '_, '_, '_>, attempt: &Value, index: usize) {
        let run = &self.data["run"];
        let slot = attempt["slot"].as_u64().unwrap_or_default() as usize;
        let debate = run["mode"] == "debate";
        let step = &run["debate"]["steps"][slot];
        let participant = step["participant"].as_u64().map_or(slot, |i| i as usize);
        let model = &run["models"][participant];
        let id = j::text(attempt, "agentId");
        let title = format!(
            "{} · {}",
            j::text(model, "provider"),
            j::text(model, "model")
        );
        let title = if debate {
            format!("{} · {title}", stage_label(step))
        } else if run["mode"] == "goal" {
            format!("{} · {title}", index + 1)
        } else {
            title
        };
        b.note(&title, false);
        if debate {
            if let Some(usd) = attempt["costUsd"].as_f64() {
                b.note(
                    &tr_args("decisions.debateCost", &[("usd", &format!("{usd:.6}"))]),
                    false,
                );
            }
            b.action(
                &format!("open:{id}"),
                "message-square",
                &format!("{} · {}", label("open"), stage_label(step)),
            );
        } else {
            b.action(&format!("open:{id}"), "message-square", &label("open"));
        }
        let outcome = &attempt["outcome"];
        if outcome.is_null() {
            if attempt["rejected"] == true {
                b.note(&label("debateRejected"), true);
            } else if attempt["failed"] == true || run["phase"] != "running" {
                b.note(&label("unfinished"), true);
            } else {
                b.note(
                    &label(if debate { "debateWaiting" } else { "approvals" }),
                    false,
                );
            }
            return;
        }
        if outcome["model"] != model["model"] {
            b.note(
                &tr_args(
                    "decisions.reported",
                    &[("model", j::text(outcome, "model"))],
                ),
                true,
            );
        }
        for (criterion, passed) in j::array(run, "criteria")
            .iter()
            .zip(j::array(outcome, "checks"))
        {
            let result = label(if passed == true { "met" } else { "unmet" });
            b.note(
                &format!("{result} · {}", criterion.as_str().unwrap_or_default()),
                passed != true,
            );
        }
        if debate {
            if step["code"] == "S" {
                return;
            }
            let expanded = self.expanded == Some(index);
            b.action(
                &format!("argument:{index}"),
                if expanded {
                    "chevron-up"
                } else {
                    "chevron-down"
                },
                &format!(
                    "{} · {}",
                    label(if expanded { "debateHide" } else { "debateShow" }),
                    stage_label(step)
                ),
            );
            if !expanded {
                return;
            }
        }
        b.note(j::text(outcome, "answer"), false);
    }

    fn summary(&self, b: &mut Body<'_, '_, '_, '_>) {
        let run = &self.data["run"];
        let phase = j::text(run, "phase");
        if !run.is_null() {
            let key = if self.data["stopping"] == true {
                "stopping"
            } else if phase == "exhausted" && run["budgetBlocked"] == true {
                "costStop"
            } else {
                phase
            };
            b.note(
                &format!("{} · {}", label(j::text(run, "mode")), label(key)),
                matches!(phase, "failed" | "stopFailed" | "interrupted" | "exhausted"),
            );
            if self.data["supportsCostLimit"] == true {
                b.note(&limit_label(&run["costLimitUsd"]), false);
                if !j::array(run, "attempts").is_empty() {
                    let estimate = match run["estimatedCostUsd"].as_f64() {
                        Some(usd) => {
                            tr_args("decisions.costEstimate", &[("usd", &format!("{usd:.6}"))])
                        }
                        None => label("costUnknown"),
                    };
                    b.note(&estimate, false);
                    if run["budgetBlocked"] == true
                        && matches!(phase, "failed" | "interrupted" | "canceled")
                    {
                        b.note(&label("costStop"), true);
                    }
                }
            }
            if run["mode"] == "debate" {
                let debate = &run["debate"];
                let steps = j::array(debate, "steps");
                let done = debate["completed"].as_u64().unwrap_or_default() as usize;
                let mut status = tr_args(
                    "decisions.debateProgress",
                    &[
                        ("done", &done.to_string()),
                        ("total", &steps.len().to_string()),
                    ],
                );
                if let Some(step) = steps.get(done) {
                    status.push_str(&format!(" · {}", stage_label(step)));
                }
                b.note(&status, false);
            }
            if run["mode"] == "goal" {
                b.note(
                    &format!(
                        "{} · {}/{}",
                        label(if run["automatic"] == true {
                            "automatic"
                        } else {
                            "supervised"
                        }),
                        j::array(run, "attempts").len(),
                        run["limit"]
                    ),
                    false,
                );
            }
        }
        if !self.pending {
            if phase == "paused" {
                b.action("continue", "play", &label("continue"))
            }
            if matches!(phase, "paused" | "running") && self.data["stopping"] != true {
                b.action("cancel", "square", &label("cancel"));
            }
            if run["canRetry"] == true && (run["mode"] != "debate" || self.mode_available("debate"))
            {
                b.action("retry", "refresh-cw", &label("retry"))
            }
            b.action("get", "refresh-cw", &tr("reviewCenter.refresh"));
            if !self.data.is_null() && !matches!(phase, "paused" | "running") {
                b.divider();
                for mode in MODES {
                    if !self.mode_available(mode) {
                        continue;
                    }
                    b.action(mode, "bot", &label(mode));
                }
            }
        }
        if run.is_null() {
            return;
        }
        b.divider();
        b.note(j::text(run, "prompt"), false);
        if run["mode"] == "debate" {
            let summary = &run["debate"]["summary"];
            if !summary.is_null() {
                for (key, field) in [
                    ("debateAnswer", "answer"),
                    ("debateEvidence", "evidence"),
                    ("debateDisagreements", "disagreements"),
                ] {
                    b.divider();
                    b.note(&label(key), false);
                    b.note(j::text(summary, field), false);
                }
            }
            b.note(&label("debateSources"), false);
        }
        let review = &run["review"];
        if !review.is_null() {
            b.note(
                &tr_args(
                    "decisions.evidence",
                    &[
                        ("model", j::text(review, "author")),
                        ("files", &review["files"].to_string()),
                        ("commands", &review["commands"].to_string()),
                    ],
                ),
                false,
            );
        }
        for criterion in j::array(run, "criteria") {
            b.note(criterion.as_str().unwrap_or_default(), false);
        }
        let attempts = j::array(run, "attempts");
        let wide = !b.ui.compact && b.w >= 640.0;
        if wide && run["mode"] == "compare" && attempts.len() == 2 {
            let (x, y, w) = (b.x, b.y, b.w);
            b.w = w * 0.5 - 4.0;
            self.attempt(b, &attempts[0], 0);
            let left = b.y;
            b.x += b.w + 8.0;
            b.y = y;
            self.attempt(b, &attempts[1], 1);
            b.x = x;
            b.w = w;
            b.y = b.y.max(left);
        } else {
            for (i, attempt) in attempts.iter().enumerate() {
                b.divider();
                self.attempt(b, attempt, i);
            }
        }
    }
}

impl Sheet for Decisions {
    fn title(&self) -> String {
        if self.selecting.is_some() {
            label("find")
        } else {
            self.mode.map(label).unwrap_or_else(|| tr("desk.decisions"))
        }
    }

    fn can_go_back(&self) -> bool {
        self.mode.is_some() && !self.pending
    }
    fn max_width(&self) -> f64 {
        880.0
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
            interactive: interactive && !self.pending,
        };
        if let Some(slot) = self.selecting {
            self.picker(&mut b, scope, slot);
        } else {
            b.note(&self.location, false);
            if let Some(mode) = self.mode {
                self.form(&mut b, scope, mode)
            } else {
                self.summary(&mut b)
            }
            if self.pending {
                b.note(&tr("work.loading"), false)
            }
            if let Some(error) = &self.error {
                b.note(error, true)
            }
        }
        b.y - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        match id {
            "sheet:back" => {
                if self.selecting.take().is_none() {
                    if self.mode == Some("debate") {
                        self.choices.clear();
                    }
                    self.mode = None;
                    self.error = None;
                    self.request(ops, json!({"action":"get"}), false);
                }
            }
            "get" => {
                self.stop_poll(cx);
                self.request(ops, json!({"action":"get"}), false);
            }
            "reload" => self.load_models(ops),
            "choose:0" | "choose:1" => {
                self.selecting = Some(usize::from(id == "choose:1"));
                self.query.clear();
                self.search.set_text(cx, "");
                self.search.focus(cx);
            }
            "limit" => self.limit = self.limit % 5 + 1,
            "automatic" => self.automatic = !self.automatic,
            "start" | "cancel" | "retry" | "continue" => {
                let mut input = json!({"action":id,"runId":self.data["run"]["id"]});
                if id == "start" {
                    match self.plan() {
                        Ok(plan) => input["plan"] = plan,
                        Err(error) => {
                            self.error = Some(error);
                            return SheetFlow::Stay;
                        }
                    }
                }
                self.stop_poll(cx);
                self.generation += 1;
                let settings = if id == "start" {
                    &input["plan"]
                } else {
                    &self.data["run"]
                };
                let message = if id == "cancel" {
                    label("stopInfo")
                } else if settings["mode"] == "debate" {
                    debate_preview(settings, id == "retry")
                } else {
                    let mut message = label(if id == "retry" {
                        "retryInfo"
                    } else {
                        "confirm"
                    });
                    message.push_str("\n\n");
                    message.push_str(&limit_label(&settings["costLimitUsd"]));
                    for model in j::array(settings, "models") {
                        message.push_str(&format!(
                            "\n{} · {}",
                            j::text(model, "provider"),
                            j::text(model, "model")
                        ));
                    }
                    message
                };
                self.confirmation = Some(input);
                return SheetFlow::Push(Box::new(ConfirmSheet::new(
                    ops,
                    &label(id),
                    &format!(
                        "{} · {}\n\n{message}",
                        self.target.server_id, self.target.cwd
                    ),
                    &label(id),
                    id == "cancel",
                    &self.generation.to_string(),
                )));
            }
            _ if id.starts_with("argument:") => {
                if let Ok(index) = id["argument:".len()..].parse::<usize>()
                    && self.data["run"]["mode"] == "debate"
                    && self.data["run"]["attempts"][index]["outcome"].is_object()
                {
                    self.expanded = (self.expanded != Some(index)).then_some(index);
                }
            }
            _ if id.starts_with("open:") => {
                let agent_id = &id[5..];
                if j::array(&self.data["run"], "attempts")
                    .iter()
                    .any(|a| a["agentId"] == agent_id)
                    && let Some(target) =
                        inbox::session(&ops.state, &self.target.server_id, agent_id)
                    && target.workspace_id == self.target.workspace_id
                    && target.cwd == self.target.cwd
                {
                    self.stop_poll(cx);
                    inbox::open_destination(
                        ops,
                        UiEffect::OpenTab {
                            target,
                            placement: TabPlacement::Main,
                        },
                    );
                    return SheetFlow::Close;
                }
                ops.toast(tr("work.unavailable"), true);
            }
            _ => {
                if let Some(mode) = MODES
                    .into_iter()
                    .find(|&m| m == id && self.mode_available(m))
                {
                    if mode == "debate" {
                        self.choices.clear();
                    }
                    self.mode = Some(mode);
                    self.automatic = false;
                    self.error = None;
                    if self.choices.is_empty() {
                        self.load_models(ops)
                    } else {
                        self.suggest()
                    }
                } else if let Some(i) = id
                    .strip_prefix("model:")
                    .and_then(|s| s.parse::<usize>().ok())
                    && i < self.choices.len()
                    && let Some(slot) = self.selecting.take()
                {
                    self.select_model(slot, i);
                }
            }
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.poll.is_some_and(|t| t.is_event(event).is_some()) {
            self.refresh = true;
            self.poll = None;
        }
        if self.selecting.is_some() {
            if let Some(FieldEvent::Changed(s) | FieldEvent::Returned(s)) =
                self.search.handle_event(cx, event, scope)
            {
                self.query = s.trim().to_lowercase();
            }
        } else if self.mode.is_some() && !self.pending {
            self.prompt.handle_event(cx, event, scope);
            if self.data["supportsCostLimit"] == true {
                self.cost_limit.handle_event(cx, event, scope);
            }
            if self.mode == Some("goal") {
                self.criteria.handle_event(cx, event, scope);
            }
        }
        SheetFlow::Stay
    }

    fn after_event(&mut self, _: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.refresh) && !self.pending && self.mode.is_none() {
            self.request(ops, json!({"action":"get"}), true);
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
        if tag.parse::<u64>().ok() != Some(self.generation) {
            return SheetFlow::Stay;
        }
        let Some(input) = self.confirmation.take() else {
            return SheetFlow::Stay;
        };
        if value == true {
            self.request(ops, input, false)
        } else if self.data["run"]["phase"] == "running" {
            self.poll = Some(cx.start_timeout(2.0))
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
        if tag == "catalog" {
            self.catalog_pending = false;
            if self.mode.is_none() {
                return SheetFlow::Stay;
            }
            if let Some(error) = response_message(result) {
                self.error = Some(error)
            } else if let Ok(payload) = result {
                self.catalog(payload);
            }
            return SheetFlow::Stay;
        }
        let Some((action, generation)) = tag.split_once(':') else {
            return SheetFlow::Stay;
        };
        if generation.parse::<u64>().ok() != Some(self.generation) {
            return SheetFlow::Stay;
        }
        self.pending = false;
        match desk::result(ops, &self.target, result) {
            Ok(data) => {
                self.studio = inbox::session_owner(&ops.state, &self.target)
                    .is_some_and(|(host, _)| host.supports("agentStudio"));
                if data["run"]["id"] != self.data["run"]["id"] {
                    self.expanded = None;
                }
                self.data = data.clone();
                self.error = None;
                if action == "start" {
                    if self.mode == Some("debate") {
                        self.choices.clear();
                    }
                    self.mode = None;
                    self.prompt.set_text(cx, "");
                    self.criteria.set_text(cx, "");
                    self.cost_limit.set_text(cx, "");
                }
                if data["run"]["phase"] == "running" {
                    self.poll = Some(cx.start_timeout(2.0))
                }
            }
            Err(message) => {
                self.error = Some(match message.as_str() {
                    "Remove sensitive or hidden text from the debate question" => {
                        label("debateSensitive")
                    }
                    "Invalid debate participant" => label("debatePair"),
                    _ => message,
                })
            }
        }
        SheetFlow::Stay
    }

    fn closed(&mut self, cx: &mut Cx, _: &mut SheetOps) {
        self.stop_poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build() -> Decisions {
        let mut sheet = Decisions::new(String::new(), PanelTarget::new("agent", "host", "w", "/"));
        sheet.mode = Some("build");
        sheet.prompt = Field::new("Fix parser", "");
        sheet.choices = ["one/author", "two/reviewer", "other/AUTHOR"]
            .into_iter()
            .map(|id| Destination {
                provider: "omp".into(),
                provider_label: "OMP".into(),
                model: id.into(),
                label: id.into(),
                is_default: false,
            })
            .collect();
        sheet.suggest();
        sheet
    }

    #[test]
    fn changing_author_requires_a_distinct_reviewer_even_across_providers() {
        let mut sheet = build();
        sheet.select_model(1, 2);
        assert_eq!(sheet.plan().unwrap()["models"][1]["model"], "two/reviewer");
        sheet.select_model(0, 1);
        assert!(sheet.plan().is_err());
        sheet.select_model(1, 2);
        let plan = sheet.plan().unwrap();
        assert_eq!(plan["models"][0]["model"], "two/reviewer");
        assert_eq!(plan["models"][1]["model"], "other/AUTHOR");

        sheet.data = json!({"sourceTurn":"turn","sourceModel":"one/author"});
        sheet.mode = Some("review");
        sheet.suggest();
        sheet.select_model(0, 2);
        assert_eq!(sheet.plan().unwrap()["models"][0]["model"], "two/reviewer");
    }

    #[test]
    fn debate_requires_studio_and_uses_only_distinct_restricted_models() {
        let mut sheet = build();
        sheet.mode = Some("debate");
        sheet.data =
            json!({"debateProviders":["custom-omp", "codex", "claude"], "supportsCostLimit":true});
        assert!(sheet.plan().is_err());
        sheet.studio = true;
        sheet.catalog(&json!({"entries":[
            {"provider":"omp", "status":"ready", "models":[{"id":"unsafe"}]},
            {"provider":"codex", "status":"ready", "models":[{"id":"REASONER"}, {"id":"alternative"}]},
            {"provider":"custom-omp", "status":"ready", "models":[{"id":"one/reasoner"}]}
        ]}));
        sheet.cost_limit = Field::new("1.25", "");
        let plan = sheet.plan().unwrap();
        assert_eq!(plan["mode"], "debate");
        assert_eq!(plan["models"][0]["model"], "one/reasoner");
        assert_eq!(plan["models"][1]["model"], "alternative");
        assert_eq!(plan["costLimitUsd"], 1.25);
        assert!(!sheet.choices.iter().any(|m| m.model == "unsafe"));
        sheet.select_model(0, sheet.selected[1].unwrap());
        assert!(sheet.plan().is_err());
    }

    #[test]
    fn a_requested_limit_is_never_silently_dropped() {
        let mut sheet = build();
        assert!(sheet.plan().unwrap().get("costLimitUsd").is_none());
        sheet.cost_limit = Field::new(" 0.10 ", "");
        assert!(sheet.plan().is_err());
        sheet.data = json!({"supportsCostLimit":true});
        assert_eq!(sheet.plan().unwrap()["costLimitUsd"], 0.10);
        for input in ["0", "-1", "0.001", "1,25", "1e4", "NaN", "1000000.01"] {
            sheet.cost_limit = Field::new(input, "");
            assert!(sheet.plan().is_err(), "{input}");
        }
    }
}
