//! Plain-data extension panels. Only explicitly approved actions send an RPC;
//! a draft action stays local and is pinned to the session that opened the sheet.

use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreState};
use psess_protocol::plugin_ui::{
    Action, Catalog, Content, Entry, Interaction, Scalar, SettingKind, SettingsReply,
    SettingsState, Text, Tone, Widget,
};
use serde_json::{Value, json};

use crate::common::paint::{Font, rect};
use crate::common::{PanelTarget, UiContext, UiEffect, locale_tag, tr, tr_args};
use crate::features::composer;
use crate::shell::hosts;
use crate::shell::sheets::{ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops};
use crate::shell::ui::{Ui, Variant};
use crate::shell::{PsessShell, response_message};
use crate::theme::ControlSize;

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut sheet = Extensions {
        target,
        host_label: String::new(),
        unavailable: None,
        draft_available: false,
        catalog: None,
        next_page: false,
        list_pending: false,
        list_error: None,
        panel: None,
        approval: None,
    };
    sheet.sync(shell, &ui.state);
    let mut ops = SheetOps::new(ui);
    if sheet.unavailable.is_none() {
        sheet.list(&mut ops, None);
    }
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

struct Panel {
    entry: Entry,
    content: Option<Content>,
    result: Option<Content>,
    settings: Option<SettingsState>,
    fields: Vec<Option<Field>>,
    view_pending: bool,
    action_pending: bool,
    settings_pending: bool,
    saving: Option<usize>,
    view_error: Option<String>,
    action_error: Option<String>,
    settings_error: Option<String>,
}

impl Panel {
    fn new(entry: Entry) -> Self {
        Self {
            fields: entry.ui.settings.iter().map(|_| None).collect(),
            entry,
            content: None,
            result: None,
            settings: None,
            view_pending: false,
            action_pending: false,
            settings_pending: false,
            saving: None,
            view_error: None,
            action_error: None,
            settings_error: None,
        }
    }

    fn pending(&self) -> bool {
        self.view_pending || self.action_pending || self.settings_pending
    }

    fn request(&self, ops: &mut SheetOps, host: &str, tag: &str, interaction: Interaction) {
        ops.request(
            host,
            json!({
                "type":"plugin.ui.interact.request",
                "pluginId":self.entry.plugin_id,
                "generation":self.entry.generation,
                "interaction":interaction,
            }),
            "plugin.ui.interact.response",
            tag,
        );
    }

    fn refresh(&mut self, ops: &mut SheetOps, host: &str) {
        if self.entry.ui.live {
            self.view_pending = true;
            self.view_error = None;
            self.request(ops, host, "view", Interaction::View);
        }
        self.load_settings(ops, host);
    }

    fn load_settings(&mut self, ops: &mut SheetOps, host: &str) {
        if !self.entry.ui.settings.is_empty() {
            self.settings_pending = true;
            self.settings_error = None;
            self.request(ops, host, "settings", Interaction::ReadSettings);
        }
    }
}

enum Approval {
    Run(String),
    Draft(String),
    Save {
        index: usize,
        value: Scalar,
        revision: String,
    },
}

struct Extensions {
    target: PanelTarget,
    host_label: String,
    unavailable: Option<&'static str>,
    draft_available: bool,
    catalog: Option<Catalog>,
    next_page: bool,
    list_pending: bool,
    list_error: Option<String>,
    panel: Option<Panel>,
    approval: Option<Approval>,
}

fn localized(text: &Text) -> &str {
    text.localized(locale_tag())
}

fn draft_target(target: &PanelTarget, state: &CoreState) -> bool {
    target.kind == "agent"
        && target.id.as_deref().is_some_and(|id| {
            hosts::host(state, &target.server_id)
                .and_then(|host| host.agent(id))
                .is_some()
        })
}

impl Extensions {
    fn list(&mut self, ops: &mut SheetOps, after: Option<String>) {
        let mut message = json!({"type":"plugin.ui.list.request"});
        if let Some(after) = &after {
            message["after"] = json!(after);
        }
        self.list_pending = true;
        self.list_error = None;
        ops.request(
            &self.target.server_id,
            message,
            "plugin.ui.list.response",
            if after.is_some() { "next" } else { "list" },
        );
    }

