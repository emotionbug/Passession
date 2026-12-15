//! Read the team's revision separately from routing preferences. Saving a policy
//! never changes the team or the active account; applying it is a reviewed edit.
use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk, hint,
    inbox::session_owner, separator,
};
use crate::{
    common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args},
    shell::{PsessShell, ui::Ui},
};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use psess_protocol::agent_team::{Effort, Role, Team};
use serde_json::{Value, json};

const PAGE: usize = 12;

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, agent)) = session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    if !host.supports("agentTeams") {
        ui.toast(tr("teams.update"), true);
        return;
    }
    let mut sheet = Routing {
        target,
        host: host.display_label(),
        studio: host.supports("agentStudio"),
        provider: j::text(agent, "provider").into(),
        team: Value::Null,
        data: Value::Null,
        policy: Value::Null,
        budget: Field::new("", &tr("routing.none")),
        page: Page::Home,
        pending: false,
        error: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.reload(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Candidates(usize),
    Role(Role),
    Metrics(usize),
}

struct Routing {
    target: PanelTarget,
    host: String,
    studio: bool,
    provider: String,
    team: Value,
    data: Value,
    policy: Value,
    budget: Field,
    page: Page,
    pending: bool,
    error: Option<String>,
}

fn role_label(role: Role) -> String {
    tr(&format!("teams.roles.{}", role.id()))
}

fn number(value: &Value) -> String {
    value
        .as_u64()
        .map(|v| v.to_string())
        .unwrap_or_else(|| tr("teams.unknown"))
}

fn quota(value: &Value) -> String {
    value
        .as_u64()
        .map(|v| format!("{v}%"))
        .unwrap_or_else(|| tr("teams.unknown"))
}

fn model<'a>(report: &'a Value, id: &str) -> Option<&'a Value> {
    j::array(report, "catalog").iter().find(|m| m["id"] == id)
}

fn estimate<'a>(report: &'a Value, id: &str, role: Role) -> &'a Value {
    j::array(report, "metrics")
        .iter()
        .find(|m| m["id"] == id)
        .map(|m| &m["estimates"][role.id()])
        .unwrap_or(&Value::Null)
}

/// Shown both before applying routing and before an actual linked assignment.
/// A proposal never changes the model the user is about to confirm.
pub(super) fn advisory(report: &Value, role: Role, id: &str) -> String {
    let id = if id.is_empty() {
        j::text(report, "defaultModel")
    } else {
        id
    };
    let route = &report["routes"][role.id()];
    let rule = &report["policy"]["roles"][role.id()];
    let cost = &estimate(report, id, role)["tokens"];
    let remaining = model(report, id)
        .map(|m| &m["left"])
        .unwrap_or(&Value::Null);
    let mut lines = vec![tr_args(
        "routing.estimate",
        &[("tokens", &number(cost)), ("left", &quota(remaining))],
    )];
    if let Some(micros) = j::array(report, "metrics")
        .iter()
        .find(|m| m["id"] == id)
        .and_then(|row| row["usdMicros"].as_u64())
    {
        lines.push(tr_args(
            "routing.usd",
            &[("cost", &format!("{:.4}", micros as f64 / 1_000_000.))],
        ));
        if route["lowestCost"]
            .as_u64()
            .is_some_and(|low| micros >= low.saturating_mul(2))
        {
            lines.push(tr("routing.expensive"));
        }
    }
    if let Some(budget) = rule["budget"].as_u64() {
        let key = if cost.as_u64().is_some_and(|n| n <= budget) {
            "routing.limit"
        } else {
            "routing.over"
        };
        lines.push(tr_args(key, &[("tokens", &budget.to_string())]));
    }
    if remaining
        .as_u64()
        .zip(report["policy"]["reserve"].as_u64())
        .is_some_and(|(left, reserve)| left <= reserve)
    {
        lines.push(tr("routing.low"));
    }
    if cost
        .as_u64()
        .zip(route["cheapest"].as_u64())
        .is_some_and(|(cost, cheap)| cost >= cheap.saturating_mul(2))
    {
        lines.push(tr("routing.costly"));
    }
    if let Some(other) = ["model", "alternative"]
        .into_iter()
        .filter_map(|key| route[key].as_str())
        .find(|other| *other != id && Some(*other) != rule["pin"].as_str())
    {
        lines.push(tr_args("routing.alternative", &[("model", other)]));
    }
    lines.join("\n")
}

