//! Workspace-scoped workflow templates and daemon-owned run checkpoints.

use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreState};
use psess_protocol::workflows::{
    FEATURE, MAX_MODEL_BYTES, MAX_NAME_BYTES, MAX_PROMPT_BYTES, MAX_PROVIDER_BYTES, MAX_STEPS,
    MAX_WORKFLOWS, Workflow, WorkflowAction as Action, WorkflowDefinition, WorkflowPhase as Phase,
    WorkflowRun, WorkflowStep,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect, paint::rect, tr, tr_args};
use crate::shell::{PsessShell, ShellRegion, overlays, response_message};

use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, action_label, hint, separator,
};
use crate::shell::ui::Ui;

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut ops = SheetOps::new(ui);
    let mut sheet = WorkflowsSheet::new(target);
    sheet.load(&mut ops, Refresh::List);
    if let Some(error) = sheet.error {
        overlays::toast(&mut shell.data.overlays, cx, error, true);
        shell.invalidate_region(cx, ShellRegion::Overlays);
        return;
    }
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    super::apply_ops(shell, cx, ui, ops, Some(id));
}

pub(super) struct Editor {
    pub(super) id: String,
    revision: u64,
    name: Field,
    steps: Vec<WorkflowStep>,
    index: usize,
    provider: Field,
    model: Field,
    prompt: Field,
}

impl Editor {
    fn new(record: Option<&Workflow>) -> Self {
        let (name, steps) = if let Some(record) = record {
            (
                record.definition.name.clone(),
                record.definition.steps.clone(),
            )
        } else {
            (
                tr("workflows.exampleName"),
                vec![
                    WorkflowStep {
                        prompt: tr("workflows.exampleInspect"),
                        ..Default::default()
                    },
                    WorkflowStep {
                        prompt: tr("workflows.exampleVerify"),
                        ..Default::default()
                    },
                ],
            )
        };
        Self::from_definition(record, WorkflowDefinition { name, steps })
    }

    pub(super) fn new_copy(definition: WorkflowDefinition) -> Self {
        Self::from_definition(None, definition)
    }

    fn from_definition(
        record: Option<&Workflow>,
        WorkflowDefinition { name, steps }: WorkflowDefinition,
    ) -> Self {
        Self {
            id: record.map_or_else(|| Uuid::new_v4().to_string(), |record| record.id.clone()),
            revision: record.map_or(0, |record| record.revision),
            name: Field::new(&name, &tr("workflows.name")),
            provider: Field::new(&steps[0].provider, "omp"),
            model: Field::new(
                steps[0].model.as_deref().unwrap_or_default(),
                &tr("workflows.defaultModel"),
            ),
            prompt: Field::new(&steps[0].prompt, &tr("workflows.prompt")).multiline(),
            steps,
            index: 0,
        }
    }

    fn capture(&mut self) {
        let step = &mut self.steps[self.index];
        step.provider = self.provider.text().trim().to_owned();
        let model = self.model.text().trim().to_owned();
        step.model = (!model.is_empty()).then_some(model);
        step.prompt = self.prompt.text().trim().to_owned();
    }

    fn select(&mut self, cx: &mut Cx, index: usize) {
        self.index = index;
        let step = &self.steps[index];
        self.provider.set_text(cx, &step.provider);
        self.model
            .set_text(cx, step.model.as_deref().unwrap_or_default());
        self.prompt.set_text(cx, &step.prompt);
    }

    pub(super) fn definition(&mut self) -> Result<WorkflowDefinition, String> {
        self.capture();
        let name = self.name.text().trim().to_owned();
        validate_definition(&name, &self.steps)?;
        Ok(WorkflowDefinition {
            name,
            steps: self.steps.clone(),
        })
    }

