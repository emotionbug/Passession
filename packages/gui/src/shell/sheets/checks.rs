//! Test explorer. Opening the sheet reads manifests only. Both test enumeration
//! and execution require a one-shot, host-generated command preview.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, desk, workflows::Body,
};
use crate::common::{PanelTarget, UiContext, json as j, tr, tr_args};
use crate::shell::{PaseoShell, ui::Ui};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE_SIZE: usize = 18;
const TRACE_PAGE: usize = 2048;
type Selection = (usize, Option<usize>);

fn label(id: &str) -> String {
    tr(&format!("checks.{id}"))
}

pub(super) fn status(row: &Value) -> String {
    let state = match j::text(row, "status") {
        key @ ("running" | "passed" | "failed" | "cancelled" | "timedOut" | "interrupted"
        | "empty") => key,
        _ => "error",
    };
    label(state)
}

pub(super) fn review(
    ops: &mut SheetOps,
    location: &str,
    data: &Value,
) -> Option<(String, SheetFlow)> {
    let commands = j::array(data, "commands")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?
        .join("\n");
    let token = data["token"].as_str()?;
    if commands.is_empty() || token.is_empty() {
        return None;
    }
    let hint = tr_args(
        "checks.confirmHint",
        &[("seconds", &data["seconds"].to_string())],
    );
    let text = format!("{location}\n\n{commands}\n\n{hint}");
    let sheet = ConfirmSheet::new(
        ops,
        &label("confirm"),
        &text,
        &label("start"),
        true,
        "execute",
    );
    Some((token.to_owned(), SheetFlow::Push(Box::new(sheet))))
}

fn summary(row: &Value) -> String {
    format!(
        "{} · {} · {}",
        status(row),
        j::text(row, "startedAt"),
        tr_args(
            "checks.outcomes",
            &[
                ("passed", &row["passed"].to_string()),
                ("failed", &row["failed"].to_string()),
                ("total", &row["total"].to_string())
            ]
        )
    )
}

fn toggle(selected: &mut Vec<Selection>, choice: Selection, limit: usize) -> bool {
    if let Some(i) = selected.iter().position(|&item| item == choice) {
        selected.remove(i);
        return true;
    }
    selected.retain(|&(suite, case)| suite != choice.0 || (case.is_some() && choice.1.is_some()));
    if selected.len() >= limit {
        return false;
    }
    selected.push(choice);
    true
}

