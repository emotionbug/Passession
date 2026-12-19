//! Review a portable copy of a session's context without sending or switching the source.

use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

use super::desk::binding::Session;
use super::inbox::{live_host, matches_target, open_destination};
use super::{Field, FieldEvent, Sheet, SheetFlow, SheetOps, action_label, apply_ops, hint};
use crate::common::paint::rect;
use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect, json as j, tr, tr_args};
use crate::features::composer::{self, agent_form, controls_model};
use crate::shell::ui::{Ui, Variant};
use crate::shell::{PsessShell, hosts, response_message};
use crate::theme::{ControlSize, control_height};

const PROMPT_BYTES: usize = 12 * 1024;
const MODEL_ROWS: usize = 36;
const SECTIONS: [(&str, &str); 6] = [
    ("goal", "handoff.sections.goal"),
    ("constraints", "handoff.sections.constraints"),
    ("work", "handoff.sections.work"),
    ("messages", "handoff.sections.messages"),
    ("filesTests", "handoff.sections.filesTests"),
    ("unresolved", "handoff.sections.unresolved"),
];

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    open_at_cursor(shell, cx, ui, target, json!({}));
}

pub(crate) fn open_at_cursor(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    mut target: PanelTarget,
    boundary: Value,
) {
    let Some(id) = target.id.as_deref().filter(|_| target.kind == "agent") else {
        return;
    };
    let Some(host) = live_host(&ui.state, &target.server_id) else {
        ui.toast(tr("handoff.offline"), true);
        return;
    };
    if !host.supports("agentStructuredHandoff") {
        ui.toast(tr("handoff.updateHost"), true);
        return;
    }
    let agent = host.agent(id).unwrap_or(&Value::Null);
    if target.cwd.is_empty() {
        target.cwd = j::text(agent, "cwd").to_owned();
    }
    if !source_matches(agent, &target, &boundary) {
        ui.toast(tr("work.unavailable"), true);
        return;
    }
    let Some(owner) = Session::capture(host, &target, agent) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let model = j::text_or(&agent["runtimeInfo"], "model", j::text(agent, "model")).to_owned();
    let sheet = HandoffSheet::new(target, boundary, owner, model);
    let mut ops = SheetOps::new(ui);
    sheet.request_brief(&mut ops);
    sheet.request_models(&mut ops);
    let sheet_id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(sheet_id));
}

fn at_checkpoint(boundary: &Value) -> bool {
    !boundary["boundaryCursor"].is_null() || !boundary["boundaryMessageId"].is_null()
}

fn source_matches(agent: &Value, target: &PanelTarget, boundary: &Value) -> bool {
    // History can be read at a daemon-validated checkpoint without a live directory row.
    if agent.is_null() {
        return at_checkpoint(boundary) && !target.cwd.is_empty();
    }
    matches_target(agent, target) && (!hosts::is_archived(agent) || at_checkpoint(boundary))
}

/// A user-reviewed prompt opens in a new draft, never in the source's send pipeline.
pub(super) fn reviewed_draft(
    target: &PanelTarget,
    title: String,
    prompt: String,
    provider: &str,
    model: Option<&str>,
) -> UiEffect {
    let mut config = json!({"provider": provider, "cwd": target.cwd});
    if let Some(model) = model {
        config["model"] = json!(model);
    }
    UiEffect::OpenDraft {
        host_id: target.server_id.clone(),
        workspace_id: target.workspace_id.clone(),
        cwd: target.cwd.clone(),
        draft_id: uuid::Uuid::new_v4().to_string(),
        data: json!({"reviewedPrompt": prompt, "config": config}),
        title,
    }
}

struct Section {
    enabled: bool,
    text: String,
}

struct Brief([Section; SECTIONS.len()]);

impl Brief {
    fn new(payload: &Value) -> Self {
        Self(SECTIONS.map(|(key, _)| {
            let text = j::text(payload, key).to_owned();
            Section {
                enabled: !text.trim().is_empty(),
                text,
            }
        }))
    }

