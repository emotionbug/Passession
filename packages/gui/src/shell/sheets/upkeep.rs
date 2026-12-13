//! Project maintenance is opt-in. A proposal opens a separate, unsent draft
//! only after the host checks the report revision and its source fingerprints.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, apply_ops, desk,
    handoff::{ModelPicker, destinations, reviewed_draft},
    inbox,
    workflows::Body,
};
use crate::common::{PanelTarget, UiContext, json as j, tr};
use crate::shell::{PsessShell, response_message, ui::Ui};
use chrono::{DateTime, Local};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = desk::binding::Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Upkeep {
        owner,
        location: desk::location(ui, &target),
        target,
        data: Value::Null,
        editor: None,
        finding: None,
        error: None,
        pending: false,
        confirm: None,
        timer: None,
        refresh: false,
        generation: 0,
    };
    let mut ops = SheetOps::new(ui);
    sheet.request(&mut ops, json!({"action":"get"}), false);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

fn label(key: &str) -> String {
    tr(&format!("upkeep.{key}"))
}
fn time(value: &Value) -> String {
    value
        .as_i64()
        .and_then(DateTime::from_timestamp_millis)
        .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}
fn list(value: &Value, key: &str) -> String {
    j::array(value, key)
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}
fn lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}
fn cadence(days: i64) -> String {
    label(&format!("days{days}"))
}
fn summary(settings: &Value) -> String {
    let mut text = format!(
        "{} · {} · {}\n{}\n{}",
        j::text(settings, "provider"),
        j::text(settings, "model"),
        cadence(j::int(settings, "days", 7)),
        label("files"),
        list(settings, "files")
    );
    if !j::array(settings, "packages").is_empty() {
        text.push_str(&format!(
            "\n{}\n{}",
            label("registry"),
            list(settings, "packages")
        ));
    }
    if let Some(constraints) = settings["constraints"].as_str().filter(|v| !v.is_empty()) {
        text.push_str(&format!("\n{}\n{constraints}", label("constraints")));
    }
    text
}
fn busy(data: &Value) -> bool {
    matches!(j::text(&data["last"], "status"), "running" | "stopping")
}
fn here(data: &Value, target: &PanelTarget) -> bool {
    data["workspaceId"] == target.workspace_id && data["cwd"] == target.cwd
}

struct Editor {
    files: Field,
    packages: Field,
    constraints: Field,
    days: i64,
    enabled: bool,
    picker: ModelPicker,
    search: Field,
    query: String,
    choosing: bool,
    loading: bool,
}

impl Editor {
    fn new(data: &Value) -> Self {
        let settings = &data["settings"];
        Self {
            files: Field::new(&list(settings, "files"), &label("examples")).multiline(),
            packages: Field::new(
                &list(settings, "packages"),
                "cargo:serde\nnpm:typescript\npypi:requests",
            )
            .multiline(),
            constraints: Field::new(j::text(settings, "constraints"), &label("constraintsHint"))
                .multiline(),
            days: j::int(settings, "days", 7),
            enabled: data["next"].is_number(),
            picker: ModelPicker::default(),
            search: Field::new("", &tr("modelSelector.searchAllPlaceholder")),
            query: String::new(),
            choosing: false,
            loading: false,
        }
    }

    fn input(&self) -> Result<Value, String> {
        let choice = self
            .picker
            .current()
            .ok_or_else(|| tr("desk.errors.model"))?;
        let paths = self.files.text();
        let files = lines(&paths);
        let names = self.packages.text();
        let packages = lines(&names);
        let constraints = self.constraints.text();
        if !(1..=8).contains(&files.len()) || packages.len() > 5 || constraints.trim().len() > 2048
        {
            return Err(label("limits"));
        }
        Ok(
            json!({"action":"save", "enabled":self.enabled, "settings":{"provider":choice.provider, "model":choice.model, "days":self.days, "files":files, "packages":packages, "constraints":constraints.trim()}}),
        )
    }