fn failure_excerpt(row: &Value) -> Option<String> {
    if !matches!(
        j::text(row, "status"),
        "failed" | "error" | "timedOut" | "empty"
    ) {
        return None;
    }
    let output = j::text(row, "output");
    let start = output.ceil_char_boundary(output.len().saturating_sub(2400));
    let command = j::text(row, "command");
    let end = command.floor_char_boundary(512);
    Some(format!(
        "{} · {}\n{}",
        &command[..end],
        status(row),
        &output[start..]
    ))
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut sheet = Checks {
        location: desk::location(ui, &target),
        selection: super::inbox::session_owner(&ui.state, &target)
            .is_some_and(|(host, _)| host.supports("missionControl")),
        target,
        data: Value::Null,
        detail: Value::Null,
        page: Page::Suites,
        selected: Vec::new(),
        pending: false,
        error: None,
        token: None,
        poll: None,
        generation: 0,
        refresh: false,
        search: Field::new("", &label("filter")),
        matches: Vec::new(),
        offset: 0,
    };
    let mut ops = SheetOps::new(ui);
    sheet.request(&mut ops, "list", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Suites,
    Cases(usize),
    History,
    Run,
    Result(usize),
}

struct Checks {
    location: String,
    selection: bool,
    target: PanelTarget,
    data: Value,
    detail: Value,
    page: Page,
    selected: Vec<Selection>,
    pending: bool,
    error: Option<String>,
    token: Option<String>,
    poll: Option<Timer>,
    generation: u64,
    refresh: bool,
    search: Field,
    matches: Vec<usize>,
    offset: usize,
}

impl Checks {
    fn owns(&self, ops: &SheetOps) -> bool {
        super::inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, _)| {
            self.data.is_null()
                || host
                    .workspace(&self.target.workspace_id)
                    .is_none_or(|w| w["projectId"] == self.data["projectId"])
        })
    }

    fn request(&mut self, ops: &mut SheetOps, action: &str, mut input: Value) {
        input["action"] = json!(action);
        input["revision"] = self.data["revision"].clone();
        input["projectId"] = self.data["projectId"].clone();
        self.pending = self.owns(ops) && desk::request(ops, &self.target, "checks", input, action);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn schedule(&mut self, cx: &mut Cx) {
        self.generation += 1;
        self.refresh = false;
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
        if self.page == Page::Suites
            && !self.pending
            && self.error.is_none()
            && !self.data["active"].is_null()
        {
            self.poll = Some(cx.start_timeout(1.5));
        }
    }

    fn filter(&mut self, suite: usize, text: &str) {
        self.offset = 0;
        self.matches.clear();
        let query = text.trim().to_ascii_lowercase();
        let cases = j::array(&self.data["suites"][suite], "cases");
        self.matches
            .extend(cases.iter().enumerate().filter_map(|(i, name)| {
                (query.is_empty() || name.as_str()?.to_ascii_lowercase().contains(&query))
                    .then_some(i)
            }));
    }

    fn draw_selection(&self, body: &mut Body) {
        if !self.selected.is_empty() && self.data["active"].is_null() {
            body.action(
                "run",
                "play",
                &tr_args(
                    "checks.review",
                    &[("count", &self.selected.len().to_string())],
                ),
            );
            body.action("clear", "x", &label("clear"));
        }
    }

    fn choice(&self, body: &mut Body, id: &str, name: &str, choice: Selection) {
        if self.selected.contains(&choice) {
            body.action(
                id,
                "square-check",
                &format!("{} · {name}", label("selected")),
            );
        } else {
            body.action(id, "square", name);
        }
    }

    fn suites(&self, body: &mut Body) {
        body.note(&self.location, false);
        let active = &self.data["active"];
        if active["other"] == true {
            body.note(&label("other"), false);
        } else if !active.is_null() {
            body.note(
                &tr_args(
                    "checks.progress",
                    &[
                        ("done", &active["done"].to_string()),
                        ("total", &active["total"].to_string()),
                    ],
                ),
                false,
            );
            if active["stopping"] == true {
                body.note(&label("stopping"), false);
            } else {
                body.action("stop", "square", &label("stop"));
            }
        }
        if active.is_null()
            && let Some(latest) = j::array(&self.data, "runs").first()
            && latest["status"] != "running"
        {
            body.action("history:0", "history", &summary(latest));
        }
        if self.selection && active.is_null() {
            body.action("selection", "git-branch", &tr("desk.selection"));
        }
        body.action("history", "history", &label("history"));
        body.action("list", "refresh-cw", &label("refresh"));
        body.divider();
        let suites = j::array(&self.data, "suites");
        if self.data["partial"] == true {
            body.note(&label("partial"), true);
        }
        if suites.is_empty() {
            body.note(&label("none"), false);
        } else {
            body.note(&label("hint"), false);
            self.draw_selection(body);
            for (i, suite) in suites.iter().enumerate() {
                self.choice(
                    body,
                    &format!("suite:{i}"),
                    j::text(suite, "command"),
                    (i, None),
                );
                if suite["collect"] == true {
                    let cases = j::array(suite, "cases");
                    if !cases.is_empty() {
                        body.action(
                            &format!("browse:{i}"),
                            "list",
                            &format!("{} · {}", label("cases"), cases.len()),
                        );
                    }
                    if suite["partial"] == true {
                        body.note(&label("partial"), true);
                    }
                    if active.is_null() {
                        body.action(
                            &format!("collect:{i}"),
                            "search",
                            &label(if suite["cases"].is_null() {
                                "collect"
                            } else {
                                "recollect"
                            }),
                        );
                    }
                }
            }
        }
        body.divider();
        body.action("verification", "circle-check", &tr("desk.verification"));
    }

    fn cases(&mut self, body: &mut Body, scope: &mut Scope, suite: usize) {
        let row = &self.data["suites"][suite];
        body.note(j::text(row, "command"), false);
        body.field(scope, &mut self.search, &label("filter"), false);
        self.draw_selection(body);
        let end = (self.offset + PAGE_SIZE).min(self.matches.len());
        if self.matches.is_empty() {
            body.note(&label("noMatch"), false);
            return;
        }
        body.note(
            &format!("{}–{} / {}", self.offset + 1, end, self.matches.len()),
            false,
        );
        if self.offset > 0 {
            body.action("previous", "chevron-left", &label("previous"));
        }
        for &index in &self.matches[self.offset..end] {
            self.choice(
                body,
                &format!("case:{index}"),
                row["cases"][index].as_str().unwrap_or_default(),
                (suite, Some(index)),
            );
        }
        if end < self.matches.len() {
            body.action("next", "chevron-right", &label("next"));
        }
    }

    fn run(&self, body: &mut Body) {
        body.note(&summary(&self.detail), false);
        if j::int(&self.detail, "failed", 0) > 0 && self.data["active"].is_null() {
            body.action("failed", "rotate-ccw", &label("retry"));
            body.note(&label("retryHint"), false);
        }
        for (i, row) in j::array(&self.detail, "results").iter().enumerate() {
            body.action(
                &format!("result:{i}"),
                "chevron-right",
                &format!("{} · {}", status(row), j::text(row, "command")),
            );
        }
        if self.detail["status"] == "interrupted" {
            body.note(&label("interruptedHint"), true);
        }
    }

    fn result(&self, body: &mut Body, index: usize) {
        let row = &self.detail["results"][index];
        let code = row["exitCode"]
            .as_i64()
            .map_or_else(|| "—".to_owned(), |code| code.to_string());
        body.note(j::text(row, "command"), false);
        body.note(
            &format!(
                "{} · {}",
                status(row),
                tr_args(
                    "checks.exit",
                    &[("code", &code), ("time", &row["durationMs"].to_string())]
                )
            ),
            row["status"] != "passed",
        );
        if self.detail["collect"] == true {
            body.note(&format!("{} · {}", label("cases"), row["count"]), false);
        }
        if matches!(
            j::text(row, "status"),
            "failed" | "timedOut" | "error" | "empty"
        ) {
            body.action("impact", "git-branch", &label("impact"));
        }
        if row["truncated"] == true || row["partial"] == true {
            body.note(&label("reduced"), false);
        }
        body.divider();
        let output = j::text(row, "output");
        if output.is_empty() {
            body.note(&label("noOutput"), false);
            return;
        }
        let pages = output.len().div_ceil(TRACE_PAGE);
        let page = self.offset.min(pages - 1);
        if pages > 1 {
            body.note(&format!("{} / {pages}", page + 1), false);
        }
        if page > 0 {
            body.action("tracePrevious", "chevron-left", &label("previous"));
        }
        let start = output.floor_char_boundary(page * TRACE_PAGE);
        let end = output.floor_char_boundary(((page + 1) * TRACE_PAGE).min(output.len()));
        body.note(&output[start..end], false);
        if page + 1 < pages {
            body.action("traceNext", "chevron-right", &label("next"));
        }
    }
}