    pub(super) fn automatic_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|step| !step.require_approval)
            .count()
    }

    pub(super) fn save(&mut self, ops: &mut SheetOps, target: &PanelTarget) -> Result<(), String> {
        let definition = self.definition()?;
        ops.request(
            &target.server_id,
            json!({
                "type":"automation.workflow.save.request", "workspaceId":target.workspace_id,
                "workflowId":self.id, "revision":self.revision, "definition":definition,
            }),
            "automation.workflow.save.response",
            "workflow.save",
        );
        Ok(())
    }

    pub(super) fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.name.handle_event(cx, event, scope);
        if let Some(FieldEvent::Changed(provider)) = self.provider.handle_event(cx, event, scope)
            && self.steps[self.index].provider != provider
        {
            self.model.set_text(cx, "");
            self.steps[self.index].provider = provider;
        }
        self.model.handle_event(cx, event, scope);
        self.prompt.handle_event(cx, event, scope);
    }

    pub(super) fn change(&mut self, cx: &mut Cx, id: &str) {
        self.capture();
        let index = self.index;
        let next = match id {
            "gate" => {
                self.steps[index].require_approval = !self.steps[index].require_approval;
                return;
            }
            "add" if self.steps.len() < MAX_STEPS => {
                self.steps.insert(index + 1, WorkflowStep::default());
                index + 1
            }
            "remove" if self.steps.len() > 1 => {
                self.steps.remove(index);
                index.min(self.steps.len() - 1)
            }
            "earlier" if index > 0 => {
                self.steps.swap(index - 1, index);
                index - 1
            }
            "later" if index + 1 < self.steps.len() => {
                self.steps.swap(index + 1, index);
                index + 1
            }
            "prev" if index > 0 => index - 1,
            "next" if index + 1 < self.steps.len() => index + 1,
            _ => return,
        };
        self.select(cx, next);
    }
}

pub(super) fn validate_definition(name: &str, steps: &[WorkflowStep]) -> Result<(), String> {
    if name.trim().is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(tr("workflows.invalidName"));
    }
    for (i, step) in steps.iter().enumerate() {
        if !valid_step(step) {
            return Err(tr_args(
                "workflows.invalidStep",
                &[("step", &(i + 1).to_string())],
            ));
        }
    }
    Ok(())
}

fn valid_step(step: &WorkflowStep) -> bool {
    !step.provider.is_empty()
        && step.provider.len() <= MAX_PROVIDER_BYTES
        && !step.provider.contains('/')
        && !step
            .provider
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        && step.model.as_deref().is_none_or(|model| {
            model.len() <= MAX_MODEL_BYTES && !model.chars().any(char::is_control)
        })
        && !step.prompt.trim().is_empty()
        && step.prompt.len() <= MAX_PROMPT_BYTES
        && !step.prompt.contains('\0')
}

fn phase_label(phase: Phase) -> String {
    tr(match phase {
        Phase::Ready => "workflows.ready",
        Phase::AwaitingApproval => "workflows.waiting",
        Phase::Running => "workflows.running",
        Phase::Stopping => "workflows.stopping",
        Phase::StopFailed => "workflows.stopFailed",
        Phase::Failed => "workflows.failed",
        Phase::Stopped => "workflows.stopped",
        Phase::Succeeded => "workflows.succeeded",
        Phase::Interrupted => "workflows.interrupted",
    })
}