fn routed_team(team: &Value, data: &Value) -> Result<(Team, String), String> {
    let mut next: Team =
        serde_json::from_value(team["team"].clone()).map_err(|_| tr("teams.importError"))?;
    let mut changes = Vec::new();
    for role in Role::ALL {
        let Some(id) = data["routes"][role.id()]["model"].as_str() else {
            continue;
        };
        let target = model(data, id).ok_or_else(|| tr("routing.unavailable"))?;
        let rule = &data["policy"]["roles"][role.id()];
        if target["left"] == 0
            || rule["mode"] == "keep"
            || (rule["mode"] == "pin" && rule["pin"] != id)
        {
            return Err(tr("routing.unavailable"));
        }
        let assignment = next.role_mut(role);
        let reset = assignment
            .effort
            .selection()
            .is_some_and(|effort| !j::array(target, "efforts").iter().any(|v| v == effort));
        if assignment.model == id && !reset {
            continue;
        }
        let before = if assignment.model.is_empty() {
            tr("teams.defaultModel")
        } else {
            std::mem::take(&mut assignment.model)
        };
        assignment.model = id.into();
        let mut change = format!(
            "{} · {before} → {id}\n{}",
            role_label(role),
            advisory(data, role, id)
        );
        if reset {
            assignment.effort = Effort::default();
            change.push('\n');
            change.push_str(&tr("routing.effortReset"));
        }
        changes.push(change);
    }
    next.validate().map_err(|_| tr("teams.importError"))?;
    Ok((next, changes.join("\n\n")))
}

impl Routing {
    fn owns(&self, ops: &SheetOps, project: &str) -> bool {
        session_owner(&ops.state, &self.target).is_some_and(|(host, agent)| {
            agent["provider"] == self.provider
                && host.supports("agentDesk")
                && host.supports("agentTeams")
                && host
                    .workspace(&self.target.workspace_id)
                    .is_none_or(|w| w["projectId"] == project)
        })
    }

    fn reload(&mut self, ops: &mut SheetOps) {
        self.team = Value::Null;
        self.data = Value::Null;
        self.policy = Value::Null;
        self.pending = true;
        ops.request(
            &self.target.server_id,
            json!({"type":"agent.team.get_config.request", "agentId":self.target.id, "providerEfforts":true}),
            "agent.team.get_config.response",
            "team",
        );
    }

    fn dirty(&self) -> bool {
        self.policy != self.data["policy"]
    }

    fn set_mode(&mut self, role: Role, mode: &str, pin: Option<&str>) {
        let rule = &mut self.policy["roles"][role.id()];
        rule["mode"] = json!(mode);
        rule["pin"] = json!(pin);
    }

    fn toggle(&mut self, id: &str) {
        if let Some(i) = j::array(&self.policy, "candidates")
            .iter()
            .position(|v| v == id)
        {
            if Role::ALL
                .into_iter()
                .any(|role| self.policy["roles"][role.id()]["pin"] == id)
            {
                self.error = Some(tr("routing.pinned"));
                return;
            }
            self.policy["candidates"].as_array_mut().unwrap().remove(i);
        } else if j::array(&self.policy, "candidates").len() >= 32 {
            self.error = Some(tr("routing.max"));
        } else {
            self.policy["candidates"]
                .as_array_mut()
                .unwrap()
                .push(json!(id));
        }
    }

    fn save(&mut self, ops: &mut SheetOps) {
        if j::array(&self.policy, "candidates").is_empty()
            && Role::ALL
                .into_iter()
                .any(|role| self.policy["roles"][role.id()]["mode"] != "keep")
        {
            self.error = Some(tr("routing.choose"));
            return;
        }
        let input = json!({"action":"save","scope":self.data["scope"],"revision":self.data["revision"],"policy":self.policy});
        self.pending = desk::request(ops, &self.target, "routing", input, "save");
    }

