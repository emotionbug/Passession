//! Host-owned memories. A suggestion opens a private draft, never a saved pin.
use super::{
    ConfirmSheet, Field, FieldEvent, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk,
    hint, separator,
};
use crate::common::{PanelTarget, TabPlacement, UiContext, json as j, paint::rect, tr, tr_args};
use crate::shell::{PsessShell, commands, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE_SIZE: usize = 8;
const SCOPES: [&str; 3] = ["session", "project", "host"];
const MODES: [&str; 2] = ["relevant", "pinned"];

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = desk::binding::Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some((host, _)) = super::inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Memory {
        host: host.display_label(),
        owner,
        target,
        pending: None,
        confirmation: None,
        error: None,
        project: None,
        entries: Vec::new(),
        results: Vec::new(),
        offset: 0,
        search: Field::new("", &tr("memory.search")),
        page: Page::Library,
        suggestions: Vec::new(),
        draft: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.request(&mut ops, "list", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Library,
    Suggestions,
    Editor,
}

struct Draft {
    entry: Option<usize>,
    note: Field,
    reason: Field,
    scope: &'static str,
    mode: &'static str,
}

struct Memory {
    host: String,
    owner: desk::binding::Session,
    target: PanelTarget,
    pending: Option<&'static str>,
    confirmation: Option<Value>,
    error: Option<String>,
    project: Option<String>,
    entries: Vec<Value>,
    results: Vec<usize>,
    offset: usize,
    search: Field,
    page: Page,
    suggestions: Vec<Value>,
    draft: Option<Draft>,
}

fn label(key: &str) -> String {
    tr(&format!("memory.{key}"))
}

fn snippet(text: &str) -> String {
    let mut chars = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c });
    let mut out: String = chars.by_ref().take(116).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn matches(entry: &Value, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let note = j::text(entry, "note").to_lowercase();
    let reason = j::text(entry, "reason").to_lowercase();
    query
        .split_whitespace()
        .all(|term| note.contains(term) || reason.contains(term))
}

impl Memory {
    fn request(&mut self, ops: &mut SheetOps, action: &'static str, mut input: Value) {
        input["action"] = json!(action);
        if self.owner.live(&ops.state, &self.target).is_some()
            && desk::request(ops, &self.target, "memory", input, action)
        {
            self.pending = Some(action);
            self.error = None;
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn filter(&mut self, text: &str) {
        let query = text.trim().to_lowercase();
        self.offset = 0;
        self.results.clear();
        self.results.extend(
            self.entries
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| matches(entry, &query).then_some(i)),
        );
    }

    fn edit(&mut self, entry: Option<usize>, suggestion: Option<usize>) {
        let saved = entry.map(|i| &self.entries[i]);
        let initial = saved.or_else(|| suggestion.map(|i| &self.suggestions[i]));
        let mut note = Field::new(
            initial.map_or("", |row| j::text(row, "note")),
            &tr("memory.note"),
        )
        .multiline();
        if initial.is_none() {
            note = note.autofocus();
        }
        self.draft = Some(Draft {
            entry,
            note,
            reason: Field::new(
                saved.map_or("", |row| j::text(row, "reason")),
                &tr("memory.reason"),
            )
            .multiline(),
            scope: SCOPES
                .into_iter()
                .find(|s| saved.is_some_and(|row| row["scope"] == *s))
                .unwrap_or("session"),
            mode: if saved.is_some_and(|row| row["mode"] == "pinned") {
                "pinned"
            } else {
                "relevant"
            },
        });
        self.page = Page::Editor;
    }

    fn confirmation(&mut self, ops: &SheetOps, forget: bool) -> SheetFlow {
        let Some(draft) = &self.draft else {
            return SheetFlow::Stay;
        };
        let (note, reason) = if forget {
            let Some(index) = draft.entry else {
                return SheetFlow::Stay;
            };
            (
                j::text(&self.entries[index], "note").to_owned(),
                String::new(),
            )
        } else {
            let note = draft.note.text();
            let reason = draft.reason.text();
            if note.trim().is_empty() || note.len() > 1024 || reason.len() > 512 {
                self.error = Some(tr("memory.length"));
                return SheetFlow::Stay;
            }
            (note, reason)
        };
        let tag = if forget { "forget" } else { "save" };
        let title = label(tag);
        let warning = if forget {
            tr("memory.forgetHint")
        } else {
            tr("memory.approveHint")
        };
        let body = format!(
            "{} · {}\n{}\n{}\n\n{note}\n{reason}\n\n{warning}",
            self.host,
            label(draft.scope),
            self.target.cwd,
            label(draft.mode)
        );
        // Freeze exactly what was presented, including the revision. A late IME
        // composition under the confirmation must not alter the approved text.
        let mut input = json!({"scope":draft.scope, "project":self.project});
        if let Some(i) = draft.entry {
            input["id"] = self.entries[i]["id"].clone();
            input["revision"] = self.entries[i]["revision"].clone();
        }
        if !forget {
            input["approve"] = Value::Bool(true);
            input["note"] = Value::String(note);
            input["reason"] = Value::String(reason);
            input["mode"] = json!(draft.mode);
        }
        self.confirmation = Some(input);
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops, &title, &body, &title, forget, tag,
        )))
    }
}