    fn draw(&mut self, b: &mut Body<'_, '_, '_, '_>, scope: &mut Scope) {
        if self.choosing {
            b.field(scope, &mut self.search, &label("choose"), false);
            let mut count = 0;
            for (i, m) in self.picker.choices.iter().enumerate() {
                let text = format!("{} · {} · {}", m.provider_label, m.label, m.model);
                if !self.query.is_empty() && !text.to_lowercase().contains(&self.query) {
                    continue;
                }
                if count == 36 {
                    b.note(&tr("handoff.searchMore"), false);
                    break;
                }
                count += 1;
                b.action(
                    &self.picker.row_id(i),
                    if self.picker.selected == Some(i) {
                        "check"
                    } else {
                        "bot"
                    },
                    &text,
                );
            }
            if count == 0 {
                b.note(&tr("handoff.noModels"), false);
            }
            return;
        }
        b.note(&label("scope"), false);
        if self.loading {
            b.note(&tr("work.loading"), false);
        } else if self.picker.choices.is_empty() {
            b.note(&tr("handoff.noModels"), true);
            b.action("catalog", "refresh-cw", &tr("reviewCenter.refresh"));
        } else {
            b.action("choose", "bot", &label("choose"));
            if let Some(m) = self.picker.current() {
                b.note(&format!("{} · {}", m.provider_label, m.model), false);
            } else {
                b.note(&tr("desk.errors.model"), true);
            }
        }
        b.field(scope, &mut self.files, &label("files"), true);
        b.note(&label("limits"), false);
        b.field(scope, &mut self.packages, &label("packages"), true);
        b.note(&label("registry"), false);
        b.field(scope, &mut self.constraints, &label("constraints"), true);
        b.divider();
        b.action(
            "enabled",
            if self.enabled { "check" } else { "pause" },
            &label(if self.enabled { "automatic" } else { "manual" }),
        );
        for days in [1, 7, 14, 30] {
            b.action(
                &format!("day:{days}"),
                if self.days == days {
                    "check"
                } else {
                    "calendar-clock"
                },
                &cadence(days),
            );
        }
        if self.picker.current().is_some() {
            b.action("save", "check", &label("save"));
        }
    }
}

struct Upkeep {
    target: PanelTarget,
    owner: desk::binding::Session,
    location: String,
    data: Value,
    editor: Option<Editor>,
    finding: Option<usize>,
    pending: bool,
    confirm: Option<Value>,
    error: Option<String>,
    timer: Option<Timer>,
    refresh: bool,
    generation: u64,
}