    fn approve(
        &mut self,
        ops: &SheetOps,
        approval: Approval,
        title: &str,
        message: &str,
        label: &str,
    ) -> SheetFlow {
        self.approval = Some(approval);
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            title,
            message,
            label,
            false,
            "extension-approval",
        )))
    }
}

impl Sheet for Extensions {
    fn title(&self) -> String {
        tr("extensions.title")
    }

    fn can_go_back(&self) -> bool {
        self.panel.as_ref().is_some_and(|panel| !panel.pending())
    }

    fn sync(&mut self, _shell: &PsessShell, state: &CoreState) {
        let host = hosts::host(state, &self.target.server_id);
        self.unavailable = match host {
            Some(host) if host.connected() && host.supports("pluginDeclarativeUi") => None,
            Some(host) if host.connected() => Some("extensions.updateHost"),
            _ => Some("extensions.offline"),
        };
        self.host_label = host.map_or_else(
            || self.target.server_id.clone(),
            |host| host.display_label(),
        );
        self.draft_available = draft_target(&self.target, state);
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
        let mut p = Paint {
            cx,
            ui,
            x,
            y,
            w,
            enabled: interactive && self.unavailable.is_none(),
        };
        p.note(&self.host_label);
        if let Some(key) = self.unavailable {
            p.note(&tr(key));
        }
        if let Some(panel) = &mut self.panel {
            draw_panel(&mut p, scope, panel, self.draft_available);
        } else {
            if self.list_pending {
                p.note(&tr("extensions.loading"));
            }
            if let Some(error) = &self.list_error {
                p.error(error);
            }
            if let Some(catalog) = &self.catalog {
                if catalog.entries.is_empty() && !self.list_pending {
                    p.note(&tr("extensions.empty"));
                }
                for (index, entry) in catalog.entries.iter().enumerate() {
                    p.button(
                        &format!("open:{index}"),
                        localized(&entry.ui.title),
                        !self.list_pending,
                    );
                    p.note(&entry.plugin_id);
                    if let Some(badge) = &entry.ui.badge {
                        p.badge(localized(&badge.text), badge.tone);
                    }
                }
                if catalog.next.is_some() {
                    p.button("next", &tr("extensions.more"), !self.list_pending);
                }
            }
            let key = if self.next_page {
                "extensions.first"
            } else {
                "extensions.refresh"
            };
            p.button("list", &tr(key), !self.list_pending);
        }
        p.y - y
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if id == "sheet:back" {
            if self.panel.as_ref().is_none_or(|panel| !panel.pending()) {
                self.panel = None;
            }
            return SheetFlow::Stay;
        }
        if self.unavailable.is_some() || self.approval.is_some() {
            return SheetFlow::Stay;
        }
        let Some(panel) = &mut self.panel else {
            if !self.list_pending {
                if id == "list" {
                    self.list(ops, None);
                }
                if let Some(entry) =
                    selected(id, "open:").and_then(|i| self.catalog.as_ref()?.entries.get(i))
                {
                    let mut panel = Panel::new(entry.clone());
                    panel.refresh(ops, &self.target.server_id);
                    self.panel = Some(panel);
                } else if id == "next"
                    && let Some(next) = self.catalog.as_ref().and_then(|c| c.next.clone())
                {
                    self.list(ops, Some(next));
                }
            }
            return SheetFlow::Stay;
        };
        if panel.pending() {
            return SheetFlow::Stay;
        }
        if id == "refresh" {
            panel.refresh(ops, &self.target.server_id);
        }
        if let Some(action) = selected(id, "action:").and_then(|i| panel.entry.ui.actions.get(i)) {
            let plugin = panel.entry.plugin_id.as_str();
            let label = localized(action.label());
            return match action {
                Action::Rpc { id, .. } => {
                    let message = tr_args(
                        "extensions.confirmRun",
                        &[
                            ("plugin", plugin),
                            ("host", &self.host_label),
                            ("action", label),
                        ],
                    );
                    let approval = Approval::Run(id.clone());
                    self.approve(
                        ops,
                        approval,
                        &tr("extensions.runTitle"),
                        &message,
                        &tr("extensions.run"),
                    )
                }
                Action::Draft { text, .. } if self.draft_available => {
                    let agent = self
                        .target
                        .title
                        .as_deref()
                        .or(self.target.id.as_deref())
                        .unwrap_or("");
                    let message = tr_args(
                        "extensions.confirmDraft",
                        &[
                            ("plugin", plugin),
                            ("host", &self.host_label),
                            ("session", agent),
                            ("text", localized(text)),
                        ],
                    );
                    let approval = Approval::Draft(localized(text).to_owned());
                    self.approve(
                        ops,
                        approval,
                        &tr("extensions.draftTitle"),
                        &message,
                        &tr("extensions.insert"),
                    )
                }
                _ => SheetFlow::Stay,
            };
        }
        if let Some(index) = selected(id, "setting:")
            && let Some(field) = panel.entry.ui.settings.get(index)
            && let Some(state) = &panel.settings
        {
            let value = match (field.control, state.values.get(&field.id)) {
                (SettingKind::Toggle, Some(Scalar::Bool(value))) => Some(Scalar::Bool(!value)),
                (SettingKind::Integer { .. }, _) => panel.fields[index]
                    .as_ref()
                    .and_then(|field| field.text().trim().parse::<i64>().ok().map(Scalar::Integer)),
                _ => None,
            };
            let Some(value) = value.filter(|value| field.accepts(*value)) else {
                panel.settings_error = Some(tr("extensions.invalidValue"));
                return SheetFlow::Stay;
            };
            if state.values.get(&field.id) == Some(&value) {
                return SheetFlow::Stay;
            }
            let message = tr_args(
                "extensions.confirmSave",
                &[
                    ("plugin", &panel.entry.plugin_id),
                    ("host", &self.host_label),
                    ("setting", localized(&field.label)),
                    ("value", &scalar_text(value)),
                ],
            );
            let approval = Approval::Save {
                index,
                value,
                revision: state.revision.clone(),
            };
            return self.approve(
                ops,
                approval,
                &tr("extensions.saveTitle"),
                &message,
                &tr("extensions.save"),
            );
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.unavailable.is_none()
            && let Some(panel) = &mut self.panel
            && !panel.settings_pending
            && panel.settings.is_some()
        {
            for field in panel.fields.iter_mut().flatten() {
                let _ = field.handle_event(cx, event, scope);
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
        if tag != "extension-approval" {
            return SheetFlow::Stay;
        }
        let Some(approval) = self.approval.take() else {
            return SheetFlow::Stay;
        };
        if value != &Value::Bool(true) {
            return SheetFlow::Stay;
        }
        if !hosts::host(&ops.state, &self.target.server_id)
            .is_some_and(|host| host.connected() && host.supports("pluginDeclarativeUi"))
        {
            ops.toast(tr("extensions.offline"), true);
            return SheetFlow::Stay;
        }
        let Some(panel) = &mut self.panel else {
            return SheetFlow::Stay;
        };
        match approval {
            Approval::Run(id) => {
                panel.action_error = None;
                panel.result = None;
                panel.action_pending = true;
                panel.request(ops, &self.target.server_id, "run", Interaction::Run { id });
            }
            Approval::Save {
                index,
                value,
                revision,
            } => {
                panel.settings_pending = true;
                panel.saving = Some(index);
                panel.settings_error = None;
                panel.request(
                    ops,
                    &self.target.server_id,
                    "save",
                    Interaction::SaveSetting {
                        id: panel.entry.ui.settings[index].id.clone(),
                        value,
                        revision,
                    },
                );
            }
            Approval::Draft(text) => {
                if draft_target(&self.target, &ops.state)
                    && composer::append_shared_content(cx, &self.target, &text, vec![], vec![])
                {
                    ops.effect(UiEffect::OpenSession {
                        host_id: self.target.server_id.clone(),
                        agent_id: self.target.id.as_ref().unwrap().clone(),
                    });
                    ops.toast(tr("extensions.draftInserted"), false);
                    return SheetFlow::Close;
                }
                ops.toast(tr("extensions.draftUnavailable"), true);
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
        let failed = response_message(result);
        let payload = result.as_ref().ok().filter(|_| failed.is_none());
        if matches!(tag, "list" | "next") {
            self.list_pending = false;
            if let Some(catalog) = payload.and_then(Catalog::parse) {
                self.catalog = Some(catalog);
                self.next_page = tag == "next";
            } else {
                self.list_error = Some(failed.unwrap_or_else(|| tr("extensions.invalidResponse")));
            }
            return SheetFlow::Stay;
        }
        let Some(panel) = &mut self.panel else {
            return SheetFlow::Stay;
        };
        let output = payload.and_then(|payload| payload.get("output"));
        match tag {
            "view" | "run" => {
                let (pending, error, content) = if tag == "view" {
                    (
                        &mut panel.view_pending,
                        &mut panel.view_error,
                        &mut panel.content,
                    )
                } else {
                    (
                        &mut panel.action_pending,
                        &mut panel.action_error,
                        &mut panel.result,
                    )
                };
                *pending = false;
                if let Some(value) = output.and_then(Content::parse) {
                    *content = Some(value);
                } else {
                    *error = Some(failed.unwrap_or_else(|| tr("extensions.invalidResponse")));
                }
            }
            "settings" | "save" => {
                panel.settings_pending = false;
                let saving = panel.saving.take();
                match output.and_then(SettingsReply::parse) {
                    Some(SettingsReply::Ready { state })
                        if panel.entry.ui.validate_settings(&state).is_ok() =>
                    {
                        for (index, setting) in panel.entry.ui.settings.iter().enumerate() {
                            if let Scalar::Integer(value) = state.values[&setting.id] {
                                let text = value.to_string();
                                let slot = &mut panel.fields[index];
                                if let Some(field) = slot {
                                    if saving.is_none() || saving == Some(index) {
                                        field.set_text(cx, &text);
                                    }
                                } else {
                                    *slot = Some(Field::new(&text, localized(&setting.label)));
                                }
                            }
                        }
                        panel.settings = Some(state);
                        if tag == "save" {
                            ops.toast(tr("extensions.saved"), false);
                            if panel.entry.ui.live {
                                panel.view_pending = true;
                                panel.view_error = None;
                                panel.request(
                                    ops,
                                    &self.target.server_id,
                                    "view",
                                    Interaction::View,
                                );
                            }
                        }
                    }
                    Some(SettingsReply::Conflict) => {
                        panel.settings = None;
                        panel.settings_error = Some(tr("extensions.conflict"));
                    }
                    Some(SettingsReply::Invalid) => {
                        panel.settings_error = Some(tr("extensions.invalidSettings"))
                    }
                    _ => {
                        panel.settings_error =
                            Some(failed.unwrap_or_else(|| tr("extensions.invalidResponse")))
                    }
                }
            }
            _ => {}
        }
        SheetFlow::Stay
    }
}

fn selected(id: &str, prefix: &str) -> Option<usize> {
    id.strip_prefix(prefix)?.parse().ok()
}

fn scalar_text(value: Scalar) -> String {
    match value {
        Scalar::Bool(true) => tr("extensions.on"),
        Scalar::Bool(false) => tr("extensions.off"),
        Scalar::Integer(value) => value.to_string(),
    }
}

fn draw_panel(p: &mut Paint<'_, '_, '_, '_>, scope: &mut Scope, panel: &mut Panel, draft: bool) {
    let ui = &panel.entry.ui;
    let enabled = !panel.pending();
    p.title(localized(&ui.title));
    p.note(&panel.entry.plugin_id);
    if let Some(description) = &ui.description {
        p.note(localized(description));
    }
    if let Some(badge) = &ui.badge {
        p.badge(localized(&badge.text), badge.tone);
    }
    if let Some(content) = &panel.content {
        p.content(content);
    }
    if panel.view_pending {
        p.note(&tr("extensions.loading"));
    }
    if let Some(error) = &panel.view_error {
        p.error(error);
    }
    if !ui.actions.is_empty() {
        p.title(&tr("extensions.actions"));
        for (index, action) in ui.actions.iter().enumerate() {
            p.button(
                &format!("action:{index}"),
                localized(action.label()),
                enabled && (draft || matches!(action, Action::Rpc { .. })),
            );
        }
    }
    if panel.action_pending {
        p.note(&tr("extensions.running"));
    }
    if let Some(error) = &panel.action_error {
        p.error(error);
    }
    if let Some(result) = &panel.result {
        p.title(&tr("extensions.result"));
        if result.widgets.is_empty() {
            p.note(&tr("extensions.completed"));
        }
        p.content(result);
    }
    if !ui.settings.is_empty() {
        p.title(&tr("extensions.settings"));
        if let Some(state) = &panel.settings {
            for (index, setting) in ui.settings.iter().enumerate() {
                p.note(localized(&setting.label));
                let value = state.values[&setting.id];
                let button = match setting.control {
                    SettingKind::Toggle => scalar_text(value),
                    SettingKind::Integer { min, max } => {
                        p.note(&tr_args(
                            "extensions.range",
                            &[("min", &min.to_string()), ("max", &max.to_string())],
                        ));
                        if let Some(field) = &mut panel.fields[index] {
                            field.set_read_only(p.cx, !p.enabled || !enabled);
                            let height = p.control_height();
                            field.draw(p.cx, scope, rect(p.x, p.y, p.w, height));
                            p.y += height + 6.0;
                        }
                        tr("extensions.save")
                    }
                };
                p.button(&format!("setting:{index}"), &button, enabled);
            }
        }
        if panel.settings_pending {
            p.note(&tr(if panel.saving.is_some() {
                "extensions.saving"
            } else {
                "extensions.loading"
            }));
        }
        if let Some(error) = &panel.settings_error {
            p.error(error);
        }
    }
    if ui.live || !ui.settings.is_empty() {
        p.button("refresh", &tr("extensions.refresh"), enabled);
    }
}

struct Paint<'a, 'b, 'cx, 'ui> {
    cx: &'a mut Cx2d<'b, 'cx>,
    ui: &'a mut Ui<'ui>,
    x: f64,
    y: f64,
    w: f64,
    enabled: bool,
}

impl Paint<'_, '_, '_, '_> {
    fn paragraph(&mut self, text: &str, font: Font, color: Vec4) {
        let spec = self.ui.spec(font, 14.0, color);
        self.y += self
            .ui
            .painter
            .paragraph(self.cx, dvec2(self.x, self.y), self.w, spec, text)
            .y
            + 6.0;
    }

    fn title(&mut self, text: &str) {
        self.paragraph(text, Font::Medium, self.ui.p.foreground);
    }
    fn note(&mut self, text: &str) {
        self.paragraph(text, Font::Regular, self.ui.p.muted);
    }
    fn error(&mut self, text: &str) {
        self.paragraph(text, Font::Regular, self.ui.p.danger);
    }

    fn badge(&mut self, text: &str, tone: Tone) {
        let p = self.ui.p;
        let color = match tone {
            Tone::Neutral => p.muted,
            Tone::Good => p.success,
            Tone::Warning => p.warning,
            Tone::Error => p.danger,
        };
        self.paragraph(text, Font::Medium, color);
    }

    fn control_height(&self) -> f64 {
        if self.ui.compact { 44.0 } else { 34.0 }
    }

    fn button(&mut self, id: &str, label: &str, enabled: bool) {
        let height = self.control_height();
        self.ui.button(
            self.cx,
            rect(self.x, self.y, self.w, height),
            id,
            label,
            None,
            Variant::Secondary,
            ControlSize::Sm,
            self.enabled && enabled,
        );
        self.y += height + 6.0;
    }

    fn bar(&mut self, filled: f64) {
        let p = self.ui.p;
        self.ui
            .fill(self.cx, rect(self.x, self.y, self.w, 5.0), p.surface3, 2.5);
        if filled > 0.0 {
            self.ui.fill(
                self.cx,
                rect(self.x, self.y, self.w * filled, 5.0),
                p.accent,
                2.5,
            );
        }
        self.y += 13.0;
    }

    fn content(&mut self, content: &Content) {
        for widget in &content.widgets {
            match widget {
                Widget::Text { text } => self.note(localized(text)),
                Widget::Status { badge } => self.badge(localized(&badge.text), badge.tone),
                Widget::Card { title, rows } => {
                    self.ui
                        .painter
                        .hline(self.cx, self.x, self.y, self.w, self.ui.p.surface3);
                    self.y += 8.0;
                    self.title(localized(title));
                    for row in rows {
                        self.note(&format!(
                            "{}: {}",
                            localized(&row.label),
                            localized(&row.value)
                        ));
                    }
                }
                Widget::Progress { label, percent } => {
                    self.note(&format!("{} · {}%", localized(label), percent));
                    self.bar(f64::from(*percent) / 100.0);
                }
                Widget::Chart { title, bars } => {
                    self.title(localized(title));
                    let max = bars.iter().map(|bar| bar.value).max().unwrap_or(0).max(1);
                    for bar in bars {
                        self.note(&format!("{} · {}", localized(&bar.label), bar.value));
                        self.bar(f64::from(bar.value) / f64::from(max));
                    }
                }
            }
        }
    }
}
