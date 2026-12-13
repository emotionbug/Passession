//! Configuration and review only. Neither a new task nor opening a draft sends a prompt.
use chrono::{DateTime, Local};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use super::handoff::reviewed_draft;
use super::inbox::{action, open_destination};
use super::{Sheet, SheetFlow, SheetOps, apply_ops, desk, hint, separator};
use crate::common::{PanelTarget, UiContext, json as j, tr, tr_args};
use crate::shell::{PaseoShell, ui::Ui};

const WATCH: [&str; 3] = ["issue", "failedCi", "comment"];
const SESSION: [&str; 3] = ["finished", "error", "permission"];
const CHANNELS: [&str; 3] = ["ntfy", "discord", "telegram"];

pub(crate) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = desk::binding::Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut ops = SheetOps::new(ui);
    let mut sheet = Signals {
        owner,
        location: desk::location(ui, &target),
        target,
        snapshot: Value::Null,
        choices: Choices::default(),
        screen: Screen::Overview,
        pending: false,
        error: None,
    };
    sheet.request(&mut ops, json!({"action":"list"}), "list");
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

fn label(key: &str) -> String {
    tr(&format!("signals.{key}"))
}

fn stamp(row: &Value) -> String {
    DateTime::from_timestamp_millis(j::int(row, "at", 0))
        .map(|at| {
            at.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn task_label(task: &Value) -> String {
    let mut text = format!(
        "{} · {} #{}",
        label(j::text(task, "kind")),
        j::text(task, "repository"),
        j::int(task, "number", 0)
    );
    if let Some(comment) = task["comment"].as_u64() {
        text.push_str(&format!(" · {comment}"));
    }
    text
}

#[derive(Default)]
struct Choices {
    watch: BTreeSet<&'static str>,
    notify: BTreeSet<&'static str>,
    channels: BTreeMap<&'static str, String>,
}

impl Choices {
    fn from_snapshot(snapshot: &Value) -> Self {
        let choices = &snapshot["choices"];
        let watch = WATCH
            .into_iter()
            .filter(|&kind| j::array(choices, "watch").iter().any(|v| v == kind))
            .collect();
        let notify = SESSION
            .into_iter()
            .chain(WATCH)
            .filter(|&kind| j::array(choices, "notify").iter().any(|v| v == kind))
            .collect();
        let channels = CHANNELS
            .into_iter()
            .filter_map(|channel| {
                Some((channel, choices["channels"][channel].as_str()?.to_owned()))
            })
            .collect();
        Self {
            watch,
            notify,
            channels,
        }
    }

    fn toggle(&mut self, id: &str, snapshot: &Value) {
        if let Some(key) = id.strip_prefix("watch:")
            && let Some(kind) = WATCH.into_iter().find(|&k| k == key)
        {
            if self.watch.remove(kind) {
                self.notify.remove(kind);
            } else if snapshot["origin"].is_string() {
                self.watch.insert(kind);
            }
        }
        if snapshot["canDeliver"] != true {
            return;
        }
        if let Some(key) = id.strip_prefix("notify:")
            && let Some(kind) = SESSION
                .into_iter()
                .chain(self.watch.iter().copied())
                .find(|&k| k == key)
            && !self.notify.remove(kind)
        {
            self.notify.insert(kind);
        }
        if let Some(key) = id.strip_prefix("channel:")
            && let Some(channel) = CHANNELS.into_iter().find(|&c| c == key)
            && self.channels.remove(channel).is_none()
            && let Some(pin) = snapshot["available"][channel].as_str()
        {
            self.channels.insert(channel, pin.into());
        }
    }

    fn problem(&self, snapshot: &Value) -> Option<String> {
        if !self.watch.is_empty() && !snapshot["origin"].is_string() {
            return Some(label("noOrigin"));
        }
        if self.notify.is_empty() != self.channels.is_empty() {
            return Some(label("incomplete"));
        }
        if self
            .channels
            .iter()
            .any(|(&channel, pin)| snapshot["available"][channel].as_str() != Some(pin.as_str()))
        {
            return Some(label("changed"));
        }
        None
    }

    fn save(&self, snapshot: &Value) -> Value {
        let repository = (!self.watch.is_empty()).then(|| j::text(snapshot, "origin"));
        json!({"action":"save", "revision": snapshot["revision"], "approveDelivery": true,
            "choices": {"repository":repository, "watch":self.watch, "notify":self.notify, "channels":self.channels}})
    }

    fn summary(&self, repo: &str) -> String {
        let mut lines = Vec::new();
        if !self.watch.is_empty() {
            lines.push(format!("{} · {repo}", label("monitor")));
            lines.extend(self.watch.iter().map(|&kind| label(kind)));
        }
        if self.channels.is_empty() {
            lines.push(label("off"));
        } else {
            lines.push(label("deliver"));
            lines.extend(self.notify.iter().map(|&kind| label(kind)));
            for (channel, pin) in &self.channels {
                lines.push(format!(
                    "{} · {}",
                    label(channel),
                    pin.chars().take(10).collect::<String>()
                ));
            }
        }
        lines.join("\n")
    }
}

#[derive(PartialEq)]
enum Screen {
    Overview,
    Edit,
    Review,
}

struct Signals {
    location: String,
    owner: desk::binding::Session,
    target: PanelTarget,
    snapshot: Value,
    choices: Choices,
    screen: Screen,
    pending: bool,
    error: Option<String>,
}

fn current_task<'a>(snapshot: &Value, current: &'a Value, key: &str) -> Option<&'a Value> {
    if current["revision"] != snapshot["revision"]
        || !current["origin"].is_string()
        || current["origin"] != snapshot["origin"]
    {
        return None;
    }
    let selected = j::array(snapshot, "tasks")
        .iter()
        .find(|t| t["id"] == key)?;
    j::array(current, "tasks")
        .iter()
        .find(|t| *t == selected && t["repository"] == current["origin"])
}

impl Signals {
    fn request(&mut self, ops: &mut SheetOps, input: Value, tag: &str) {
        self.pending = self.owner.live(&ops.state, &self.target).is_some()
            && desk::request(ops, &self.target, "signals", input, tag);
        self.error = (!self.pending).then(|| tr("work.unavailable"));
    }

    fn draw_settings(&self, ui: &mut Ui, cx: &mut Cx2d, x: f64, y: f64, w: f64) -> f64 {
        let mut top = y;
        let snapshot = &self.snapshot;
        let choices = &self.choices;
        let origin = j::text(snapshot, "origin");
        top += hint(ui, cx, x, top, w, &label("watchHelp"), false);
        if !origin.is_empty() {
            top += hint(ui, cx, x, top, w, origin, false);
        } else {
            top += hint(ui, cx, x, top, w, &label("noOrigin"), true);
        }
        for kind in WATCH {
            let selected = choices.watch.contains(kind);
            if selected || !origin.is_empty() {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &format!("watch:{kind}"),
                    if selected { "check" } else { "plus" },
                    &label(kind),
                );
            }
        }
        top += separator(ui, cx, x, top, w);
        if snapshot["canDeliver"] == true {
            top += hint(ui, cx, x, top, w, &label("privacy"), false);
            for kind in SESSION.into_iter().chain(choices.watch.iter().copied()) {
                let selected = choices.notify.contains(kind);
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &format!("notify:{kind}"),
                    if selected { "check" } else { "plus" },
                    &label(kind),
                );
            }
            top += separator(ui, cx, x, top, w);
            top += hint(ui, cx, x, top, w, &label("destinations"), false);
            for channel in CHANNELS {
                let selected = choices.channels.contains_key(channel);
                if selected || snapshot["available"][channel].is_string() {
                    top += action(
                        ui,
                        cx,
                        x,
                        top,
                        w,
                        &format!("channel:{channel}"),
                        if selected { "check" } else { "plus" },
                        &label(channel),
                    );
                } else {
                    let unavailable = tr_args("signals.missing", &[("channel", &label(channel))]);
                    top += hint(ui, cx, x, top, w, &unavailable, false);
                }
            }
            top += hint(ui, cx, x, top, w, &label("setup"), false);
        } else {
            top += hint(ui, cx, x, top, w, &label("admin"), false);
        }
        if let Some(error) = choices.problem(snapshot) {
            top += hint(ui, cx, x, top, w, &error, true);
        } else {
            top += action(ui, cx, x, top, w, "review", "file-text", &label("review"));
        }
        top - y
    }

    fn overview(&self, ui: &mut Ui, cx: &mut Cx2d, x: f64, y: f64, w: f64) -> f64 {
        let mut top = y;
        let data = &self.snapshot;
        top += action(ui, cx, x, top, w, "reload", "refresh-cw", &label("reload"));
        if !data.is_object() {
            return top - y;
        }
        if data["canDeliver"] == true || self.choices.channels.is_empty() {
            top += action(ui, cx, x, top, w, "edit", "bell", &label("edit"));
        } else {
            top += hint(ui, cx, x, top, w, &label("admin"), false);
        }
        let repo = j::text(&data["choices"], "repository");
        top += hint(ui, cx, x, top, w, &self.choices.summary(repo), false);
        if !repo.is_empty() && repo != j::text(data, "origin") {
            top += hint(ui, cx, x, top, w, &label("originChanged"), true);
        }
        if let Some(problem) = self.choices.problem(data) {
            top += hint(ui, cx, x, top, w, &problem, true);
        }
        if data["poll"].is_object() {
            let poll = &data["poll"];
            let status = j::text(poll, "status");
            let text = format!("{} · {}", stamp(poll), label(status));
            top += hint(ui, cx, x, top, w, &text, status != "ready");
        } else if !repo.is_empty() {
            top += hint(ui, cx, x, top, w, &label("waiting"), false);
        }
        for channel in CHANNELS {
            let receipt = &data["delivery"][channel];
            if receipt.is_object() {
                let status = j::text(receipt, "status");
                let text = format!(
                    "{} · {} · {} · {}",
                    stamp(receipt),
                    label(channel),
                    label(j::text(receipt, "kind")),
                    label(status)
                );
                top += hint(ui, cx, x, top, w, &text, status != "sent");
            }
        }
        top += separator(ui, cx, x, top, w);
        let tasks = j::array(data, "tasks");
        top += hint(
            ui,
            cx,
            x,
            top,
            w,
            &label(if tasks.is_empty() { "empty" } else { "tasks" }),
            false,
        );
        for task in tasks {
            let id = j::text(task, "id");
            let text = format!("{}\n{}", task_label(task), stamp(task));
            top += hint(ui, cx, x, top, w, &text, false);
            if task["repository"] == data["origin"] {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &format!("draft:{id}"),
                    "file-text",
                    &label("draft"),
                );
            }
            top += action(
                ui,
                cx,
                x,
                top,
                w,
                &format!("dismiss:{id}"),
                "check",
                &label("dismiss"),
            );
            top += separator(ui, cx, x, top, w);
        }
        top - y
    }
}