    fn compose(
        &self,
        intro: &str,
        source: &str,
        title_for: impl Fn(usize) -> String,
    ) -> Result<String, PromptError> {
        let mut prompt = format!("{intro}\n{source}");
        let mut any = false;
        for (index, section) in self.0.iter().enumerate() {
            let text = section.text.trim();
            if !section.enabled || text.is_empty() {
                continue;
            }
            any = true;
            let heading = title_for(index);
            if prompt.len() + 6 + heading.len() + text.len() > PROMPT_BYTES {
                return Err(PromptError::TooLarge);
            }
            prompt.push_str("\n\n## ");
            prompt.push_str(&heading);
            prompt.push('\n');
            prompt.push_str(text);
        }
        any.then_some(prompt).ok_or(PromptError::Empty)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PromptError {
    Empty,
    TooLarge,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Brief,
    Edit(usize),
    Destination,
    Preview,
}

pub(super) struct Destination {
    pub(super) provider: String,
    pub(super) provider_label: String,
    pub(super) model: String,
    pub(super) label: String,
    pub(super) is_default: bool,
}

pub(super) fn destinations(payload: &Value) -> Vec<Destination> {
    let mut providers = agent_form::provider_entries(payload);
    providers.sort_by_key(|entry| match j::text(entry, "provider") {
        "omp" => 0,
        "codex" => 1,
        "claude" => 2,
        _ => 3,
    });
    providers
        .iter()
        .filter(|entry| entry["enabled"] != false && entry["status"] == "ready")
        .flat_map(|entry| {
            let provider = j::text(entry, "provider");
            let provider_label = j::text_or(entry, "label", provider);
            let models = j::array(entry, "models");
            let mut default = None;
            for model in models.iter().filter(|m| m["isSelectable"] != false) {
                let id = j::text(model, "id");
                if id.is_empty() {
                    continue;
                }
                if default.is_none() || model["isDefault"] == true {
                    default = Some(id);
                }
                if model["isDefault"] == true {
                    break;
                }
            }
            models.iter().filter_map(move |model| {
                let model_id = j::text(model, "id");
                if provider.is_empty() || model_id.is_empty() || model["isSelectable"] == false {
                    return None;
                }
                Some(Destination {
                    provider: provider.to_owned(),
                    provider_label: provider_label.to_owned(),
                    model: model_id.to_owned(),
                    label: controls_model::model_label(model),
                    is_default: default == Some(model_id),
                })
            })
        })
        .collect()
}

#[derive(Default)]
pub(super) struct ModelPicker {
    pub(super) choices: Vec<Destination>,
    pub(super) selected: Option<usize>,
    picked: Option<(String, String)>,
    generation: u64,
}

impl ModelPicker {
    pub(super) fn refresh(&mut self) {
        self.generation += 1;
        self.choices.clear();
        self.selected = None;
    }

    pub(super) fn loaded(
        &mut self,
        choices: Vec<Destination>,
        suggest: impl FnOnce(&[Destination]) -> Option<usize>,
    ) {
        self.selected = match &self.picked {
            Some((provider, model)) => choices
                .iter()
                .position(|c| c.provider == *provider && c.model == *model),
            None => suggest(&choices),
        };
        self.choices = choices;
    }

    pub(super) fn current(&self) -> Option<&Destination> {
        self.selected.and_then(|i| self.choices.get(i))
    }

    pub(super) fn row_id(&self, index: usize) -> String {
        format!("model:{}:{index}", self.generation)
    }

    pub(super) fn choose(&mut self, id: &str) -> bool {
        let Some((generation, index)) = id.strip_prefix("model:").and_then(|id| id.split_once(':'))
        else {
            return false;
        };
        let Ok(index) = index.parse::<usize>() else {
            return false;
        };
        let Some(choice) = self.choices.get(index) else {
            return false;
        };
        if generation.parse::<u64>().ok() != Some(self.generation) {
            return false;
        }
        self.picked = Some((choice.provider.clone(), choice.model.clone()));
        self.selected = Some(index);
        true
    }
}

// The host determines OMP family support, including custom provider IDs.
fn available_for_native(agent: &Value) -> bool {
    !hosts::is_archived(agent)
        && agent["running"] != true
        && agent["activeTurn"].is_null()
        && !matches!(
            j::text(agent, "status"),
            "running" | "starting" | "stopping"
        )
        && j::array(agent, "queuedMessages").is_empty()
        && j::array(agent, "pendingPermissions").is_empty()
        && agent["pendingPermissionCount"].as_u64().unwrap_or(0) == 0
}

fn empty_composer(draft: &composer::drafts::Draft) -> bool {
    draft.text().is_empty()
        && j::array(&draft.fields, "images").is_empty()
        && j::array(&draft.fields, "attachments").is_empty()
        && j::array(&draft.fields, "queue").is_empty()
        && !draft.fields["pending"].is_object()
        && !draft.fields["failedMessage"].is_object()
}

fn suggested_destination(
    choices: &[Destination],
    source_provider: &str,
    source_model: &str,
) -> Option<usize> {
    let preferred = &choices.first()?.provider;
    if preferred == source_provider
        && let Some(i) = choices
            .iter()
            .position(|c| c.provider == *preferred && c.model == source_model)
    {
        return Some(i);
    }
    choices
        .iter()
        .position(|choice| choice.provider == *preferred && choice.is_default)
}

struct HandoffSheet {
    source: PanelTarget,
    boundary: Value,
    owner: Session,
    source_model: String,
    native_omp: bool,
    brief: Option<Brief>,
    picker: ModelPicker,
    page: Page,
    editor: Field,
    search: Field,
    query: String,
    preview: Field,
    prompt: String,
    brief_loading: bool,
    catalog_loading: bool,
    brief_error: Option<String>,
    catalog_error: Option<String>,
    form_error: Option<String>,
}

impl HandoffSheet {
    fn new(source: PanelTarget, boundary: Value, owner: Session, source_model: String) -> Self {
        Self {
            source,
            boundary,
            owner,
            source_model,
            native_omp: false,
            brief: None,
            picker: ModelPicker::default(),
            page: Page::Brief,
            editor: Field::new("", "").multiline(),
            search: Field::new("", &tr("modelSelector.searchAllPlaceholder")),
            query: String::new(),
            preview: Field::new("", "").multiline(),
            prompt: String::new(),
            brief_loading: true,
            catalog_loading: true,
            brief_error: None,
            catalog_error: None,
            form_error: None,
        }
    }

    fn request_brief(&self, ops: &mut SheetOps) {
        let mut request = self.boundary.clone();
        request["type"] = json!("agent.fork_context.request");
        request["agentId"] = json!(self.source.id);
        request["structuredHandoff"] = json!(true);
        ops.request(
            &self.source.server_id,
            request,
            "agent.fork_context.response",
            "brief",
        );
    }

    fn request_models(&self, ops: &mut SheetOps) {
        ops.request(
            &self.source.server_id,
            json!({"type": "get_providers_snapshot_request", "cwd": self.source.cwd}),
            "get_providers_snapshot_response",
            "catalog",
        );
    }

    fn source_id(&self) -> String {
        format!(
            "{} / {}",
            self.source.server_id,
            self.source.id.as_deref().unwrap_or_default()
        )
    }

    fn source_available(&self, ops: &SheetOps) -> bool {
        let Some(host) = live_host(&ops.state, &self.source.server_id) else {
            return false;
        };
        let agent = host
            .agent(self.source.id.as_deref().unwrap_or_default())
            .unwrap_or(&Value::Null);
        host.supports("agentStructuredHandoff")
            && source_matches(agent, &self.source, &self.boundary)
            && self.owner.matches(host, &self.source, agent)
    }

    fn matches_brief(&self, body: &Value) -> bool {
        body["agentId"].as_str() == self.source.id.as_deref()
            && body["boundaryCursor"] == self.boundary["boundaryCursor"]
            && body["boundaryMessageId"].as_str()
                == self.boundary["boundaryMessageId"].as_str().map(str::trim)
            && body["handoff"].is_object()
    }

    fn show_preview(&mut self, cx: &mut Cx) {
        let Some(brief) = &self.brief else { return };
        let id = self.source_id();
        let source = if let Some(seq) = self.boundary["boundaryCursor"]["seq"].as_u64() {
            tr_args(
                "handoff.sourceAt",
                &[("source", &id), ("cursor", &seq.to_string())],
            )
        } else if let Some(message) = self.boundary["boundaryMessageId"].as_str() {
            tr_args("handoff.sourceAt", &[("source", &id), ("cursor", message)])
        } else {
            tr_args("handoff.source", &[("source", &id)])
        };
        match brief.compose(&tr("handoff.promptIntro"), &source, |i| tr(SECTIONS[i].1)) {
            Ok(prompt) => {
                self.form_error = None;
                self.preview.set_read_only(cx, true);
                self.preview.set_text(cx, &prompt);
                self.prompt = prompt;
                self.page = Page::Preview;
            }
            Err(PromptError::TooLarge) => {
                self.form_error = Some(tr_args(
                    "handoff.tooLarge",
                    &[("kb", &(PROMPT_BYTES / 1024).to_string())],
                ))
            }
            Err(PromptError::Empty) => self.form_error = Some(tr("handoff.empty")),
        }
    }

    fn stage_native(&mut self, cx: &mut Cx, command: &str, ops: &mut SheetOps) -> SheetFlow {
        let host = &self.source.server_id;
        let workspace = &self.source.workspace_id;
        let id = self.source.id.as_deref().unwrap_or_default();
        if !self
            .owner
            .live(&ops.state, &self.source)
            .is_some_and(|(_, agent)| available_for_native(agent))
        {
            self.form_error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        let key = composer::drafts::draft_key(host, workspace, id);
        let empty = composer::service::with(|svc| {
            svc.drafts.is_loaded()
                && !svc.is_sending(&key)
                && !svc.handoff_active(host, id)
                && svc.drafts.peek(&key).is_none_or(empty_composer)
        });
        if !empty {
            self.form_error = Some(tr("handoff.nativeBusy"));
            return SheetFlow::Stay;
        }
        composer::restore_text_if_empty(cx, host, workspace, id, command);
        open_destination(
            ops,
            UiEffect::OpenTab {
                target: self.source.clone(),
                placement: TabPlacement::Main,
            },
        );
        SheetFlow::Close
    }
}

impl Sheet for HandoffSheet {
    fn title(&self) -> String {
        tr(match self.page {
            Page::Brief => "handoff.title",
            Page::Edit(index) => SECTIONS[index].1,
            Page::Destination => "handoff.destination",
            Page::Preview => "handoff.preview",
        })
    }

    fn can_go_back(&self) -> bool {
        self.page != Page::Brief
    }

    fn footer_height(&self) -> f64 {
        if matches!(self.page, Page::Brief | Page::Preview) {
            control_height(ControlSize::Md)
        } else {
            0.0
        }
    }

    fn draw_footer(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) {
        let (id, title, enabled) = if self.page == Page::Preview {
            ("open", "handoff.openDraft", self.picker.current().is_some())
        } else {
            ("preview", "handoff.review", self.brief.is_some())
        };
        ui.button(
            cx,
            rect(x, y, w, self.footer_height()),
            id,
            &tr(title),
            None,
            Variant::Primary,
            ControlSize::Md,
            interactive && enabled,
        );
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
        match self.page {
            Page::Edit(index) => {
                top += hint(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &tr(match index {
                        0 => "handoff.goalHint",
                        1 => "handoff.constraintsHint",
                        2 => "handoff.workHint",
                        3 => "handoff.messagesHint",
                        4 => "handoff.filesTestsHint",
                        _ => "handoff.unresolvedHint",
                    }),
                    false,
                );
                self.editor.draw(cx, scope, rect(x, top, w, 170.0));
                top += 178.0;
                top += action_row(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    interactive.then_some("sheet:back"),
                    &tr("handoff.done"),
                    "check",
                );
            }
            Page::Preview => {
                let estimate = self.prompt.len().div_ceil(4).to_string();
                top += hint(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &tr_args("handoff.estimate", &[("tokens", &estimate)]),
                    false,
                );
                if let Some(choice) = self.picker.current() {
                    top += hint(
                        ui,
                        cx,
                        x,
                        top,
                        w,
                        &format!("{} · {}", choice.provider_label, choice.label),
                        false,
                    );
                } else {
                    top += hint(ui, cx, x, top, w, &tr("handoff.chooseFirst"), false);
                }
                self.preview.draw(
                    cx,
                    scope,
                    rect(x, top, w, if ui.compact { 185.0 } else { 250.0 }),
                );
                top += if ui.compact { 185.0 } else { 250.0 };
            }
            Page::Destination => {
                top += self.draw_destination(cx, ui, scope, x, top, w, interactive);
            }
            Page::Brief => {
                top += hint(ui, cx, x, top, w, &tr("handoff.portableHint"), false);
                top += hint(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &tr_args("handoff.source", &[("source", &self.source_id())]),
                    false,
                );
                let destination = self.picker.current().map_or_else(
                    || tr("handoff.destination"),
                    |choice| format!("{} · {}", choice.provider_label, choice.label),
                );
                top += action_row(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    interactive.then_some("destination"),
                    &destination,
                    "chevron-right",
                );
                if let Some(error) = &self.catalog_error {
                    top += hint(ui, cx, x, top, w, error, true);
                } else if self.catalog_loading {
                    top += hint(ui, cx, x, top, w, &tr("providerSelection.loading"), false);
                } else if self.picker.choices.is_empty() {
                    top += hint(ui, cx, x, top, w, &tr("handoff.noModels"), false);
                }
                if self.brief_loading {
                    top += hint(ui, cx, x, top, w, &tr("handoff.loading"), false);
                } else if let Some(error) = &self.brief_error {
                    top += hint(ui, cx, x, top, w, error, true);
                    top += action_row(
                        ui,
                        cx,
                        x,
                        top,
                        w,
                        interactive.then_some("retry-brief"),
                        &tr("handoff.retry"),
                        "refresh-cw",
                    );
                } else if let Some(brief) = &self.brief {
                    top += hint(ui, cx, x, top, w, &tr("handoff.sectionsHint"), false);
                    for (i, (_, key)) in SECTIONS.iter().enumerate() {
                        let label = tr(key);
                        let check_width = if ui.compact { 44.0 } else { 32.0 };
                        let enabled = brief.0[i].enabled;
                        let (check, edit) = (format!("include:{i}"), format!("edit:{i}"));
                        let height = action_label(
                            ui,
                            cx,
                            rect(x + check_width, top, (w - check_width).max(0.0), 0.0),
                            interactive.then_some(edit.as_str()),
                            &label,
                            None,
                            true,
                            None,
                        )
                        .size
                        .y;
                        let check_r = rect(x, top, check_width, height);
                        let icon_r = rect(
                            x + (check_width - 18.0) * 0.5,
                            top + (height - 18.0) * 0.5,
                            18.0,
                            18.0,
                        );
                        ui.painter.outline(
                            cx,
                            icon_r,
                            if enabled {
                                ui.p.accent
                            } else {
                                Vec4::default()
                            },
                            if enabled { ui.p.accent } else { ui.p.border },
                            1.0,
                            3.0,
                        );
                        if enabled {
                            ui.icon(cx, icon_r, "check", 14.0, ui.p.on_tertiary);
                        }
                        if interactive {
                            ui.control(
                                cx,
                                check_r,
                                &check,
                                &tr_args("handoff.include", &[("section", &label)]),
                                AccessibilityRole::Checkbox,
                                AccessibilityState {
                                    enabled: true,
                                    checked: enabled,
                                    ..Default::default()
                                },
                            );
                        }
                        top += height;
                    }
                }
                if let Some(error) = &self.form_error {
                    top += hint(ui, cx, x, top, w, error, true);
                }
                if self.native_omp {
                    top += hint(ui, cx, x, top, w, &tr("handoff.nativeHint"), false);
                    top += action_row(
                        ui,
                        cx,
                        x,
                        top,
                        w,
                        interactive.then_some("native-fork"),
                        &tr("handoff.stageFork"),
                        "split",
                    );
                    top += action_row(
                        ui,
                        cx,
                        x,
                        top,
                        w,
                        interactive.then_some("native-local"),
                        &tr("handoff.stageLocal"),
                        "file-text",
                    );
                }
            }
        }
        top - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        let requires_source = matches!(
            id,
            "open" | "retry-brief" | "retry-catalog" | "native-fork" | "native-local"
        );
        if requires_source && !self.source_available(ops) {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Stay;
        }
        match id {
            "sheet:back" => self.page = Page::Brief,
            "destination" => self.page = Page::Destination,
            "preview" => self.show_preview(cx),
            "open" if self.page == Page::Preview => {
                if let Some(choice) = self.picker.current() {
                    let mut draft = reviewed_draft(
                        &self.source,
                        tr("handoff.draftTitle"),
                        std::mem::take(&mut self.prompt),
                        &choice.provider,
                        Some(&choice.model),
                    );
                    if let UiEffect::OpenDraft { data, .. } = &mut draft {
                        data["handoffFrom"] = json!(self.source.id);
                    }
                    open_destination(ops, draft);
                    return SheetFlow::Close;
                }
            }
            "retry-brief" if !self.brief_loading => {
                self.brief_error = None;
                self.brief_loading = true;
                self.request_brief(ops);
            }
            "retry-catalog" if !self.catalog_loading => {
                self.picker.refresh();
                self.catalog_error = None;
                self.catalog_loading = true;
                self.request_models(ops);
            }
            "native-fork" if self.native_omp => return self.stage_native(cx, "/fork", ops),
            "native-local" if self.native_omp => {
                return self.stage_native(cx, "/handoff --local", ops);
            }
            _ => {
                if self.page == Page::Destination && self.picker.choose(id) {
                    self.page = Page::Brief;
                } else if let Some(brief) = &mut self.brief {
                    if let Some(index) = index_for(id, "include:").filter(|i| *i < SECTIONS.len()) {
                        let section = &mut brief.0[index];
                        section.enabled = !section.enabled;
                        self.form_error = None;
                    } else if let Some(index) =
                        index_for(id, "edit:").filter(|i| *i < SECTIONS.len())
                    {
                        self.editor.set_text(cx, &brief.0[index].text);
                        self.editor.focus(cx);
                        self.page = Page::Edit(index);
                    }
                }
            }
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        match self.page {
            Page::Edit(index) => {
                if let Some(FieldEvent::Changed(text) | FieldEvent::Returned(text)) =
                    self.editor.handle_event(cx, event, scope)
                    && let Some(brief) = &mut self.brief
                {
                    let section = &mut brief.0[index];
                    if section.text.trim().is_empty() && !text.trim().is_empty() {
                        section.enabled = true;
                    }
                    section.text = text;
                    self.form_error = None;
                }
            }
            Page::Destination => {
                if let Some(FieldEvent::Changed(text) | FieldEvent::Returned(text)) =
                    self.search.handle_event(cx, event, scope)
                {
                    self.query = text.trim().to_lowercase();
                }
            }
            Page::Preview => {
                self.preview.handle_event(cx, event, scope);
            }
            Page::Brief => {}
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
        let error = response_message(result)
            .or_else(|| (!self.source_available(ops)).then(|| tr("work.unavailable")));
        match tag {
            "brief" => {
                self.brief_loading = false;
                match result {
                    Ok(body) if error.is_none() && self.matches_brief(body) => {
                        self.native_omp =
                            body["handoff"]["nativeOmp"] == true && !at_checkpoint(&self.boundary);
                        self.brief = Some(Brief::new(&body["handoff"]));
                    }
                    _ => self.brief_error = Some(error.unwrap_or_else(|| tr("handoff.failed"))),
                }
            }
            "catalog" => {
                self.catalog_loading = false;
                self.catalog_error = error;
                if let Ok(body) = result
                    && self.catalog_error.is_none()
                {
                    self.picker.loaded(destinations(body), |choices| {
                        suggested_destination(choices, &self.owner.provider, &self.source_model)
                    });
                }
            }
            _ => {}
        }
        SheetFlow::Stay
    }
}

impl HandoffSheet {
    #[allow(clippy::too_many_arguments)]
    fn draw_destination(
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
        self.search.draw(cx, scope, rect(x, top, w, 40.0));
        top += 48.0;
        if self.catalog_loading {
            top += hint(ui, cx, x, top, w, &tr("providerSelection.loading"), false);
        } else {
            if let Some(error) = &self.catalog_error {
                top += hint(ui, cx, x, top, w, error, true);
            } else if self.picker.choices.is_empty() {
                top += hint(ui, cx, x, top, w, &tr("handoff.noModels"), false);
            }
            top += action_row(
                ui,
                cx,
                x,
                top,
                w,
                interactive.then_some("retry-catalog"),
                &tr("handoff.refreshModels"),
                "refresh-cw",
            );
        }
        let mut visible = self
            .picker
            .choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| {
                self.query.is_empty()
                    || choice.label.to_lowercase().contains(&self.query)
                    || choice.provider_label.to_lowercase().contains(&self.query)
                    || choice.model.to_lowercase().contains(&self.query)
            });
        let mut previous = "";
        for (i, choice) in visible.by_ref().take(MODEL_ROWS) {
            if previous != choice.provider {
                top += hint(ui, cx, x, top, w, &choice.provider_label, false);
                previous = &choice.provider;
            }
            let label = format!("{} · {}", choice.label, choice.model);
            let id = self.picker.row_id(i);
            let icon = (self.picker.selected == Some(i)).then_some("check");
            top += action_row(
                ui,
                cx,
                x,
                top,
                w,
                interactive.then_some(id.as_str()),
                &label,
                icon.unwrap_or("chevron-right"),
            );
        }
        if visible.next().is_some() {
            top += hint(ui, cx, x, top, w, &tr("handoff.searchMore"), false);
        }
        top - y
    }
}

fn index_for(id: &str, prefix: &str) -> Option<usize> {
    id.strip_prefix(prefix)?.parse().ok()
}

#[allow(clippy::too_many_arguments)]
fn action_row(
    ui: &mut Ui,
    cx: &mut Cx2d,
    x: f64,
    y: f64,
    w: f64,
    id: Option<&str>,
    text: &str,
    icon: &str,
) -> f64 {
    action_label(
        ui,
        cx,
        rect(x, y, w, 0.0),
        id,
        text,
        Some(icon),
        false,
        None,
    )
    .size
    .y
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_excludes_unchecked_text_and_refuses_oversize() {
        let mut brief = Brief::new(&json!({"goal":"Fix the build", "messages":"Private excerpt"}));
        brief.0[3].enabled = false;
        brief.0[1].text = "Don't modify the database".into();
        brief.0[1].enabled = true;
        let compose =
            |brief: &Brief| brief.compose("Resume", "Source: host/agent", |i| SECTIONS[i].0.into());
        assert_eq!(
            compose(&brief).unwrap(),
            "Resume\nSource: host/agent\n\n## goal\nFix the build\n\n## constraints\nDon't modify the database"
        );
        brief.0[1].text = "가".repeat(PROMPT_BYTES / 3);
        assert_eq!(compose(&brief), Err(PromptError::TooLarge));
        brief.0[0].enabled = false;
        brief.0[1].enabled = false;
        assert_eq!(compose(&brief), Err(PromptError::Empty));
    }

    #[test]
    fn handoff_prefers_ready_omp_and_the_current_model_within_it() {
        let choices = destinations(&json!({"entries":[
            {"provider":"claude", "status":"ready", "models":[{"id":"sonnet"}]},
            {"provider":"codex", "status":"ready", "models":[{"id":"codex"}]},
            {"provider":"omp", "status":"ready", "models":[{"id":"hidden","isDefault":true,"isSelectable":false},{"id":"alternate"},{"id":"recommended","isDefault":true}]}
        ]}));
        assert_eq!(
            choices[suggested_destination(&choices, "claude", "sonnet").unwrap()].model,
            "recommended"
        );
        assert_eq!(
            choices[suggested_destination(&choices, "omp", "alternate").unwrap()].model,
            "alternate"
        );
    }

    #[test]
    fn historical_brief_is_bound_to_the_requested_session_and_checkpoint() {
        let target = PanelTarget::agent("host", "dir", "/repo", "source", "");
        let boundary = json!({"boundaryCursor":{"epoch":"old","seq":12}});
        assert!(source_matches(&Value::Null, &target, &boundary));
        assert!(!source_matches(&Value::Null, &target, &json!({})));
        let sheet = HandoffSheet::new(target, boundary, Session::default(), String::new());
        let mut reply = json!({"agentId":"source","handoff":{"goal":"before"},
            "boundaryCursor":{"epoch":"old","seq":12}});
        assert!(sheet.matches_brief(&reply));
        reply["boundaryCursor"]["epoch"] = json!("new");
        assert!(!sheet.matches_brief(&reply));
        reply["boundaryCursor"]["epoch"] = json!("old");
        reply["agentId"] = json!("other");
        assert!(!sheet.matches_brief(&reply));
    }

    #[test]
    fn refreshing_models_never_reuses_a_row_or_replaces_a_missing_pick() {
        let mut picker = ModelPicker::default();
        let catalog = |models: Value| {
            destinations(
                &json!({"entries":[{"provider":"omp","status":"ready","models":models},
                {"provider":"codex","status":"ready","models":[{"id":"b"}]}]}),
            )
        };
        picker.loaded(catalog(json!([{"id":"a"},{"id":"b"}])), |_| Some(0));
        let hit = picker.row_id(1);
        assert!(picker.choose(&hit));
        picker.refresh();
        assert!(picker.current().is_none());
        picker.loaded(catalog(json!([{"id":"b"},{"id":"a"}])), |_| Some(1));
        assert!(!picker.choose(&hit));
        assert_eq!(picker.current().unwrap().model, "b");
        picker.refresh();
        picker.loaded(catalog(json!([{"id":"a"}])), |_| Some(0));
        assert!(picker.current().is_none());
    }

    #[test]
    fn native_commands_require_an_idle_omp_source() {
        let idle = json!({"status":"idle","provider":"omp"});
        assert!(available_for_native(&idle));
        for (key, value) in [
            ("status", json!("running")),
            ("activeTurn", json!({"turnId":"next"})),
            ("pendingPermissionCount", json!(1)),
            ("queuedMessages", json!([{"id":"pending"}])),
            ("running", json!(true)),
        ] {
            let mut agent = idle.clone();
            agent[key] = value;
            assert!(!available_for_native(&agent));
        }
    }

    #[test]
    fn native_commands_leave_failed_and_pending_messages_recoverable() {
        let empty = |fields| {
            let mut store = composer::drafts::DraftStore::default();
            store.update("draft", fields);
            empty_composer(store.draft("draft"))
        };
        assert!(!empty(json!({"text":"unsent"})));
        assert!(!empty(json!({"failedMessage":{"text":"restore this"}})));
        assert!(!empty(json!({"pending":{"messageId":"sending"}})));
        assert!(!empty(json!({"queue":[{"text":"next"}]})));
        assert!(empty(
            json!({"text":"","pending":null,"failedMessage":null})
        ));
    }

    #[test]
    fn handoff_draft_carries_the_chosen_model_without_source_configuration() {
        let source = PanelTarget::agent("server", "workspace", "/working/tree", "source", "Source")
            .with_data(json!({"modeId":"unsafe", "featureValues":{"ompOnly":true}}));
        let UiEffect::OpenDraft {
            host_id,
            workspace_id,
            cwd,
            draft_id,
            data,
            ..
        } = reviewed_draft(
            &source,
            "Handoff".into(),
            "Reviewed text".into(),
            "codex",
            Some("model-a"),
        )
        else {
            panic!("handoff must not target a running session")
        };
        assert_eq!(
            (host_id.as_str(), workspace_id.as_str(), cwd.as_str()),
            ("server", "workspace", "/working/tree")
        );
        assert_ne!(draft_id, "source");
        assert_eq!(
            data,
            json!({"reviewedPrompt":"Reviewed text","config":{"provider":"codex","model":"model-a","cwd":"/working/tree"}})
        );
    }
}
