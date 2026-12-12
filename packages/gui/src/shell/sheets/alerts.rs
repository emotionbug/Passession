//! Local notification history and delivery rules.

use chrono::{DateTime, Local, Utc};
use makepad_widgets::*;
use paseo_gui_core::CoreState;
use paseo_gui_platform::PlatformRoute;
use serde_json::{Value, json};

use crate::common::paint::{Font, rect};
use crate::common::{UiContext, json as j, tr, tr_args};
use crate::shell::activity::{self, HISTORY, Kind, RULES};
use crate::shell::sheets::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, hint, row, row_trailing, separator,
};
use crate::shell::ui::{Ui, Variant};
use crate::shell::{Page, PaseoShell, ShellRegion, commands, hosts, sidebar};
use crate::theme::ControlSize;

const PAGE: usize = 20;

fn label(key: &str) -> String {
    tr(&format!("notificationCenter.{key}"))
}

pub(crate) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext) {
    let sheet = AlertsSheet {
        state: (*ui.state).clone(),
        history: activity::history(&ui.state),
        page: View::History,
        search: Field::new("", &label("search")),
        query: String::new(),
        kind: None,
        choosing_kind: false,
        limit: PAGE,
        start: Field::new("", "22:00"),
        end: Field::new("", "07:00"),
        draft_dirty: false,
        invalid_hours: false,
        project_host: String::new(),
        targets: Vec::new(),
    };
    shell.data.overlays.open_sheet(Box::new(sheet));
    shell.invalidate_region(cx, ShellRegion::Overlays);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum View {
    History,
    Rules,
    Hosts,
    Projects,
}

struct AlertsSheet {
    state: CoreState,
    history: std::collections::VecDeque<Value>,
    page: View,
    search: Field,
    query: String,
    kind: Option<Kind>,
    choosing_kind: bool,
    limit: usize,
    start: Field,
    end: Field,
    draft_dirty: bool,
    invalid_hours: bool,
    project_host: String,
    /// One frame's hit-to-source mapping. These IDs never rely on a mutable list index.
    targets: Vec<(String, PlatformRoute)>,
}

fn time_field(value: &Value, default: u32) -> String {
    let minute = value
        .as_u64()
        .filter(|&m| m < 1440)
        .unwrap_or(u64::from(default));
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn parse_time(value: &str) -> Option<u32> {
    let (hours, minutes) = value.trim().split_once(':')?;
    if !(1..=2).contains(&hours.len())
        || minutes.len() != 2
        || !hours
            .bytes()
            .chain(minutes.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hours = hours.parse::<u32>().ok()?;
    let minutes = minutes.parse::<u32>().ok()?;
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

fn rules(state: &CoreState) -> &Value {
    &state["preferences"][RULES]
}

fn toggle(rules: &mut Value, path: &[&str]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let object = parents.iter().fold(rules, |value, &key| &mut value[key]);
    if object[*last] == false {
        object.as_object_mut().unwrap().remove(*last);
    } else {
        object[*last] = false.into();
    }
}

fn save_rules(ops: &mut SheetOps, rules: Value) {
    ops.effect(crate::common::UiEffect::SetPreference {
        key: RULES.into(),
        value: rules,
    });
}

fn action_row(ui: &mut Ui, cx: &mut Cx2d, r: Rect, id: &str, text: &str, glyph: &str) -> f64 {
    let (r, h) = row(ui, cx, r.pos.x, r.pos.y, r.size.x, Some(id), text, None);
    if !glyph.is_empty() {
        ui.icon(cx, row_trailing(r), glyph, 16.0, ui.p.muted);
    }
    h
}

fn choice(ui: &mut Ui, cx: &mut Cx2d, r: Rect, id: &str, title: &str, enabled: bool) -> f64 {
    let state = label(if enabled { "enabled" } else { "muted" });
    let text = tr_args(
        "notificationCenter.ruleState",
        &[("title", title), ("state", &state)],
    );
    let (r, h) = row(ui, cx, r.pos.x, r.pos.y, r.size.x, Some(id), &text, None);
    if enabled {
        ui.icon(cx, row_trailing(r), "check", 16.0, ui.p.accent);
    }
    h
}

fn project_label(project: &Value) -> &str {
    j::text_or(project, "projectDisplayName", j::text(project, "projectId"))
}

impl AlertsSheet {
    fn rule_fields(&mut self, cx: &mut Cx, value: &Value) {
        self.start
            .set_text(cx, &time_field(&value["quiet"]["start"], 22 * 60));
        self.end
            .set_text(cx, &time_field(&value["quiet"]["end"], 7 * 60));
        self.draft_dirty = false;
        self.invalid_hours = false;
    }

    fn draw_history(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        scope: &mut Scope,
        mut r: Rect,
        interactive: bool,
    ) -> f64 {
        let start = r.pos.y;
        let h = if ui.compact { 44.0 } else { 34.0 };
        let full = r.size.x;
        let half = (full - 8.0) * 0.5;
        ui.button(
            cx,
            rect(r.pos.x, r.pos.y, half, h),
            "alerts:test",
            &label("sendTest"),
            None,
            Variant::Secondary,
            ControlSize::Sm,
            interactive,
        );
        ui.button(
            cx,
            rect(r.pos.x + half + 8.0, r.pos.y, half, h),
            "alerts:rules",
            &label("rules"),
            None,
            Variant::Outline,
            ControlSize::Sm,
            interactive,
        );
        r.pos.y += h + 8.0;
        self.search.draw(cx, scope, rect(r.pos.x, r.pos.y, full, h));
        r.pos.y += h + 4.0;
        let kind_label = self
            .kind
            .map(Kind::label)
            .unwrap_or_else(|| label("allKinds"));
        r.pos.y += action_row(
            ui,
            cx,
            r,
            "alerts:choose-kind",
            &kind_label,
            if self.choosing_kind {
                "chevron-up"
            } else {
                "chevron-down"
            },
        );
        if self.choosing_kind {
            for kind in [
                None,
                Some(Kind::Approval),
                Some(Kind::Finished),
                Some(Kind::Failed),
                Some(Kind::Terminal),
                Some(Kind::Quota),
                Some(Kind::Test),
                Some(Kind::Push),
            ] {
                let id = format!("alerts:kind:{}", kind.map_or("all", Kind::key));
                let text = kind.map(Kind::label).unwrap_or_else(|| label("allKinds"));
                r.pos.y += action_row(
                    ui,
                    cx,
                    r,
                    &id,
                    &text,
                    if self.kind == kind { "check" } else { "" },
                );
            }
        }
        r.pos.y += separator(ui, cx, r.pos.x, r.pos.y, full);
        let has_history = !self.history.is_empty();
        let mut found = 0;
        let mut targets = std::mem::take(&mut self.targets);
        targets.clear();
        for item in &self.history {
            let Some(kind) = Kind::parse(j::text(item, "kind")) else {
                continue;
            };
            if self.kind.is_some_and(|filter| filter != kind) {
                continue;
            }
            let host_id = j::text(item, "host");
            let host = activity::exact_host(&self.state, host_id);
            let host_title = host.map(|h| h.display_label()).unwrap_or_else(|| {
                if host_id.is_empty() {
                    String::new()
                } else {
                    label("unknownHost")
                }
            });
            let project_id = j::text(item, "project");
            let project = host
                .and_then(|h| {
                    h.projects()
                        .iter()
                        .find(|p| j::text(p, "projectId") == project_id)
                })
                .map(|p| project_label(p))
                .or_else(|| {
                    host.and_then(|h| h.workspace(j::text(item, "workspace")))
                        .map(|w| j::text(w, "projectDisplayName"))
                })
                .unwrap_or("");
            let agent = j::text(item, "agent");
            let session = host
                .and_then(|h| h.agent(agent))
                .map(|a| j::text(a, "title"))
                .unwrap_or("");
            let title = kind.label();
            let outcome = j::text(item, "outcome");
            let status = match outcome {
                "notSelected" | "viewing" | "filtered" | "quiet" | "background" | "requested"
                | "accepted" | "opened" | "permission" | "unavailable" | "failed" => {
                    label(&format!("outcome.{outcome}"))
                }
                _ => continue,
            };
            if !self.query.is_empty()
                && ![
                    host_title.as_str(),
                    host_id,
                    project,
                    project_id,
                    session,
                    agent,
                    &title,
                    &status,
                ]
                .iter()
                .any(|value| value.to_lowercase().contains(&self.query))
            {
                continue;
            }
            found += 1;
            if found > self.limit {
                break;
            }
            let time = item["at"]
                .as_i64()
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .map(|time| {
                    time.with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            let route = activity::source_route(item);
            let id = format!("alerts:source:{}", j::text(item, "key"));
            let source = [host_title.as_str(), project, session]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let detail = [status.as_str(), &time, &source]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let error =
                matches!(outcome, "failed" | "unavailable" | "permission") || kind == Kind::Failed;
            let color = if error { ui.p.danger } else { ui.p.foreground };
            let (hit, height) = row(
                ui,
                cx,
                r.pos.x,
                r.pos.y,
                full,
                route.as_ref().map(|_| id.as_str()),
                &title,
                Some(color),
            );
            if let Some(route) = route {
                ui.icon(cx, row_trailing(hit), "chevron-right", 16.0, ui.p.muted);
                targets.push((id, route));
            }
            r.pos.y += height;
            r.pos.y += hint(ui, cx, r.pos.x, r.pos.y, full, &detail, error);
            r.pos.y += separator(ui, cx, r.pos.x, r.pos.y, full);
        }
        self.targets = targets;
        if found == 0 {
            let empty = label(if has_history { "noMatches" } else { "empty" });
            r.pos.y += hint(ui, cx, r.pos.x, r.pos.y, full, &empty, false);
        } else if found > self.limit {
            r.pos.y += action_row(ui, cx, r, "alerts:more", &label("more"), "chevron-down");
        }
        if has_history {
            r.pos.y += action_row(ui, cx, r, "alerts:clear", &label("clear"), "trash-2");
        }
        r.pos.y += hint(ui, cx, r.pos.x, r.pos.y, full, &label("historyHint"), false);
        r.pos.y - start
    }

    fn draw_rules(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        scope: &mut Scope,
        mut r: Rect,
        interactive: bool,
    ) -> f64 {
        let start = r.pos.y;
        let value = rules(&self.state);
        r.pos.y += hint(
            ui,
            cx,
            r.pos.x,
            r.pos.y,
            r.size.x,
            &label("rulesHint"),
            false,
        );
        for kind in Kind::ATTENTION {
            let id = format!("alerts:rule-kind:{}", kind.key());
            r.pos.y += choice(
                ui,
                cx,
                r,
                &id,
                &kind.label(),
                value["kinds"][kind.key()] != false,
            );
        }
        r.pos.y += action_row(
            ui,
            cx,
            r,
            "alerts:hosts",
            &label("hostProject"),
            "chevron-right",
        );
        r.pos.y += separator(ui, cx, r.pos.x, r.pos.y, r.size.x);
        r.pos.y += choice(
            ui,
            cx,
            r,
            "alerts:quiet",
            &label("quiet"),
            value["quiet"]["enabled"] == true,
        );
        r.pos.y += hint(
            ui,
            cx,
            r.pos.x,
            r.pos.y,
            r.size.x,
            &label("quietHint"),
            false,
        );
        let h = if ui.compact { 44.0 } else { 34.0 };
        let half = (r.size.x - 8.0) * 0.5;
        let spec = ui.spec(Font::Regular, 13.0, ui.p.muted);
        ui.text(
            cx,
            rect(r.pos.x, r.pos.y, half, 20.0),
            spec,
            &label("start"),
        );
        ui.text(
            cx,
            rect(r.pos.x + half + 8.0, r.pos.y, half, 20.0),
            spec,
            &label("end"),
        );
        r.pos.y += 22.0;
        self.start.draw(cx, scope, rect(r.pos.x, r.pos.y, half, h));
        self.end
            .draw(cx, scope, rect(r.pos.x + half + 8.0, r.pos.y, half, h));
        r.pos.y += h + 8.0;
        ui.button(
            cx,
            rect(r.pos.x, r.pos.y, r.size.x, h),
            "alerts:save-hours",
            &label("saveHours"),
            None,
            Variant::Secondary,
            ControlSize::Sm,
            interactive && self.draft_dirty,
        );
        r.pos.y += h + 4.0;
        if self.invalid_hours {
            r.pos.y += hint(
                ui,
                cx,
                r.pos.x,
                r.pos.y,
                r.size.x,
                &label("invalidHours"),
                true,
            );
        }
        if cfg!(any(target_os = "android", target_os = "ios")) {
            r.pos.y += hint(
                ui,
                cx,
                r.pos.x,
                r.pos.y,
                r.size.x,
                &label("backgroundHint"),
                false,
            );
        }
        r.pos.y += action_row(
            ui,
            cx,
            r,
            "alerts:settings",
            &label("settings"),
            "chevron-right",
        );
        r.pos.y - start
    }

    fn draw_sources(&self, cx: &mut Cx2d, ui: &mut Ui, mut r: Rect) -> f64 {
        let start = r.pos.y;
        let value = rules(&self.state);
        if self.page == View::Hosts {
            let hosts = hosts::hosts(&self.state);
            if hosts.is_empty() {
                r.pos.y += hint(ui, cx, r.pos.x, r.pos.y, r.size.x, &label("noHosts"), false);
            }
            for host in hosts {
                let id = host.server_id();
                if id.is_empty() {
                    continue;
                }
                r.pos.y += choice(
                    ui,
                    cx,
                    r,
                    &format!("alerts:mute-host:{id}"),
                    &host.display_label(),
                    value["hosts"][id] != false,
                );
                r.pos.y += action_row(
                    ui,
                    cx,
                    r,
                    &format!("alerts:projects:{id}"),
                    &label("projects"),
                    "chevron-right",
                );
                r.pos.y += separator(ui, cx, r.pos.x, r.pos.y, r.size.x);
            }
        } else if let Some(host) = activity::exact_host(&self.state, &self.project_host) {
            let projects = sidebar::projects(&host);
            if value["hosts"][&self.project_host] == false {
                r.pos.y += hint(
                    ui,
                    cx,
                    r.pos.x,
                    r.pos.y,
                    r.size.x,
                    &label("hostMuted"),
                    false,
                );
            }
            if projects.is_empty() {
                r.pos.y += hint(
                    ui,
                    cx,
                    r.pos.x,
                    r.pos.y,
                    r.size.x,
                    &label("noProjects"),
                    false,
                );
            }
            for project in &projects {
                let id = j::text(project, "projectId");
                if id.is_empty() {
                    continue;
                }
                r.pos.y += choice(
                    ui,
                    cx,
                    r,
                    &format!("alerts:mute-project:{id}"),
                    project_label(project),
                    value["projects"][&self.project_host][id] != false,
                );
            }
        } else {
            r.pos.y += hint(
                ui,
                cx,
                r.pos.x,
                r.pos.y,
                r.size.x,
                &label("sourceUnavailable"),
                true,
            );
        }
        r.pos.y - start
    }
}

impl Sheet for AlertsSheet {
    fn title(&self) -> String {
        match self.page {
            View::History => label("title"),
            View::Rules => label("rules"),
            View::Hosts => label("hostProject"),
            View::Projects => activity::exact_host(&self.state, &self.project_host)
                .map(|host| host.display_label())
                .unwrap_or_else(|| label("projects")),
        }
    }

    fn sync(&mut self, _shell: &PaseoShell, state: &CoreState) {
        if !std::sync::Arc::ptr_eq(&self.state.prefs, &state.prefs)
            && self.state.prefs.get(HISTORY) != state.prefs.get(HISTORY)
        {
            self.history = activity::history(state);
        }
        if !std::sync::Arc::ptr_eq(&self.state.prefs, &state.prefs)
            || !std::sync::Arc::ptr_eq(&self.state.directories, &state.directories)
            || self.state["revisions"] != state["revisions"]
        {
            self.state = state.clone();
        }
    }

    fn can_go_back(&self) -> bool {
        self.page != View::History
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
        let r = rect(x, y, w, 0.0);
        match self.page {
            View::History => self.draw_history(cx, ui, scope, r, interactive),
            View::Rules => self.draw_rules(cx, ui, scope, r, interactive),
            View::Hosts | View::Projects => self.draw_sources(cx, ui, r),
        }
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        match self.page {
            View::History => {
                if let Some(FieldEvent::Changed(text) | FieldEvent::Returned(text)) =
                    self.search.handle_event(cx, event, scope)
                {
                    self.query = text.trim().to_lowercase();
                    self.limit = PAGE;
                }
            }
            View::Rules => {
                let start = self.start.handle_event(cx, event, scope);
                let end = self.end.handle_event(cx, event, scope);
                if start.is_some() || end.is_some() {
                    self.draft_dirty = true;
                    self.invalid_hours = false;
                }
            }
            _ => {}
        }
        SheetFlow::Stay
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        match id {
            "sheet:back" => {
                self.page = match self.page {
                    View::History => return SheetFlow::Close,
                    View::Rules => View::History,
                    View::Hosts => View::Rules,
                    View::Projects => View::Hosts,
                };
            }
            "alerts:test" => {
                self.kind = Some(Kind::Test);
                self.choosing_kind = false;
                self.query.clear();
                self.search.set_text(cx, "");
                self.limit = PAGE;
                activity::test_notification();
            }
            "alerts:rules" => {
                self.rule_fields(cx, rules(&ops.state));
                self.page = View::Rules;
            }
            "alerts:hosts" => self.page = View::Hosts,
            "alerts:more" => self.limit += PAGE,
            "alerts:choose-kind" => self.choosing_kind = !self.choosing_kind,
            "alerts:clear" => {
                return SheetFlow::Push(Box::new(ConfirmSheet::new(
                    ops,
                    &label("clear"),
                    &label("clearHint"),
                    &label("clear"),
                    true,
                    "clear",
                )));
            }
            "alerts:settings" => {
                ops.run(|shell, cx, ui| {
                    crate::shell::overlays::dismiss_all(shell, cx, ui);
                    commands::show_page(
                        shell,
                        cx,
                        Page::Settings {
                            host_id: None,
                            page: "notifications".into(),
                        },
                    );
                });
                return SheetFlow::Stay;
            }
            "alerts:quiet" | "alerts:save-hours" => {
                let mut value = rules(&ops.state).clone();
                let was_enabled = value["quiet"]["enabled"] == true;
                let enabled = if id == "alerts:quiet" {
                    !was_enabled
                } else {
                    was_enabled
                };
                if id == "alerts:quiet" && !enabled {
                    value["quiet"]["enabled"] = false.into();
                } else {
                    let parsed = parse_time(&self.start.text()).zip(parse_time(&self.end.text()));
                    let Some((start, end)) = parsed.filter(|(start, end)| start != end) else {
                        self.invalid_hours = true;
                        return SheetFlow::Stay;
                    };
                    value["quiet"] = json!({"enabled":enabled,"start":start,"end":end});
                    self.rule_fields(cx, &value);
                }
                save_rules(ops, value);
            }
            _ => {
                if let Some(kind) = id.strip_prefix("alerts:kind:") {
                    self.kind = Kind::parse(kind);
                    self.choosing_kind = false;
                    self.limit = PAGE;
                } else if let Some(kind) = id.strip_prefix("alerts:rule-kind:") {
                    let mut value = rules(&ops.state).clone();
                    toggle(&mut value, &["kinds", kind]);
                    save_rules(ops, value);
                } else if let Some(host) = id.strip_prefix("alerts:projects:") {
                    self.project_host = host.to_string();
                    self.page = View::Projects;
                } else if let Some(host) = id.strip_prefix("alerts:mute-host:") {
                    let mut value = rules(&ops.state).clone();
                    toggle(&mut value, &["hosts", host]);
                    save_rules(ops, value);
                } else if let Some(project) = id.strip_prefix("alerts:mute-project:") {
                    let mut value = rules(&ops.state).clone();
                    toggle(&mut value, &["projects", &self.project_host, project]);
                    save_rules(ops, value);
                } else if let Some((_, route)) = self.targets.iter().find(|(hit, _)| hit == id) {
                    let host = match route {
                        PlatformRoute::Agent { server_id, .. }
                        | PlatformRoute::ExecutionLog { server_id, .. }
                        | PlatformRoute::HostNewTab { server_id }
                        | PlatformRoute::HostUsage { server_id } => server_id,
                        PlatformRoute::Project { .. } => return SheetFlow::Stay,
                    };
                    match activity::exact_host(&ops.state, host) {
                        None => {
                            ops.toast(label("sourceUnavailable"), true);
                        }
                        Some(host) if !host.connected() => {
                            ops.toast(label("sourceOffline"), true);
                        }
                        Some(_) => {
                            let route = route.clone();
                            ops.run(move |shell, cx, ui| {
                                crate::shell::overlays::dismiss_all(shell, cx, ui);
                                if !commands::open_route(shell, cx, ui, &route) {
                                    crate::shell::overlays::toast(
                                        &mut shell.data.overlays,
                                        cx,
                                        label("sourceUnavailable"),
                                        true,
                                    );
                                }
                            });
                            return SheetFlow::Stay;
                        }
                    }
                }
            }
        }
        SheetFlow::Stay
    }

    fn on_deliver(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        answer: &Value,
        _ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag == "clear" && *answer == true {
            activity::clear_history();
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_center_clock_input_rejects_ambiguous_and_invalid_times() {
        assert_eq!(parse_time(" 7:05 "), Some(425));
        for invalid in ["24:00", "22:60", "+8:00", "7:5", "7:05:00", "seven", ""] {
            assert_eq!(parse_time(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn notification_center_project_toggles_preserve_other_host_and_kind_rules() {
        let mut value = json!({"kinds":{"approval":false},"projects":{"other":{"repo":false}}});
        toggle(&mut value, &["projects", "office", "repo"]);
        toggle(&mut value, &["projects", "office", "repo"]);
        assert_eq!(value["projects"]["other"]["repo"], false);
        assert_eq!(value["kinds"]["approval"], false);
        assert!(value["projects"]["office"].get("repo").is_none());
    }
}