fn progress(run: &WorkflowRun) -> String {
    format!(
        "{} · {}/{}",
        phase_label(run.phase),
        run.completed.len(),
        run.steps.len()
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Refresh {
    List,
    Detail,
    Background,
}

struct WorkflowsSheet {
    target: PanelTarget,
    records: Vec<Workflow>,
    selected: Option<String>,
    draft: Option<Editor>,
    pending: bool,
    poll: Option<Timer>,
    poll_generation: u64,
    refresh: bool,
    error: Option<String>,
}

impl WorkflowsSheet {
    fn new(target: PanelTarget) -> Self {
        Self {
            target,
            records: Vec::new(),
            selected: None,
            draft: None,
            pending: false,
            poll: None,
            poll_generation: 0,
            refresh: false,
            error: None,
        }
    }

    fn connected(&mut self, state: &CoreState) -> bool {
        let host = super::inbox::live_host(state, &self.target.server_id);
        self.error = match host {
            _ if self.target.workspace_id.is_empty() => Some(tr("workflows.notLinked")),
            None => Some(tr("workflows.offline")),
            Some(host) if !host.supports(FEATURE) => Some(tr("workflows.updateHost")),
            Some(host) => {
                // The session may be in a subdirectory. Bind the editor to the
                // directory row, and never retarget an open draft on refresh.
                let directory = host
                    .workspace(&self.target.workspace_id)
                    .and_then(|workspace| workspace["workspaceDirectory"].as_str())
                    .filter(|path| !path.is_empty());
                if self.draft.is_some() {
                    (directory != Some(self.target.cwd.as_str())).then(|| tr("workflows.notLinked"))
                } else {
                    if let Some(path) = directory {
                        path.clone_into(&mut self.target.cwd);
                    }
                    None
                }
            }
        };
        self.error.is_none()
    }

    fn current(&self) -> Option<&Workflow> {
        self.selected
            .as_deref()
            .and_then(|id| self.records.iter().find(|record| record.id == id))
    }

    fn cancel_poll(&mut self, cx: &mut Cx) {
        // A passive read must not lock Stop or Back, nor settle a newer mutation.
        self.poll_generation += 1;
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
        self.refresh = false;
    }

    fn schedule_poll(&mut self, cx: &mut Cx) {
        self.cancel_poll(cx);
        if self
            .current()
            .and_then(|record| record.run.as_ref())
            .is_some_and(|run| matches!(run.phase, Phase::Ready | Phase::Running | Phase::Stopping))
        {
            self.poll = Some(cx.start_timeout(2.0));
        }
    }

    fn load(&mut self, ops: &mut SheetOps, refresh: Refresh) {
        if !self.connected(&ops.state) {
            return;
        }
        let mut request = json!({"type":"automation.workflow.list.request","workspaceId":self.target.workspace_id});
        if refresh != Refresh::List {
            let Some(record) = self.current() else { return };
            request["workflowId"] = json!(record.id);
            request["revision"] = json!(record.revision);
        }
        let background;
        let tag: &str = match refresh {
            Refresh::List => "workflow.list",
            Refresh::Detail => "workflow.poll",
            Refresh::Background => {
                background = format!("workflow.background:{}", self.poll_generation);
                &background
            }
        };
        ops.request(
            &self.target.server_id,
            request,
            "automation.workflow.list.response",
            tag,
        );
        self.pending = refresh != Refresh::Background;
    }

    fn control(&mut self, ops: &mut SheetOps, action: Action) {
        if !self.connected(&ops.state) {
            return;
        }
        let Some(record) = self.current() else { return };
        let tag = if action == Action::Delete {
            "workflow.delete"
        } else {
            "workflow.control"
        };
        ops.request(&self.target.server_id, json!({
            "type":"automation.workflow.control.request", "workspaceId":self.target.workspace_id,
            "workflowId":record.id, "revision":record.revision, "action":action,
        }), "automation.workflow.control.response", tag);
        self.pending = true;
    }

    fn update(&mut self, record: Workflow) {
        self.selected = Some(record.id.clone());
        if let Some(previous) = self.records.iter_mut().find(|old| old.id == record.id) {
            *previous = record;
        } else {
            self.records.push(record);
        }
    }

    fn back(&mut self, cx: &mut Cx, ops: &mut SheetOps) {
        self.cancel_poll(cx);
        self.error = None;
        if self.draft.take().is_none() {
            self.selected = None;
            self.load(ops, Refresh::List);
        }
    }

    fn show_attempt(&self, ops: &mut SheetOps, agent_id: &str) -> bool {
        let Some(run) = self.current().and_then(|record| record.run.as_ref()) else {
            return false;
        };
        if !run
            .current
            .iter()
            .chain(&run.completed)
            .any(|a| a.agent_id == agent_id)
        {
            return false;
        }
        let Some(target) = super::inbox::session(&ops.state, &self.target.server_id, agent_id)
            .filter(|target| target.workspace_id == self.target.workspace_id)
        else {
            return false;
        };
        super::inbox::open_destination(
            ops,
            UiEffect::OpenTab {
                target,
                placement: TabPlacement::Main,
            },
        );
        true
    }
}

pub(super) struct Body<'a, 'b, 'c, 'd> {
    pub(super) ui: &'a mut Ui<'b>,
    pub(super) cx: &'a mut Cx2d<'c, 'd>,
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) w: f64,
    pub(super) interactive: bool,
}

impl Body<'_, '_, '_, '_> {
    pub(super) fn note(&mut self, text: &str, error: bool) {
        self.y += hint(self.ui, self.cx, self.x, self.y, self.w, text, error);
    }

    pub(super) fn divider(&mut self) {
        self.y += separator(self.ui, self.cx, self.x, self.y, self.w);
    }

    pub(super) fn action(&mut self, id: &str, icon: &str, text: &str) {
        let color = if matches!(id, "delete" | "remove" | "stop") {
            self.ui.p.danger
        } else {
            self.ui.p.foreground
        };
        self.y += action_label(
            self.ui,
            self.cx,
            rect(self.x, self.y, self.w, 0.0),
            self.interactive.then_some(id),
            text,
            Some(icon),
            false,
            Some(color),
        )
        .size
        .y;
    }

    pub(super) fn field(
        &mut self,
        scope: &mut Scope,
        field: &mut Field,
        label: &str,
        prompt: bool,
    ) {
        self.note(label, false);
        let height = if prompt {
            112.0
        } else if self.ui.compact {
            44.0
        } else {
            34.0
        };
        field.set_read_only(self.cx, !self.interactive);
        field.draw(
            self.cx,
            scope,
            rect(self.x + 4.0, self.y, self.w - 8.0, height),
        );
        self.y += height + 4.0;
    }

    pub(super) fn editor(&mut self, scope: &mut Scope, editor: &mut Editor) {
        self.field(scope, &mut editor.name, &tr("workflows.name"), false);
        self.divider();
        let index = editor.index;
        self.note(
            &format!(
                "{} {}/{}",
                tr("workflows.step"),
                index + 1,
                editor.steps.len()
            ),
            false,
        );
        if index > 0 {
            self.action("prev", "chevron-left", &tr("workflows.previous"));
        }
        if index + 1 < editor.steps.len() {
            self.action("next", "chevron-right", &tr("workflows.next"));
        }
        self.field(
            scope,
            &mut editor.provider,
            &tr("workflows.provider"),
            false,
        );
        self.field(scope, &mut editor.model, &tr("workflows.model"), false);
        self.field(scope, &mut editor.prompt, &tr("workflows.prompt"), true);
        if editor.steps[index].require_approval {
            self.action("gate", "check", &tr("workflows.gated"));
        } else {
            self.action("gate", "play", &tr("workflows.automatic"));
        }
        self.divider();
        if editor.steps.len() < MAX_STEPS {
            self.action("add", "plus", &tr("workflows.add"));
        }
        if index > 0 {
            self.action("earlier", "arrow-up", &tr("workflows.earlier"));
        }
        if index + 1 < editor.steps.len() {
            self.action("later", "arrow-down", &tr("workflows.later"));
        }
        if editor.steps.len() > 1 {
            self.action("remove", "trash-2", &tr("workflows.remove"));
        }
        self.note(&tr("workflows.saveHint"), false);
    }

    fn details(&mut self, record: &Workflow) {
        let run = record.run.as_ref();
        if let Some(run) = run {
            self.note(&progress(run), false);
            if let Some(error) = &run.error {
                self.note(error, true);
            }
            if run.phase == Phase::Interrupted {
                self.note(&tr("workflows.checkSession"), true);
            }
            if let Some(current) = &run.current {
                self.action(
                    &format!("session:{}", current.agent_id),
                    "external-link",
                    &tr("workflows.session"),
                );
            }
            if run.phase == Phase::AwaitingApproval {
                if let Some(previous) = run
                    .completed
                    .last()
                    .and_then(|attempt| attempt.output.as_deref())
                {
                    self.note(&tr("workflows.previousResult"), false);
                    self.note(previous, false);
                }
                if let Some(step) = run.steps.get(run.completed.len()) {
                    self.note(&step_description(step), false);
                    self.note(&step.prompt, false);
                }
                self.action("approve", "check", &tr("workflows.approve"));
            }
            if matches!(
                run.phase,
                Phase::Running | Phase::Ready | Phase::AwaitingApproval | Phase::StopFailed
            ) {
                self.action("stop", "square", &tr("workflows.stop"));
            }
            if run.phase.retryable() {
                self.action("retry", "rotate-ccw", &tr("workflows.retry"));
            }
        }
        if run.is_none_or(|run| !run.phase.active() && run.phase != Phase::StopFailed) {
            self.action("start", "play", &tr("workflows.start"));
            self.action("edit", "pencil", &tr("workflows.edit"));
            self.action("delete", "trash-2", &tr("workflows.delete"));
        }
        self.action("refresh", "refresh-cw", &tr("workflows.refresh"));
        self.divider();
        if let Some(run) = run {
            self.note(&tr("workflows.lastRun"), false);
            for (index, step) in run.steps.iter().enumerate() {
                self.note(&format!("{}. {}", index + 1, step_description(step)), false);
                self.note(&step.prompt, false);
                if let Some(attempt) = run.completed.get(index) {
                    self.action(
                        &format!("session:{}", attempt.agent_id),
                        "check",
                        &tr("workflows.completedSession"),
                    );
                    if let Some(output) = &attempt.output {
                        self.note(output, false);
                    }
                }
            }
            if run.steps == record.definition.steps {
                return;
            }
            self.divider();
        }
        self.note(&tr("workflows.template"), false);
        for (i, step) in record.definition.steps.iter().enumerate() {
            self.note(&format!("{}. {}", i + 1, step_description(step)), false);
            self.note(&step.prompt, false);
        }
    }
}

fn step_description(step: &WorkflowStep) -> String {
    format!(
        "{} · {} · {}",
        step.provider,
        step.model
            .clone()
            .unwrap_or_else(|| tr("workflows.defaultModel")),
        tr(if step.require_approval {
            "workflows.gated"
        } else {
            "workflows.automatic"
        })
    )
}

impl Sheet for WorkflowsSheet {
    fn title(&self) -> String {
        if self.draft.is_some() {
            tr("workflows.edit")
        } else if let Some(record) = self.current() {
            record.definition.name.clone()
        } else {
            tr("workflows.title")
        }
    }

    fn can_go_back(&self) -> bool {
        self.draft.is_some() || self.selected.is_some()
    }

    fn max_width(&self) -> f64 {
        610.0
    }

    fn footer_height(&self) -> f64 {
        if self.draft.is_some() { 44.0 } else { 0.0 }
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
        if self.draft.is_none() {
            return;
        }
        ui.button(
            cx,
            rect(x, y, w, 40.0),
            "save",
            &tr("workflows.save"),
            None,
            crate::shell::ui::Variant::Primary,
            crate::theme::ControlSize::Sm,
            interactive && !self.pending,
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
        let mut body = Body {
            ui,
            cx,
            x,
            y,
            w,
            interactive: interactive && !self.pending,
        };
        let cwd = self
            .current()
            .map_or(&self.target.cwd, |record| &record.cwd);
        body.note(&format!("{} · {cwd}", self.target.server_id), false);
        if let Some(error) = &self.error {
            body.note(error, true);
        }
        if self.pending && self.current().is_none() {
            body.note(&tr("workflows.loading"), false);
        }
        if let Some(editor) = &mut self.draft {
            body.editor(scope, editor);
        } else if let Some(record) = self.current() {
            body.details(record);
        } else {
            body.note(&tr("workflows.intro"), false);
            if self.records.len() < MAX_WORKFLOWS {
                body.action("new", "plus", &tr("workflows.new"));
            }
            body.action("refresh", "refresh-cw", &tr("workflows.refresh"));
            for record in &self.records {
                body.divider();
                body.action(
                    &format!("view:{}", record.id),
                    "chevron-right",
                    &record.definition.name,
                );
                if let Some(run) = &record.run {
                    body.note(&progress(run), false);
                }
            }
        }
        body.y - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        self.error = None;
        match id {
            "sheet:back" => self.back(cx, ops),
            "refresh" => {
                self.cancel_poll(cx);
                let refresh = if self.selected.is_some() {
                    Refresh::Detail
                } else {
                    Refresh::List
                };
                self.load(ops, refresh);
            }
            "new" | "edit" => {
                self.cancel_poll(cx);
                self.draft = Some(Editor::new(self.current()));
            }
            "save" => {
                if !self.connected(&ops.state) {
                    return SheetFlow::Stay;
                }
                if let Some(editor) = &mut self.draft {
                    match editor.save(ops, &self.target) {
                        Ok(()) => self.pending = true,
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            "start" | "approve" | "retry" | "delete" => {
                self.cancel_poll(cx);
                let (label, warning) = match id {
                    "start" => ("workflows.start", "workflows.confirmStart"),
                    "approve" => ("workflows.approve", "workflows.confirmApprove"),
                    "retry" => ("workflows.retry", "workflows.confirmRetry"),
                    _ => ("workflows.delete", "workflows.confirmDelete"),
                };
                let Some(record) = self.current() else {
                    return SheetFlow::Stay;
                };
                let message = format!(
                    "{} · {}\n{}\n\n{}",
                    self.target.server_id,
                    record.cwd,
                    record.definition.name,
                    tr(warning)
                );
                return SheetFlow::Push(Box::new(ConfirmSheet::new(
                    ops,
                    &tr(label),
                    &message,
                    &tr(label),
                    id == "delete",
                    id,
                )));
            }
            "stop" => {
                self.cancel_poll(cx);
                self.control(ops, Action::Stop);
            }
            _ if id.starts_with("view:") => {
                let workflow_id = &id[5..];
                if self.records.iter().any(|record| record.id == workflow_id) {
                    self.selected = Some(workflow_id.to_owned());
                    self.load(ops, Refresh::Detail);
                }
            }
            _ if id.starts_with("session:") => {
                if self.show_attempt(ops, &id[8..]) {
                    self.cancel_poll(cx);
                    return SheetFlow::Close;
                }
                self.error = Some(tr("workflows.sessionMissing"));
            }
            _ => {
                if let Some(editor) = &mut self.draft {
                    editor.change(cx, id);
                }
            }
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
        if !self.pending && value == true {
            let action = match tag {
                "start" => Action::Start,
                "approve" => Action::Approve,
                "retry" => Action::Retry,
                "delete" => Action::Delete,
                _ => return SheetFlow::Stay,
            };
            self.control(ops, action);
        } else {
            self.schedule_poll(cx);
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self
            .poll
            .is_some_and(|timer| timer.is_event(event).is_some())
        {
            self.poll = None;
            self.refresh = true;
        }
        if let Some(editor) = &mut self.draft
            && !self.pending
        {
            editor.handle_event(cx, event, scope);
        }
        SheetFlow::Stay
    }

    fn after_event(&mut self, _cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.refresh) && !self.pending && self.draft.is_none() {
            self.load(ops, Refresh::Background);
        }
        SheetFlow::Stay
    }

    fn on_response(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        _ops: &mut SheetOps,
    ) -> SheetFlow {
        if self.receive(tag, result) {
            self.schedule_poll(cx);
        }
        SheetFlow::Stay
    }

    fn closed(&mut self, cx: &mut Cx, _ops: &mut SheetOps) {
        self.cancel_poll(cx);
    }
}

impl WorkflowsSheet {
    fn receive(&mut self, tag: &str, result: &Result<Value, CoreError>) -> bool {
        let tag = if let Some(generation) = tag.strip_prefix("workflow.background:") {
            if generation.parse::<u64>().ok() != Some(self.poll_generation) {
                return false;
            }
            "workflow.poll"
        } else {
            self.pending = false;
            tag
        };
        if let Some(error) = response_message(result) {
            self.error = Some(error);
            return false;
        }
        let Ok(payload) = result else { return false };
        if let Err(error) = self.apply_reply(tag, payload) {
            self.error = Some(error);
            return false;
        }
        true
    }

    fn apply_reply(&mut self, tag: &str, payload: &Value) -> Result<(), String> {
        let invalid = || tr("shell.commands.hostRejected");
        let valid = |record: &Workflow| {
            record.workspace_id == self.target.workspace_id && !record.definition.steps.is_empty()
        };
        let record = match tag {
            "workflow.poll" if payload["unchanged"] == true => return Ok(()),
            "workflow.list" | "workflow.poll" => {
                let mut workflows: Vec<Workflow> =
                    serde_json::from_value(payload["workflows"].clone())
                        .map_err(|e| e.to_string())?;
                if !workflows.iter().all(valid) {
                    return Err(invalid());
                }
                if tag == "workflow.list" {
                    self.records = workflows;
                    return Ok(());
                }
                if workflows.len() > 1 {
                    return Err(invalid());
                }
                workflows.pop()
            }
            "workflow.delete" if payload.get("workflow") == Some(&Value::Null) => None,
            "workflow.control" | "workflow.save" => {
                let record: Workflow = serde_json::from_value(payload["workflow"].clone())
                    .map_err(|e| e.to_string())?;
                if !valid(&record) {
                    return Err(invalid());
                }
                Some(record)
            }
            _ => return Err(invalid()),
        };
        let Some(record) = record else {
            self.records
                .retain(|record| self.selected.as_deref() != Some(record.id.as_str()));
            self.selected = None;
            if tag == "workflow.poll" {
                self.error = Some(tr("workflows.missing"));
            }
            return Ok(());
        };
        let expected = if tag == "workflow.save" {
            self.draft.as_ref().map(|editor| editor.id.as_str())
        } else {
            self.selected.as_deref()
        };
        if expected != Some(record.id.as_str()) {
            return Err(invalid());
        }
        self.update(record);
        self.draft = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_editor_uses_published_workspace_not_session_subdirectory_and_rejects_moves() {
        use psess_gui_core::DirectorySnapshot;
        use std::sync::Arc;
        let published = |directory: Option<&str>| {
            let mut state = CoreState::new(json!({"hosts":[{"serverId":"host","directoryKey":1,
                "status":"connected","serverInfo":{"features":{(FEATURE):true}}}]}));
            let rows = directory
                .into_iter()
                .map(|path| Arc::new(json!({"id":"workspace","workspaceDirectory":path})))
                .collect();
            let snapshot = DirectorySnapshot {
                workspaces: Arc::new(rows),
                ..Default::default()
            };
            state.directories = Arc::new([(1, Arc::new(snapshot))].into());
            state
        };
        let target = PanelTarget::agent("host", "workspace", "/repo/src", "parent", "");
        let mut sheet = WorkflowsSheet::new(target);
        let state = published(Some("/repo"));
        assert!(sheet.connected(&state));
        assert_eq!(sheet.target.cwd, "/repo");
        sheet.draft = Some(Editor::new(None));
        assert!(sheet.connected(&state));
        assert!(!sheet.connected(&published(Some("/moved"))));
        assert!(!sheet.connected(&published(None)));
        assert_eq!(sheet.target.cwd, "/repo");
        assert!(sheet.connected(&state));
    }

    #[test]
    fn cancelled_poll_cannot_settle_stop_or_replace_another_selection() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let target = PanelTarget::agent("host", "workspace", "/repo", "parent", "");
        let mut sheet = WorkflowsSheet::new(target);
        let tag = format!("workflow.background:{}", sheet.poll_generation);
        sheet.selected = Some("running".into());
        sheet.cancel_poll(&mut cx);
        sheet.pending = true;
        assert!(!sheet.receive(&tag, &Ok(json!({"error":"late read failure"}))));
        assert!(sheet.pending);
        assert!(sheet.error.is_none());
        sheet.pending = false;
        sheet.selected = Some("other".into());
        assert!(!sheet.receive(&tag, &Ok(json!({"workflows":[]}))));
        assert_eq!(sheet.selected.as_deref(), Some("other"));
    }

    #[test]
    fn workflow_replies_must_match_the_workspace_and_the_edited_template() {
        let target = PanelTarget::agent("host", "workspace", "/repo", "parent", "");
        let mut sheet = WorkflowsSheet::new(target);
        let editor = Editor::new(None);
        let mut record = json!({"id":editor.id, "workspaceId":"other","cwd":"/repo",
            "revision":1,"definition":{"name":"Check","steps":editor.steps}});
        assert!(
            sheet
                .apply_reply("workflow.list", &json!({"workflows":[record]}))
                .is_err()
        );
        sheet.draft = Some(editor);
        record["workspaceId"] = json!("workspace");
        let id = record["id"].take();
        record["id"] = json!("different");
        assert!(
            sheet
                .apply_reply("workflow.save", &json!({"workflow":record}))
                .is_err()
        );
        assert!(sheet.draft.is_some());
        record["id"] = id;
        sheet
            .apply_reply("workflow.save", &json!({"workflow":record}))
            .unwrap();
        assert!(sheet.draft.is_none());
        assert_eq!(sheet.current().unwrap().definition.name, "Check");
        record["definition"]["steps"] = json!([]);
        assert!(
            sheet
                .apply_reply("workflow.poll", &json!({"workflows":[record]}))
                .is_err()
        );
        assert!(!sheet.current().unwrap().definition.steps.is_empty());
    }

    #[test]
    fn editor_preserves_per_step_model_and_approval_and_rejects_invalid_prompts() {
        let record = Workflow {
            id: "example".into(),
            workspace_id: "linked".into(),
            cwd: "/repo".into(),
            revision: 3,
            definition: WorkflowDefinition {
                name: "Review".into(),
                steps: vec![
                    WorkflowStep {
                        provider: "omp".into(),
                        model: Some("openai/gpt-5".into()),
                        prompt: "Inspect".into(),
                        require_approval: false,
                    },
                    WorkflowStep {
                        provider: "codex".into(),
                        prompt: "Verify".into(),
                        ..Default::default()
                    },
                ],
            },
            run: None,
        };
        let mut editor = Editor::new(Some(&record));
        assert_eq!(editor.definition().unwrap(), record.definition);
        editor.steps[1].prompt.clear();
        assert!(editor.definition().is_err());
        editor.steps[1].prompt = "Review".into();
        editor.steps[1].provider = "omp/another-provider".into();
        assert!(editor.definition().is_err());
        editor.steps[1].provider = "claude".into();
        editor.steps[1].prompt = "검".repeat(MAX_PROMPT_BYTES / 3 + 1);
        assert!(editor.definition().is_err());
    }
}