impl Sheet for Signals {
    fn title(&self) -> String {
        match self.screen {
            Screen::Overview => tr("desk.signals"),
            Screen::Edit => label("edit"),
            Screen::Review => label("review"),
        }
    }

    fn max_width(&self) -> f64 {
        640.0
    }

    fn can_go_back(&self) -> bool {
        !self.pending && self.screen != Screen::Overview
    }

    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        _: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        _: bool,
    ) -> f64 {
        let mut top = y + hint(ui, cx, x, y, w, &self.location, false);
        if let Some(title) = self.target.title.as_deref().filter(|t| !t.is_empty()) {
            top += hint(ui, cx, x, top, w, title, false);
        }
        if self.pending {
            return top - y + hint(ui, cx, x, top, w, &label("busy"), false);
        }
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        match self.screen {
            Screen::Overview => top += self.overview(ui, cx, x, top, w),
            Screen::Edit => top += self.draw_settings(ui, cx, x, top, w),
            Screen::Review => {
                let summary = self.choices.summary(j::text(&self.snapshot, "origin"));
                top += hint(ui, cx, x, top, w, &summary, false);
                top += hint(ui, cx, x, top, w, &label("scope"), false);
                let save = if self.choices.channels.is_empty() {
                    "save"
                } else {
                    "approve"
                };
                if save == "approve" {
                    top += hint(ui, cx, x, top, w, &label("privacy"), false);
                }
                top += action(ui, cx, x, top, w, "save", "check", &label(save));
            }
        }
        top - y
    }

    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        match (&self.screen, id) {
            (Screen::Edit, "sheet:back") => {
                self.choices = Choices::from_snapshot(&self.snapshot);
                self.screen = Screen::Overview;
            }
            (Screen::Review, "sheet:back") => self.screen = Screen::Edit,
            (Screen::Overview, "reload") => self.request(ops, json!({"action":"list"}), "list"),
            (Screen::Overview, "edit") => self.screen = Screen::Edit,
            (Screen::Edit, "review") if self.choices.problem(&self.snapshot).is_none() => {
                self.screen = Screen::Review
            }
            (Screen::Review, "save") => {
                self.request(ops, self.choices.save(&self.snapshot), "save")
            }
            (Screen::Edit, _) => self.choices.toggle(id, &self.snapshot),
            (Screen::Overview, _) => {
                let Some((action, key)) = id.split_once(':') else {
                    return SheetFlow::Stay;
                };
                let Some(task) = j::array(&self.snapshot, "tasks")
                    .iter()
                    .find(|task| task["id"] == key)
                else {
                    return SheetFlow::Stay;
                };
                if action == "dismiss" {
                    self.request(ops, json!({"action":"dismiss", "revision":self.snapshot["revision"], "task":key}), "dismiss");
                } else if action == "draft" && task["repository"] == self.snapshot["origin"] {
                    self.request(ops, json!({"action":"list"}), id);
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
        self.pending = false;
        if self.owner.live(&ops.state, &self.target).is_none() {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        match desk::result(ops, &self.target, result) {
            Ok(data) => {
                if let Some(key) = tag.strip_prefix("draft:") {
                    if let Some(task) = current_task(&self.snapshot, data, key) {
                        let title = task_label(task);
                        let prompt = tr_args("signals.prompt", &[("task", &title)]);
                        let draft =
                            reviewed_draft(&self.target, title, prompt, &self.owner.provider, None);
                        open_destination(ops, draft);
                        return SheetFlow::Close;
                    }
                    self.error = Some(tr("work.unavailable"));
                }
                self.snapshot = data.clone();
                self.choices = Choices::from_snapshot(data);
                self.screen = Screen::Overview;
                if matches!(tag, "save" | "dismiss") {
                    ops.toast(
                        label(if tag == "save" { "saved" } else { "dismissed" }),
                        false,
                    );
                }
            }
            Err(error) => self.error = Some(error),
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_requires_the_reviewed_task_and_current_origin() {
        let snapshot = json!({"revision":"r","origin":"org/project",
            "tasks":[{"id":"a","repository":"org/project","number":42}]});
        let mut current = snapshot.clone();
        assert!(current_task(&snapshot, &current, "a").is_some());
        current["origin"] = "org/replacement".into();
        assert!(current_task(&snapshot, &current, "a").is_none());
        current["origin"] = snapshot["origin"].clone();
        current["tasks"][0]["number"] = json!(43);
        assert!(current_task(&snapshot, &current, "a").is_none());
        current["tasks"] = json!([]);
        assert!(current_task(&snapshot, &current, "a").is_none());
    }

    #[test]
    fn removing_watch_revokes_dependent_alert_and_changed_destinations_need_reselection() {
        let data = json!({"origin":"org/project", "canDeliver":true, "available":{"ntfy":"new"},
            "choices":{"watch":["issue"], "notify":["issue","error"], "channels":{"ntfy":"old"}}});
        let mut choices = Choices::from_snapshot(&data);
        choices.toggle("watch:issue", &data);
        assert_eq!(choices.notify, BTreeSet::from(["error"]));
        assert!(choices.problem(&data).is_some());
        choices.toggle("channel:ntfy", &data);
        assert!(choices.problem(&data).is_some());
        choices.toggle("channel:ntfy", &data);
        assert!(choices.problem(&data).is_none());
        let input = choices.save(&data);
        assert!(input["choices"]["repository"].is_null());
        assert_eq!(input["choices"]["channels"]["ntfy"], "new");
    }
}