impl Sheet for Memory {
    fn title(&self) -> String {
        match self.page {
            Page::Library => tr("desk.memory"),
            Page::Suggestions => tr("memory.suggestions"),
            Page::Editor => tr("memory.review"),
        }
    }

    fn can_go_back(&self) -> bool {
        self.page != Page::Library && self.pending.is_none()
    }

    fn max_width(&self) -> f64 {
        560.0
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
        macro_rules! action {
            ($id:expr, $label:expr, $icon:expr) => {{
                top += action_label(
                    ui,
                    cx,
                    rect(x, top, w, 0.0),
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
            ($text:expr) => {
                top += hint(ui, cx, x, top, w, $text, false)
            };
        }
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        if self.pending.is_some() {
            info!(&tr("memory.pending"));
            return top - y;
        }
        if self.project.is_none() {
            action!("list", &tr("memory.refresh"), "refresh-cw");
            return top - y;
        }
        match self.page {
            Page::Library => {
                info!(&format!("{} · {}", self.host, self.target.cwd));
                info!(&tr("memory.intro"));
                action!("new", &tr("memory.new"), "plus");
                action!("suggest", &tr("memory.suggest"), "message-square");
                top += separator(ui, cx, x, top, w);
                self.search.draw(cx, scope, rect(x, top, w, 44.0));
                top += 50.0;
                if self.results.is_empty() {
                    info!(&tr(if self.entries.is_empty() {
                        "memory.empty"
                    } else {
                        "memory.noMatch"
                    }));
                }
                if self.offset > 0 {
                    action!("prev", &tr("memory.previous"), "chevron-left");
                }
                for i in self.results.iter().skip(self.offset).take(PAGE_SIZE) {
                    let row = &self.entries[*i];
                    let summary = format!(
                        "{} · {}\n{}",
                        label(j::text(row, "scope")),
                        label(j::text(row, "mode")),
                        snippet(j::text(row, "note"))
                    );
                    action!(&format!("entry:{i}"), &summary, "chevron-right");
                    let reason = j::text(row, "reason");
                    if !reason.is_empty() {
                        info!(&snippet(reason));
                    }
                }
                if self.offset + PAGE_SIZE < self.results.len() {
                    action!("next", &tr("memory.next"), "chevron-right");
                }
                action!("list", &tr("memory.refresh"), "refresh-cw");
            }
            Page::Suggestions => {
                info!(&tr("memory.suggestHint"));
                if self.suggestions.is_empty() {
                    info!(&tr("memory.noSuggestions"));
                }
                for (i, row) in self.suggestions.iter().enumerate() {
                    let author = if row["assistant"] == true {
                        tr("memory.assistant")
                    } else {
                        tr("memory.user")
                    };
                    let summary = format!("{author} · {}", snippet(j::text(row, "note")));
                    action!(&format!("suggestion:{i}"), &summary, "chevron-right");
                }
                action!("new", &tr("memory.new"), "plus");
            }
            Page::Editor => {
                let draft = self.draft.as_mut().unwrap();
                info!(&tr("memory.private"));
                info!(&tr("memory.note"));
                draft.note.draw(cx, scope, rect(x, top, w, 112.0));
                top += 118.0;
                info!(&tr("memory.reason"));
                draft.reason.draw(cx, scope, rect(x, top, w, 86.0));
                top += 92.0;
                if let Some(index) = draft.entry {
                    let row = &self.entries[index];
                    info!(&tr_args(
                        "memory.savedAt",
                        &[
                            ("scope", &label(draft.scope)),
                            ("date", j::text(row, "updated"))
                        ]
                    ));
                } else {
                    info!(&tr("memory.scope"));
                    for value in SCOPES {
                        action!(
                            value,
                            &label(value),
                            if draft.scope == value {
                                "check"
                            } else {
                                "chevron-right"
                            }
                        );
                    }
                }
                info!(&tr("memory.usage"));
                for value in MODES {
                    action!(
                        value,
                        &label(value),
                        if draft.mode == value {
                            "check"
                        } else {
                            "chevron-right"
                        }
                    );
                }
                info!(&tr("memory.usageHint"));
                action!("save", &tr("memory.save"), "check");
                if draft.entry.is_some() {
                    action!("source", &tr("memory.source"), "chevron-right");
                    action!("forget", &tr("memory.forget"), "trash-2");
                }
            }
        }
        top - y
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        self.error = None;
        match id {
            "sheet:back" => {
                self.page = Page::Library;
                self.draft = None;
            }
            "list" => self.request(ops, "list", json!({})),
            "suggest" => self.request(ops, "suggest", json!({})),
            "new" => self.edit(None, None),
            "prev" => self.offset = self.offset.saturating_sub(PAGE_SIZE),
            "next" if self.offset + PAGE_SIZE < self.results.len() => self.offset += PAGE_SIZE,
            "save" | "forget" => return self.confirmation(ops, id == "forget"),
            "source" => {
                let Some(index) = self.draft.as_ref().and_then(|draft| draft.entry) else {
                    return SheetFlow::Stay;
                };
                let entry = &self.entries[index];
                let server = self.target.server_id.clone();
                let source = j::text(entry, "source").to_owned();
                let Some((host, _)) = self.owner.live(&ops.state, &self.target) else {
                    self.error = Some(tr("work.unavailable"));
                    return SheetFlow::Stay;
                };
                let allowed =
                    super::inbox::session(&ops.state, &server, &source).is_some_and(|target| {
                        entry["scope"] == "host"
                            || desk::project(host, &target) == Some(self.owner.project.as_str())
                    });
                if !allowed {
                    self.error = Some(tr("work.unavailable"));
                    return SheetFlow::Stay;
                }
                ops.run(move |shell, cx, ui| {
                    if shell.data.page.is_some() {
                        commands::close_page(shell, cx);
                    }
                    commands::open_agent(shell, ui, &server, &source, None, TabPlacement::Main);
                });
                return SheetFlow::Close;
            }
            _ => {
                if let Some(i) = id
                    .strip_prefix("entry:")
                    .and_then(|s| s.parse::<usize>().ok())
                    && self.results.contains(&i)
                {
                    self.edit(Some(i), None);
                } else if let Some(i) = id
                    .strip_prefix("suggestion:")
                    .and_then(|s| s.parse::<usize>().ok())
                    && i < self.suggestions.len()
                {
                    self.edit(None, Some(i));
                } else if let Some(draft) = &mut self.draft {
                    if let Some(mode) = MODES.into_iter().find(|mode| *mode == id) {
                        draft.mode = mode;
                    }
                    if draft.entry.is_none()
                        && let Some(scope) = SCOPES.into_iter().find(|s| *s == id)
                    {
                        draft.scope = scope;
                    }
                }
            }
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        match self.page {
            Page::Library => {
                if let Some(FieldEvent::Changed(query) | FieldEvent::Returned(query)) =
                    self.search.handle_event(cx, event, scope)
                {
                    self.filter(&query);
                }
            }
            Page::Editor => {
                let draft = self.draft.as_mut().unwrap();
                draft.note.handle_event(cx, event, scope);
                draft.reason.handle_event(cx, event, scope);
            }
            _ => {}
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
        let Some(input) = self.confirmation.take() else {
            return SheetFlow::Stay;
        };
        if self.pending.is_some() || value != &Value::Bool(true) {
            return SheetFlow::Stay;
        }
        match tag {
            "save" => self.request(ops, "save", input),
            "forget" => self.request(ops, "forget", input),
            _ => {}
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
        if self.pending != Some(tag) {
            return SheetFlow::Stay;
        }
        self.pending = None;
        if self.owner.live(&ops.state, &self.target).is_none() {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(error),
            Ok(body) if tag == "suggest" => {
                self.suggestions = j::array(body, "suggestions").to_vec();
                self.page = Page::Suggestions;
            }
            Ok(body) if body["project"] != self.owner.project => {
                self.error = Some(tr("work.unavailable"));
            }
            Ok(body) => {
                self.entries = j::array(body, "entries").to_vec();
                self.project = Some(j::text(body, "project").to_owned());
                self.page = Page::Library;
                self.draft = None;
                self.suggestions.clear();
                if tag != "list" {
                    self.search.set_text(cx, "");
                    ops.toast(
                        tr(if tag == "save" {
                            "memory.saved"
                        } else {
                            "memory.forgotten"
                        }),
                        false,
                    );
                }
                self.filter(&self.search.text());
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_search_combines_decision_and_reason_without_matching_private_ids() {
        let row = json!({"note":"Build on ARM64", "reason":"배터리 수명", "source":"private-id"});
        assert!(matches(&row, "배터리 arm64"));
        assert!(!matches(&row, "arm64 private-id"));
        assert!(!matches(&row, "수명 arm32"));
    }
}