impl Sheet for Checks {
    fn title(&self) -> String {
        match self.page {
            Page::Suites => tr("desk.checks"),
            Page::Cases(_) => label("cases"),
            Page::History => label("history"),
            Page::Run => label("run"),
            Page::Result(_) => label("diagnostics"),
        }
    }
    fn can_go_back(&self) -> bool {
        !self.pending && self.page != Page::Suites
    }
    fn max_width(&self) -> f64 {
        620.0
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
            if self.page != Page::Suites {
                body.action("list", "refresh-cw", &label("refresh"));
            }
        }
        if self.pending {
            body.note(&tr("teams.pending"), false);
        } else if self.data.is_null() {
            body.action("list", "refresh-cw", &label("refresh"));
        } else {
            match self.page {
                Page::Suites => self.suites(&mut body),
                Page::Cases(suite) => self.cases(&mut body, scope, suite),
                Page::History => {
                    body.note(&label("historyHint"), false);
                    let runs = j::array(&self.data, "runs");
                    if runs.is_empty() {
                        body.note(&label("noRuns"), false);
                    }
                    for (i, row) in runs.iter().enumerate() {
                        body.action(&format!("history:{i}"), "history", &summary(row));
                        body.note(j::text(row, "command"), false);
                    }
                }
                Page::Run => self.run(&mut body),
                Page::Result(index) => self.result(&mut body, index),
            }
        }
        body.y - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        self.error = None;
        let choice = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|s| s.parse::<usize>().ok())
        };
        match id {
            "sheet:back" => {
                self.page = match self.page {
                    Page::Run => Page::History,
                    Page::Result(_) => Page::Run,
                    _ => Page::Suites,
                }
            }
            "list" => self.request(ops, "list", json!({})),
            "history" => self.page = Page::History,
            "next" if self.offset + PAGE_SIZE < self.matches.len() => self.offset += PAGE_SIZE,
            "previous" => self.offset = self.offset.saturating_sub(PAGE_SIZE),
            "traceNext" => self.offset += 1,
            "tracePrevious" => self.offset = self.offset.saturating_sub(1),
            "clear" => self.selected.clear(),
            "run" => self.request(
                ops,
                "preview",
                json!({"kind":"selected","selected":self.selected}),
            ),
            "failed" => self.request(
                ops,
                "preview",
                json!({"kind":"failed","runId":self.detail["id"]}),
            ),
            "stop" => self.request(ops, "cancel", json!({"runId":self.data["active"]["id"]})),
            "impact" => {
                if let Page::Result(i) = self.page
                    && let Some(excerpt) = failure_excerpt(&self.detail["results"][i])
                    && self.owns(ops)
                {
                    let target = self.target.clone();
                    ops.run(move |shell, cx, ui| {
                        super::impact::open_error(shell, cx, ui, target, excerpt)
                    });
                    return SheetFlow::Close;
                }
                self.error = Some(tr("work.unavailable"));
            }
            "selection" => {
                desk::launch(ops, self.target.clone(), "selection");
                return SheetFlow::Close;
            }
            "verification" => {
                desk::launch(ops, self.target.clone(), "verification");
                return SheetFlow::Close;
            }
            _ => {
                if let Some(index) = choice("history:") {
                    self.request(
                        ops,
                        "detail",
                        json!({"runId":self.data["runs"][index]["id"]}),
                    );
                } else if let Some(index) = choice("result:") {
                    self.offset = 0;
                    self.page = Page::Result(index);
                } else if let Some(index) = choice("browse:") {
                    self.page = Page::Cases(index);
                    self.search.set_text(cx, "");
                    self.filter(index, "");
                } else if let Some(index) = choice("collect:") {
                    self.request(ops, "preview", json!({"kind":"collect","index":index}));
                } else {
                    let selection = match self.page {
                        Page::Suites => choice("suite:").map(|i| (i, None)),
                        Page::Cases(suite) => choice("case:").map(|i| (suite, Some(i))),
                        _ => None,
                    };
                    if let Some(item) = selection
                        && !toggle(
                            &mut self.selected,
                            item,
                            j::int(&self.data, "maxSelected", 0) as usize,
                        )
                    {
                        self.error = Some(label("limit"));
                    }
                }
            }
        }
        self.schedule(cx);
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if !self.pending {
            if self
                .poll
                .is_some_and(|timer| timer.is_event(event).is_some())
            {
                self.poll = None;
                self.refresh = true;
            }
            if let Page::Cases(suite) = self.page
                && let Some(FieldEvent::Changed(query) | FieldEvent::Returned(query)) =
                    self.search.handle_event(cx, event, scope)
            {
                self.filter(suite, &query);
            }
        }
        SheetFlow::Stay
    }

    fn after_event(&mut self, _cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.refresh) && !self.pending && self.page == Page::Suites {
            let tag = format!("status:{}", self.generation);
            if !self.owns(ops)
                || !desk::request(
                    ops,
                    &self.target,
                    "checks",
                    json!({"action":"status"}),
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
        let tag = if let Some(generation) = tag.strip_prefix("status:") {
            if generation.parse::<u64>().ok() != Some(self.generation) || self.pending {
                return SheetFlow::Stay;
            }
            "status"
        } else {
            self.pending = false;
            tag
        };
        if !self.owns(ops) {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(error),
            Ok(data) => match tag {
                "list" => {
                    self.data = data.clone();
                    self.selected.clear();
                    self.detail = Value::Null;
                    self.page = Page::Suites;
                }
                "detail" => {
                    self.detail = data.clone();
                    self.page = Page::Run;
                }
                "preview" => {
                    if let Some((token, flow)) = review(ops, &self.location, data) {
                        self.token = Some(token);
                        return flow;
                    }
                    self.error = Some(tr("work.unavailable"));
                }
                "confirm" => {
                    self.data["active"] = data["active"].clone();
                    self.selected.clear();
                    self.page = Page::Suites;
                }
                "status" if data["active"].is_null() => self.request(ops, "list", json!({})),
                "status" => self.data["active"] = data["active"].clone(),
                "cancel" => self.data["active"]["stopping"] = json!(true),
                _ => (),
            },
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
        if tag == "execute"
            && let Some(token) = self.token.take()
            && !self.pending
            && value == true
        {
            self.request(ops, "confirm", json!({"token":token}));
        }
        self.schedule(cx);
        SheetFlow::Stay
    }

    fn closed(&mut self, cx: &mut Cx, _ops: &mut SheetOps) {
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suite_and_individual_cases_are_mutually_exclusive_across_pages() {
        let mut choices = vec![(2, Some(24)), (0, None)];
        assert!(!toggle(&mut choices, (2, Some(4)), 2));
        assert!(toggle(&mut choices, (2, None), 2));
        assert_eq!(choices, [(0, None), (2, None)]);
        assert!(toggle(&mut choices, (2, Some(4)), 2));
        assert_eq!(choices, [(0, None), (2, Some(4))]);
    }

    #[test]
    fn impact_excerpt_keeps_failure_tail_without_splitting_utf8_or_forwarding_success() {
        let mut row = json!({"command":"cargo test", "status":"passed", "output":format!("{}!", "가".repeat(2000))});
        assert!(failure_excerpt(&row).is_none());
        row["status"] = json!("failed");
        let excerpt = failure_excerpt(&row).unwrap();
        assert!(
            excerpt.starts_with("cargo test") && excerpt.ends_with("가!") && excerpt.len() < 2600
        );
    }
}