    fn confirm(&self, ops: &SheetOps) -> Result<SheetFlow, String> {
        if !self.data["proposal"].is_string() {
            return Err(tr("desk.update"));
        }
        if self.team["nativeEnabled"] == true && self.team["nativeSupported"] != true {
            return Err(tr("routing.nativeOnly"));
        }
        let (_, changes) = routed_team(&self.team, &self.data)?;
        if changes.is_empty() {
            return Err(tr("routing.noChanges"));
        }
        let active = if self.team["nativeEnabled"] == true {
            tr("teams.activateHint")
        } else {
            tr("routing.managed")
        };
        let body = format!(
            "{} · {}\n{}\n\n{changes}\n\n{active}",
            self.host,
            self.provider,
            j::text(&self.team, "project")
        );
        let label = tr("routing.apply");
        Ok(SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops, &label, &body, &label, false, "apply",
        ))))
    }
}

impl Sheet for Routing {
    fn title(&self) -> String {
        match self.page {
            Page::Home => tr("desk.routing"),
            Page::Candidates(_) => tr("routing.candidates"),
            Page::Role(role) => role_label(role),
            Page::Metrics(_) => tr("routing.metrics"),
        }
    }

    fn max_width(&self) -> f64 {
        580.0
    }
    fn can_go_back(&self) -> bool {
        self.page != Page::Home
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
        macro_rules! row {
            ($id:expr, $label:expr, $icon:expr) => {{
                top += action_label(
                    ui,
                    cx,
                    rect(x, top, w, 0.),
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
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        if self.pending {
            info!(&tr("teams.pending"));
            return top - y;
        }
        if self.data.is_null() {
            row!("reload", &tr("teams.retry"), "refresh-cw");
            return top - y;
        }
        let candidates = j::array(&self.policy, "candidates");
        match self.page {
            Page::Home => {
                info!(&format!(
                    "{} · {} · {}\n{}",
                    self.host,
                    self.provider,
                    j::text(&self.data, "native"),
                    j::text(&self.team, "project")
                ));
                info!(&tr_args(
                    "routing.total",
                    &[
                        ("total", &number(&self.data["total"])),
                        ("children", &number(&self.data["children"]))
                    ]
                ));
                if self.data["partial"] == true {
                    info!(&tr("routing.partial"));
                }
                row!("metrics", &tr("routing.metrics"), "chevron-right");
                if self.studio && !self.dirty() {
                    row!("models", &desk::label("models"), "activity");
                }
                info!(&tr("routing.scope"));
                if j::array(&self.data, "accounts").is_empty() {
                    info!(&tr("routing.noUsage"));
                }
                for (i, account) in j::array(&self.data, "accounts").iter().enumerate() {
                    let active = if account["active"] == true {
                        tr("routing.active")
                    } else {
                        String::new()
                    };
                    let reset = account["reset"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| tr("teams.unknown"));
                    info!(&tr_args(
                        "routing.account",
                        &[
                            ("index", &(i + 1).to_string()),
                            ("active", &active),
                            ("left", &quota(&account["left"])),
                            ("reset", &reset)
                        ]
                    ));
                }
                top += separator(ui, cx, x, top, w);
                row!(
                    "candidates",
                    &format!("{} · {}", tr("routing.candidates"), candidates.len()),
                    "chevron-right"
                );
                for goal in ["balanced", "speed", "economy"] {
                    row!(
                        goal,
                        &tr(&format!("routing.{goal}")),
                        if self.policy["goal"] == goal {
                            "check"
                        } else {
                            "circle"
                        }
                    );
                }
                row!(
                    "reserve",
                    &tr_args(
                        "routing.reserve",
                        &[("value", &number(&self.policy["reserve"]))]
                    ),
                    "sliders-horizontal"
                );
                top += separator(ui, cx, x, top, w);
                info!(&tr("routing.instructions"));
                for role in Role::ALL {
                    let rule = &self.policy["roles"][role.id()];
                    let mut label = format!(
                        "{} · {}",
                        role_label(role),
                        tr(&format!("routing.{}", j::text(rule, "mode")))
                    );
                    if let Some(pin) = rule["pin"].as_str() {
                        label.push_str(&format!(" · {pin}"));
                    }
                    if let Some(n) = rule["budget"].as_u64() {
                        label.push_str(&format!(
                            " · {}",
                            tr_args("routing.limit", &[("tokens", &n.to_string())])
                        ));
                    }
                    row!(role.id(), &label, "chevron-right");
                    if !self.dirty() && rule["mode"] != "keep" {
                        if let Some(id) = self.data["routes"][role.id()]["model"].as_str() {
                            info!(&format!("{id}\n{}", advisory(&self.data, role, id)));
                        } else {
                            info!(&tr("routing.unavailable"));
                            if let Some(id) = self.data["routes"][role.id()]["alternative"].as_str()
                            {
                                info!(&tr_args("routing.alternative", &[("model", id)]));
                            }
                        }
                    }
                }
                top += separator(ui, cx, x, top, w);
                if self.dirty() {
                    row!("save", &tr("routing.save"), "check");
                    row!("discard", &tr("routing.discard"), "x");
                } else {
                    if Role::ALL
                        .into_iter()
                        .any(|role| self.data["routes"][role.id()]["model"].is_string())
                    {
                        row!("apply", &tr("routing.apply"), "users");
                    }
                    row!("reload", &tr("routing.refresh"), "refresh-cw");
                    row!("teams", &tr("routing.teams"), "chevron-right");
                }
            }
            Page::Role(role) => {
                let rule = &self.policy["roles"][role.id()];
                info!(&tr("routing.budget"));
                self.budget.draw(cx, scope, rect(x, top, w, 48.));
                top += 54.;
                row!("done", &tr("teams.done"), "check");
                row!(
                    "keep",
                    &tr("routing.keep"),
                    if rule["mode"] == "keep" {
                        "check"
                    } else {
                        "circle"
                    }
                );
                if candidates.is_empty() {
                    info!(&tr("routing.choose"));
                } else {
                    row!(
                        "auto",
                        &tr("routing.auto"),
                        if rule["mode"] == "auto" {
                            "check"
                        } else {
                            "circle"
                        }
                    );
                    info!(&tr("routing.pin"));
                    for (i, id) in candidates.iter().enumerate() {
                        let Some(id) = id.as_str() else { continue };
                        row!(
                            &format!("pin:{i}"),
                            id,
                            if rule["pin"] == id { "check" } else { "circle" }
                        );
                        let estimate = estimate(&self.data, id, role);
                        let left = model(&self.data, id)
                            .map(|m| &m["left"])
                            .unwrap_or(&Value::Null);
                        info!(&tr_args(
                            "routing.estimate",
                            &[
                                ("tokens", &number(&estimate["tokens"])),
                                ("left", &quota(left))
                            ]
                        ));
                    }
                }
            }
            Page::Candidates(offset) | Page::Metrics(offset) => {
                let metrics = matches!(self.page, Page::Metrics(_));
                let rows = j::array(&self.data, if metrics { "metrics" } else { "catalog" });
                if metrics {
                    info!(&tr("routing.samples"));
                } else {
                    info!(&tr("routing.choose"));
                    for (i, id) in candidates.iter().enumerate() {
                        if let Some(id) = id.as_str()
                            && model(&self.data, id).is_none()
                        {
                            row!(
                                &format!("remove:{i}"),
                                &tr_args("routing.remove", &[("model", id)]),
                                "x"
                            );
                        }
                    }
                }
                if rows.is_empty() {
                    info!(&tr(if metrics {
                        "routing.noSamples"
                    } else {
                        "routing.noModels"
                    }));
                }
                if offset > 0 {
                    row!("prev", &tr("routing.prev"), "chevron-left");
                }
                for (index, item) in rows.iter().enumerate().skip(offset).take(PAGE) {
                    let id = j::text(item, "id");
                    if metrics {
                        let time = item["ms"]
                            .as_u64()
                            .map(|ms| format!("{:.1}", ms as f64 / 1000.))
                            .unwrap_or_else(|| tr("teams.unknown"));
                        info!(&tr_args(
                            "routing.metric",
                            &[
                                ("model", id),
                                ("tokens", &number(&item["tokens"])),
                                ("children", &number(&item["children"])),
                                ("seconds", &time),
                                ("count", &number(&item["samples"]))
                            ]
                        ));
                        if let Some(micros) = item["usdMicros"].as_u64() {
                            info!(&tr_args(
                                "routing.usd",
                                &[("cost", &format!("{:.4}", micros as f64 / 1_000_000.))]
                            ));
                        }
                    } else {
                        row!(
                            &format!("model:{index}"),
                            &format!("{id} · {}", quota(&item["left"])),
                            if candidates.iter().any(|v| v == id) {
                                "check"
                            } else {
                                "circle"
                            }
                        );
                    }
                }
                if offset + PAGE < rows.len() {
                    row!("next", &tr("routing.next"), "chevron-right");
                }
                row!("done", &tr("teams.done"), "check");
            }
        }
        top - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        self.error = None;
        if matches!(id, "sheet:back" | "done") {
            if let Page::Role(role) = self.page {
                let input = self.budget.text();
                let value = input.trim();
                self.policy["roles"][role.id()]["budget"] = if value.is_empty() {
                    Value::Null
                } else if let Ok(n @ 1..=1_000_000_000) = value.parse::<u64>() {
                    json!(n)
                } else {
                    self.error = Some(tr("routing.invalid"));
                    return SheetFlow::Stay;
                };
            }
            self.page = Page::Home;
            return SheetFlow::Stay;
        }
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|s| s.parse::<usize>().ok())
        };
        match self.page {
            Page::Home => match id {
                "reload" => self.reload(ops),
                "discard" => self.policy = self.data["policy"].clone(),
                "save" => self.save(ops),
                "metrics" => self.page = Page::Metrics(0),
                "candidates" => self.page = Page::Candidates(0),
                "models" if self.studio && !self.dirty() => {
                    desk::launch(ops, self.target.clone(), "models");
                    return SheetFlow::Close;
                }
                "teams" => {
                    desk::launch(ops, self.target.clone(), "teams");
                    return SheetFlow::Close;
                }
                "balanced" | "speed" | "economy" => self.policy["goal"] = json!(id),
                "reserve" => {
                    self.policy["reserve"] = json!(match self.policy["reserve"].as_u64() {
                        Some(0) => 5,
                        Some(5) => 10,
                        Some(10) => 20,
                        Some(20) => 30,
                        Some(30) => 50,
                        _ => 0,
                    });
                }
                "apply" if !self.dirty() => match self.confirm(ops) {
                    Ok(flow) => return flow,
                    Err(e) => self.error = Some(e),
                },
                _ => {
                    if let Some(role) = Role::ALL.into_iter().find(|r| r.id() == id) {
                        self.page = Page::Role(role);
                        let budget = self.policy["roles"][id]["budget"]
                            .as_u64()
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        self.budget.set_text(cx, &budget);
                    }
                }
            },
            Page::Role(role) => {
                if matches!(id, "keep" | "auto") {
                    self.set_mode(role, id, None);
                } else if let Some(pin) = index("pin:")
                    .and_then(|i| self.policy["candidates"][i].as_str())
                    .map(str::to_owned)
                {
                    self.set_mode(role, "pin", Some(&pin));
                }
            }
            Page::Candidates(offset) | Page::Metrics(offset) => {
                if matches!(id, "prev" | "next") {
                    let start = if id == "prev" {
                        offset.saturating_sub(PAGE)
                    } else {
                        offset + PAGE
                    };
                    self.page = if matches!(self.page, Page::Candidates(_)) {
                        Page::Candidates(start)
                    } else {
                        Page::Metrics(start)
                    };
                } else if let Some(candidate) = index("model:")
                    .and_then(|i| self.data["catalog"][i]["id"].as_str())
                    .or_else(|| {
                        index("remove:").and_then(|i| self.policy["candidates"][i].as_str())
                    })
                    .map(str::to_owned)
                {
                    self.toggle(&candidate);
                }
            }
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if matches!(self.page, Page::Role(_)) {
            self.budget.handle_event(cx, event, scope);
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
        if tag == "apply" && value == true && !self.pending && !self.dirty() {
            if !self.owns(ops, j::text(&self.team, "projectId")) {
                self.error = Some(tr("work.unavailable"));
            } else {
                let (team, _) = match routed_team(&self.team, &self.data) {
                    Ok(reviewed) => reviewed,
                    Err(error) => {
                        self.error = Some(error);
                        return SheetFlow::Stay;
                    }
                };
                self.pending = true;
                ops.request(&self.target.server_id, json!({"type":"agent.team.save_config.request", "agentId":self.target.id,
                    "provider":self.provider,"projectId":self.team["projectId"],"revision":self.team["revision"],
                    "routingProposal":self.data["proposal"],
                    "nativeEnabled":self.team["nativeEnabled"],"team":team}), "agent.team.save_config.response", "apply");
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
        if matches!(tag, "team" | "apply") {
            self.error = desk::tool_error(result);
            if let Ok(body) = result
                && self.error.is_none()
            {
                if body["provider"] != self.provider || !self.owns(ops, j::text(body, "projectId"))
                {
                    self.error = Some(tr("work.unavailable"));
                } else {
                    self.team = body.clone();
                    if tag == "apply" {
                        ops.toast(tr("routing.applied"), false);
                    } else {
                        self.data = Value::Null;
                        self.pending = desk::request(
                            ops,
                            &self.target,
                            "routing",
                            json!({"action":"load"}),
                            "load",
                        );
                    }
                }
            }
        } else {
            match desk::result(ops, &self.target, result) {
                Ok(body)
                    if body["provider"] == self.provider
                        && body["projectId"] == self.team["projectId"]
                        && self.owns(ops, j::text(body, "projectId")) =>
                {
                    self.policy = body["policy"].clone();
                    self.data = body.clone();
                    if tag == "save" {
                        ops.toast(tr("routing.saved"), false);
                    }
                }
                Ok(_) => self.error = Some(tr("work.unavailable")),
                Err(e) => self.error = Some(e),
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_route_cannot_overwrite_a_pin_or_assign_exhausted_quota() {
        let team = json!({"team":Team::default()});
        let mut report = json!({"policy":{"roles":{"review":{"mode":"pin","pin":"p/other"}}},
            "routes":{"review":{"model":"p/a"}},"catalog":[{"id":"p/a","left":40}]});
        assert!(routed_team(&team, &report).is_err());
        report["policy"]["roles"]["review"]["pin"] = json!("p/a");
        report["catalog"][0]["left"] = json!(0);
        assert!(routed_team(&team, &report).is_err());
    }

    #[test]
    fn route_keeps_explicit_roles_and_resets_only_incompatible_effort() {
        let mut team = Team::default();
        team.review.model = "p/pinned".into();
        team.implement.instructions = "Do not publish".into();
        team.explore.effort = Effort("deep-v2".into());
        let report = json!({"routes":{"implement":{"model":"p/a"},"explore":{"model":"p/b"}},
            "catalog":[{"id":"p/a","efforts":["high"]},{"id":"p/b","efforts":["deep-v2"]}]});
        let (next, _) = routed_team(&json!({"team":team}), &report).unwrap();
        assert_eq!(next.review, team.review);
        assert_eq!(next.implement.model, "p/a");
        assert_eq!(next.implement.instructions, "Do not publish");
        assert_eq!(next.implement.effort, Effort::default());
        assert_eq!(next.explore.effort, team.explore.effort);
    }
}