impl Upkeep {
    fn stop_poll(&mut self, cx: &mut Cx) {
        if let Some(timer) = self.timer.take() {
            cx.stop_timer(timer);
        }
        self.refresh = false;
        self.generation += 1;
    }
    fn poll(&mut self, cx: &mut Cx) {
        self.stop_poll(cx);
        if self.editor.is_none() && self.finding.is_none() && busy(&self.data) {
            self.timer = Some(cx.start_timeout(3.0));
        }
    }
    fn request(&mut self, ops: &mut SheetOps, mut input: Value, passive: bool) {
        let action = j::text(&input, "action").to_owned();
        if self.owner.live(&ops.state, &self.target).is_none() {
            self.error = Some(tr("work.unavailable"));
            return;
        }
        if action != "get" {
            input["projectId"] = self.data["projectId"].clone();
            input["revision"] = self.data["revision"].clone();
        }
        self.generation += 1;
        let tag = format!("{action}:{}", self.generation);
        if desk::request(ops, &self.target, "upkeep", input, &tag) {
            self.pending = !passive;
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn models(&mut self, ops: &mut SheetOps) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        editor.picker.refresh();
        editor.loading = true;
        self.generation += 1;
        ops.request(
            &self.target.server_id,
            json!({"type":"get_providers_snapshot_request"}),
            "get_providers_snapshot_response",
            &format!("catalog:{}", self.generation),
        );
    }
    fn confirmation(&mut self, ops: &SheetOps, mut input: Value) -> SheetFlow {
        let action = j::text(&input, "action").to_owned();
        let mut message = self.location.clone();
        if self.data["settings"].is_object() && !here(&self.data, &self.target) {
            message.push_str(&format!(
                "\n{} · {}",
                label("other"),
                j::text(&self.data, "cwd")
            ));
        }
        message.push_str(&format!("\n\n{}", label(&format!("{action}Hint"))));
        if matches!(action.as_str(), "save" | "run" | "resume") {
            let settings = input.get("settings").unwrap_or(&self.data["settings"]);
            if action == "save" {
                message.push_str(&format!(
                    "\n{}",
                    label(if input["enabled"] == true {
                        "automatic"
                    } else {
                        "manual"
                    })
                ));
            }
            message.push_str(&format!("\n{}\n\n{}", summary(settings), label("scope")));
        }
        input["confirmed"] = json!(true);
        self.confirm = Some(input);
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &label(&action),
            &message,
            &label(&action),
            matches!(action.as_str(), "cancel" | "forget"),
            &self.generation.to_string(),
        )))
    }

    fn overview(&self, b: &mut Body<'_, '_, '_, '_>) {
        b.action("get", "refresh-cw", &tr("reviewCenter.refresh"));
        if self.data.is_null() {
            return;
        }
        if self.data["settings"].is_null() {
            b.note(&label("intro"), false);
            b.action("edit", "settings-2", &label("edit"));
            return;
        }
        let same = here(&self.data, &self.target);
        let active = busy(&self.data);
        let enabled = self.data["next"].is_number();
        if !same {
            b.note(
                &format!("{} · {}", label("other"), j::text(&self.data, "cwd")),
                true,
            );
        }
        if enabled {
            b.note(
                &format!("{} · {}", label("next"), time(&self.data["next"])),
                false,
            );
        } else {
            b.note(&label("manual"), false);
        }
        let last = &self.data["last"];
        if last.is_object() {
            let status = j::text(last, "status");
            let mut text = format!(
                "{} · {} · {}",
                label(if last["scheduled"] == true {
                    "scheduled"
                } else {
                    "run"
                }),
                time(&last["started"]),
                label(status)
            );
            if last["finished"].is_number() {
                text.push_str(&format!(
                    "\n{} · {}",
                    label("ended"),
                    time(&last["finished"])
                ));
            }
            b.note(
                &text,
                !active && !matches!(status, "completed" | "canceled"),
            );
        } else {
            b.note(&label("never"), false);
        }
        if last["status"] == "running" {
            b.action("cancel", "x", &label("cancel"));
        }
        if !active && same {
            b.action("run", "play", &label("run"));
        }
        if enabled {
            b.action("pause", "pause", &label("pause"));
        } else if same && !active {
            b.action("resume", "calendar-clock", &label("resume"));
        }
        if !active {
            b.action("edit", "settings-2", &label("edit"));
        }
        b.note(&summary(&self.data["settings"]), false);
        let report = &self.data["report"];
        if report.is_object() {
            b.divider();
            b.note(
                &format!("{} · {}", label("report"), time(&report["at"])),
                false,
            );
            b.note(&label("review"), false);
            let findings = j::array(report, "findings");
            if findings.is_empty() {
                b.note(&label("empty"), false);
            }
            for (i, f) in findings.iter().enumerate() {
                b.action(
                    &format!("finding:{i}"),
                    "file-text",
                    &format!("{} · {}", label(j::text(f, "kind")), j::text(f, "path")),
                );
                b.note(j::text(f, "finding"), false);
            }
            b.divider();
            b.note(&label("diagnostics"), false);
            for s in j::array(report, "sources") {
                let mut text = format!("{} · ", j::text(s, "path"));
                if let Some(previous) = s["previousDiagnostics"].as_u64() {
                    text.push_str(&format!("{previous} → "));
                }
                text.push_str(&j::int(s, "diagnostics", 0).to_string());
                if s["changed"] == true {
                    text.push_str(&format!(" · {}", label("modified")));
                }
                if s["truncated"] == true {
                    text.push_str(&format!(" · {}", label("excerpt")));
                }
                b.note(&text, false);
            }
            for v in j::array(report, "versions") {
                let version = v["version"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| label("unknown"));
                b.note(
                    &format!("{} · {version}", j::text(v, "package")),
                    v["version"].is_null(),
                );
            }
            b.action("checks", "circle-check", &tr("desk.checks"));
        }
        if !enabled && !active {
            b.action("forget", "trash-2", &label("forget"));
        }
    }

    fn proposal(&self, b: &mut Body<'_, '_, '_, '_>, index: usize) {
        let finding = &self.data["report"]["findings"][index];
        b.note(&label("review"), true);
        b.note(&proposal_text(finding), false);
        if here(&self.data, &self.target) && !busy(&self.data) {
            b.note(&label("draftHint"), false);
            b.action("draft", "message-square", &label("draft"));
        }
    }
}

fn proposal_text(finding: &Value) -> String {
    let mut text = format!(
        "{} · {}\n{}",
        label(j::text(finding, "kind")),
        j::text(finding, "path"),
        j::text(finding, "finding")
    );
    if !j::text(finding, "before").is_empty() {
        let after = j::text(finding, "after");
        text.push_str(&format!(
            "\n\n{}\n{}\n\n{}\n{}",
            label("before"),
            j::text(finding, "before"),
            label("after"),
            if after.is_empty() {
                label("remove")
            } else {
                after.into()
            }
        ));
    }
    text.push_str(&format!(
        "\n\n{}\n{}",
        label("verify"),
        j::text(finding, "verify")
    ));
    text
}

impl Sheet for Upkeep {
    fn title(&self) -> String {
        label(if self.editor.is_some() {
            "edit"
        } else if self.finding.is_some() {
            "proposal"
        } else {
            "title"
        })
    }
    fn max_width(&self) -> f64 {
        700.0
    }
    fn can_go_back(&self) -> bool {
        !self.pending && (self.editor.is_some() || self.finding.is_some())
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
        b.note(&self.location, false);
        if let Some(error) = &self.error {
            b.note(error, true);
        }
        if self.pending {
            b.note(&tr("work.loading"), false);
        } else if let Some(editor) = &mut self.editor {
            editor.draw(&mut b, scope);
        } else if let Some(index) = self.finding {
            self.proposal(&mut b, index);
        } else {
            self.overview(&mut b);
        }
        b.y - y
    }
    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        if self.owner.live(&ops.state, &self.target).is_none() {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        self.error = None;
        if let Some(editor) = self.editor.as_mut() {
            if editor.choosing {
                if id == "sheet:back" || editor.picker.choose(id) {
                    editor.choosing = false;
                }
                return SheetFlow::Stay;
            }
            match id {
                "sheet:back" => {
                    self.editor = None;
                    self.request(ops, json!({"action":"get"}), false);
                }
                "catalog" => self.models(ops),
                "choose" => {
                    editor.choosing = true;
                    editor.query.clear();
                    editor.search.set_text(cx, "");
                    editor.search.focus(cx);
                }
                "enabled" => editor.enabled = !editor.enabled,
                "save" => match editor.input() {
                    Ok(input) => return self.confirmation(ops, input),
                    Err(e) => self.error = Some(e),
                },
                _ => {
                    if let Some(days) = id
                        .strip_prefix("day:")
                        .and_then(|s| s.parse::<i64>().ok())
                        .filter(|d| matches!(d, 1 | 7 | 14 | 30))
                    {
                        editor.days = days;
                    }
                }
            }
            return SheetFlow::Stay;
        }
        self.stop_poll(cx);
        match id {
            "get" | "sheet:back" => {
                self.finding = None;
                self.request(ops, json!({"action":"get"}), false);
            }
            "edit" => {
                self.editor = Some(Editor::new(&self.data));
                self.models(ops);
            }
            "run" | "pause" | "resume" | "cancel" | "forget" => {
                return self.confirmation(ops, json!({"action":id}));
            }
            "draft" if self.finding.is_some() => self.request(
                ops,
                json!({"action":"draft","run":self.data["report"]["run"]}),
                false,
            ),
            "checks" => {
                desk::launch(ops, self.target.clone(), "checks");
                return SheetFlow::Close;
            }
            _ => {
                self.finding = id
                    .strip_prefix("finding:")
                    .and_then(|s| s.parse().ok())
                    .filter(|&i| i < j::array(&self.data["report"], "findings").len())
            }
        }
        SheetFlow::Stay
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self
            .timer
            .is_some_and(|timer| timer.is_event(event).is_some())
        {
            self.timer = None;
            self.refresh = true;
        }
        if !self.pending
            && let Some(editor) = &mut self.editor
        {
            if editor.choosing {
                if let Some(FieldEvent::Changed(s) | FieldEvent::Returned(s)) =
                    editor.search.handle_event(cx, event, scope)
                {
                    editor.query = s.trim().to_lowercase();
                }
            } else {
                editor.files.handle_event(cx, event, scope);
                editor.packages.handle_event(cx, event, scope);
                editor.constraints.handle_event(cx, event, scope);
            }
        }
        SheetFlow::Stay
    }
    fn after_event(&mut self, _: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.refresh) && !self.pending && self.confirm.is_none() {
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
        if let Some(input) = self.confirm.take() {
            if value == true {
                self.request(ops, input, false);
            } else {
                self.poll(cx);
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
        let Some((action, generation)) = tag.split_once(':') else {
            return SheetFlow::Stay;
        };
        if generation.parse::<u64>().ok() != Some(self.generation) {
            return SheetFlow::Stay;
        }
        if self.owner.live(&ops.state, &self.target).is_none() {
            self.pending = false;
            if let Some(editor) = &mut self.editor {
                editor.loading = false;
            }
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        if action == "catalog" {
            let Some(editor) = &mut self.editor else {
                return SheetFlow::Stay;
            };
            editor.loading = false;
            if let Some(message) = response_message(result) {
                self.error = Some(message);
            } else if let Ok(payload) = result {
                let mut models = destinations(payload);
                models.retain(|m| {
                    j::array(&self.data, "providers")
                        .iter()
                        .any(|p| p == m.provider.as_str())
                });
                let settings = &self.data["settings"];
                editor.picker.loaded(models, |models| {
                    if settings.is_object() {
                        models.iter().position(|m| {
                            settings["provider"] == m.provider && settings["model"] == m.model
                        })
                    } else {
                        models.iter().position(|m| m.is_default)
                    }
                });
            }
            return SheetFlow::Stay;
        }
        self.pending = false;
        match desk::result(ops, &self.target, result) {
            Err(e) => {
                self.error = Some(match e.as_str() {
                    "Maintenance evidence changed; run again" => label("stale"),
                    "Invalid or sensitive maintenance constraints" => label("sensitive"),
                    "Use unique workspace-relative file names without selectors, glob or parent components"
                    | "Choose 1–8 source, manifest or diagnostic files without hidden paths" => {
                        label("pathsError")
                    }
                    "Choose up to 5 unique public packages (npm:name, cargo:name or pypi:name)" => {
                        label("packagesError")
                    }
                    "Maintenance files exceed the active OMP profile" => label("profile"),
                    _ => e,
                })
            }
            Ok(data) if data["projectId"] != self.owner.project => {
                self.error = Some(tr("work.unavailable"));
            }
            Ok(data) if action == "draft" => {
                if let Some(i) = self.finding
                    && here(data, &self.target)
                    && data["revision"] == self.data["revision"]
                    && data["projectId"] == self.data["projectId"]
                    && data["report"] == self.data["report"]
                {
                    let finding = &data["report"]["findings"][i];
                    let settings = &data["settings"];
                    let prompt = format!(
                        "{}\n\n{}\n{}\n\n{}",
                        label("prompt"),
                        label("constraints"),
                        j::text(settings, "constraints"),
                        quote(&proposal_text(finding))
                    );
                    let draft = reviewed_draft(
                        &self.target,
                        format!("{} · {}", label("proposal"), j::text(finding, "path")),
                        prompt,
                        j::text(settings, "provider"),
                        settings["model"].as_str(),
                    );
                    inbox::open_destination(ops, draft);
                    return SheetFlow::Close;
                }
                self.error = Some(tr("desk.errors.conflict"));
            }
            Ok(data) => {
                self.data = data.clone();
                self.editor = None;
                self.finding = None;
                self.error = None;
                self.poll(cx);
            }
        }
        SheetFlow::Stay
    }
}

fn quote(text: &str) -> String {
    format!(
        "> {}",
        text.replace("\r\n", "\n")
            .replace(['\r', '\n', '\u{2028}', '\u{2029}'], "\n> ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multiline_provider_content_stays_quoted_in_unsent_drafts() {
        assert_eq!(
            quote("fix\r\n/commit\r/publish\u{2028}/send"),
            "> fix\n> /commit\n> /publish\n> /send"
        );
    }
    #[test]
    fn blank_rows_do_not_shift_or_merge_selected_paths() {
        assert_eq!(
            lines("  src/lib.rs\r\n \n directory with spaces/test.rs \n"),
            ["src/lib.rs", "directory with spaces/test.rs"]
        );
    }
}
