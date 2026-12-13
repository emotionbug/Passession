//! Host-authored OMP skills. Preview the exact SKILL.md and destination before
//! any mutation; never execute the source or ask the local device for host paths.
use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk, hint,
    inbox::session_owner, separator,
};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr, tr_args};
use crate::shell::{PsessShell, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE_SIZE: usize = 16;
const MAX_BYTES: usize = 64 * 1024;

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some(owner) = desk::binding::Session::new(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some((host, _)) = session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Library {
        host: host.display_label(),
        owner,
        target,
        global: false,
        page: Page::Catalog,
        catalog: Value::Null,
        selected: Value::Null,
        search: Field::new("", &tr("common.placeholders.search")),
        matches: Vec::new(),
        offset: 0,
        path: Field::new("", ""),
        editor: Field::new("", "").multiline(),
        pending: None,
        proposal: None,
        error: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.load(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Catalog,
    Detail,
    Import,
    New,
    Edit,
}

struct Library {
    target: PanelTarget,
    owner: desk::binding::Session,
    host: String,
    global: bool,
    page: Page,
    catalog: Value,
    selected: Value,
    search: Field,
    matches: Vec<usize>,
    offset: usize,
    path: Field,
    editor: Field,
    pending: Option<&'static str>,
    proposal: Option<Value>,
    error: Option<String>,
}

fn label(skill: &Value) -> String {
    let status = tr(if skill["enabled"] == false {
        "skillLibrary.disabled"
    } else if skill["manual"] == true {
        "skillLibrary.manual"
    } else {
        "skillLibrary.enabled"
    });
    let name = j::text(skill, "name");
    let source = j::text(skill, "source");
    format!("{name} · {source} · {status}")
}

fn matches(skills: &[Value], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    skills
        .iter()
        .enumerate()
        .filter_map(|(index, skill)| {
            (query.is_empty()
                || ["name", "dir", "description", "source"]
                    .iter()
                    .any(|key| j::text(skill, key).to_lowercase().contains(&query)))
            .then_some(index)
        })
        .collect()
}

impl Library {
    fn scope(&self) -> String {
        tr(if self.global {
            "skillLibrary.global"
        } else {
            "skillLibrary.project"
        })
    }

    fn submit(&mut self, ops: &mut SheetOps, mut input: Value, tag: &'static str) {
        input["scope"] = json!(if self.global { "global" } else { "project" });
        if tag != "list" {
            input["root"] = self.catalog["root"].clone();
        }
        if self.owner.live(&ops.state, &self.target).is_some()
            && desk::request(ops, &self.target, "library", input, tag)
        {
            self.pending = Some(tag);
            self.error = None;
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }

    fn load(&mut self, ops: &mut SheetOps) {
        self.page = Page::Catalog;
        self.catalog = Value::Null;
        self.selected = Value::Null;
        self.matches.clear();
        self.submit(ops, json!({"action":"list"}), "list");
    }

    fn filter(&mut self) {
        self.offset = 0;
        self.matches = matches(j::array(&self.catalog, "skills"), &self.search.text());
    }

    fn inspect(&mut self, ops: &mut SheetOps, index: usize) {
        let Some(skill) = j::array(&self.catalog, "skills").get(index) else {
            return;
        };
        self.submit(
            ops,
            json!({"action":"inspect", "dir":skill["dir"], "source":skill["source"]}),
            "inspect",
        );
    }

    fn detail(&mut self, cx: &mut Cx) {
        self.page = Page::Detail;
        self.editor = Field::new(j::text(&self.selected, "content"), "").multiline();
        self.editor.set_read_only(cx, true);
    }

    fn review(&mut self, ops: &mut SheetOps) {
        let content = self.editor.text();
        if content.trim().is_empty() || content.len() > MAX_BYTES {
            self.error = Some(tr("skillLibrary.invalid"));
            return;
        }
        let mut input = json!({"action":"preview"});
        input["content"] = Value::String(content);
        if self.page == Page::Edit {
            input["dir"] = self.selected["dir"].clone();
        }
        self.submit(ops, input, "preview");
    }

    fn confirm(&mut self, ops: &SheetOps, action: &str, preview: Option<&Value>) -> SheetFlow {
        let skill = preview.unwrap_or(&self.selected);
        let title = tr(match action {
            "install" => "skillLibrary.install",
            "save" => "common.actions.save",
            "disable" => "skillLibrary.disable",
            "enable" => "skillLibrary.enable",
            "uninstall" => "skillLibrary.uninstall",
            _ => return SheetFlow::Stay,
        });
        let warning = tr(match action {
            "uninstall" => "skillLibrary.deleteWarning",
            "disable" => "skillLibrary.disableWarning",
            _ => "skillLibrary.trust",
        });
        let message = format!(
            "{} · {}\n{}\n{}\n\n{warning}",
            self.host,
            self.scope(),
            label(skill),
            j::text(skill, "path")
        );
        let mut change = json!({"action":action, "dir":skill["dir"], "source":skill["source"], "confirmed":true});
        if action != "install" {
            change["revision"] = self.selected["revision"].clone();
        }
        if preview.is_some() {
            change["content"] = Value::String(self.editor.text());
        }
        self.proposal = Some(change);
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &title,
            &message,
            &title,
            action == "uninstall",
            "apply",
        )))
    }
}

impl Sheet for Library {
    fn title(&self) -> String {
        tr(match self.page {
            Page::Catalog => "desk.library",
            Page::Detail => "skillLibrary.details",
            Page::Import => "skillLibrary.import",
            Page::New => "skillLibrary.install",
            Page::Edit => "skillLibrary.edit",
        })
    }

    fn can_go_back(&self) -> bool {
        self.page != Page::Catalog && self.pending.is_none()
    }

    fn max_width(&self) -> f64 {
        640.0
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
        macro_rules! info {
            ($text:expr) => {
                top += hint(ui, cx, x, top, w, $text, false)
            };
        }
        macro_rules! action {
            ($id:expr, $text:expr, $icon:expr) => {{
                top += action_label(
                    ui,
                    cx,
                    rect(x, top, w, 0.0),
                    interactive.then_some($id),
                    $text,
                    Some($icon),
                    false,
                    None,
                )
                .size
                .y;
            }};
        }
        info!(&format!("{} · {}", self.host, self.scope()));
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        if let Some(tag) = self.pending {
            info!(&tr(if tag == "change" {
                "skillLibrary.saving"
            } else {
                "common.loading"
            }));
            return top - y;
        }
        let manage = self.catalog["canManage"] == true;
        let field_height = if ui.compact { 48.0 } else { 44.0 };
        let editor_height = if ui.compact { 186.0 } else { 288.0 };
        match self.page {
            Page::Catalog => {
                if self.global || self.catalog["canGlobal"] != false {
                    let switch = tr(if self.global {
                        "skillLibrary.showProject"
                    } else {
                        "skillLibrary.showGlobal"
                    });
                    action!("scope", &switch, "chevron-right");
                }
                action!("reload", &tr("common.actions.reload"), "refresh-cw");
                if self.catalog.is_null() {
                    return top - y;
                }
                info!(j::text(&self.catalog, "root"));
                if manage {
                    action!("new", &tr("skillLibrary.new"), "plus");
                    action!("import", &tr("skillLibrary.import"), "file-text");
                } else {
                    info!(&tr("skillLibrary.readOnly"));
                }
                info!(&tr("skillLibrary.discovery"));
                if self.catalog["limited"] == true
                    || self.catalog["skipped"].as_u64().unwrap_or(0) > 0
                {
                    info!(&tr("skillLibrary.skipped"));
                }
                top += separator(ui, cx, x, top, w);
                let skills = j::array(&self.catalog, "skills");
                if skills.is_empty() {
                    info!(&tr("skillLibrary.empty"));
                    return top - y;
                }
                self.search.draw(cx, scope, rect(x, top, w, field_height));
                top += field_height + 6.0;
                if self.matches.is_empty() {
                    info!(&tr("common.empty.noResults"));
                }
                if self.offset > 0 {
                    action!("previous", &tr("skillLibrary.previous"), "chevron-left");
                }
                for &index in self.matches.iter().skip(self.offset).take(PAGE_SIZE) {
                    let skill = &skills[index];
                    let id = format!("inspect:{index}");
                    action!(&id, &label(skill), "file-text");
                    let description = j::text(skill, "description");
                    if !description.is_empty() {
                        info!(description);
                    }
                }
                if self.offset + PAGE_SIZE < self.matches.len() {
                    action!("next", &tr("skillLibrary.next"), "chevron-right");
                }
            }
            Page::Import => {
                info!(&tr("skillLibrary.relative"));
                info!(&self.target.cwd);
                self.path.draw(cx, scope, rect(x, top, w, field_height));
                top += field_height + 6.0;
                action!("read", &tr("skillLibrary.read"), "file-text");
            }
            Page::Detail => {
                info!(&label(&self.selected));
                info!(j::text(&self.selected, "path"));
                self.editor.draw(cx, scope, rect(x, top, w, editor_height));
                top += editor_height + 6.0;
                if self.selected["source"] != "omp" {
                    info!(&tr("skillLibrary.external"));
                    if manage {
                        action!("copy", &tr("skillLibrary.copy"), "copy");
                    }
                } else if manage {
                    action!("edit", &tr("skillLibrary.edit"), "pencil");
                    if self.selected["enabled"] == true {
                        action!("disable", &tr("skillLibrary.disable"), "x");
                    } else {
                        action!("enable", &tr("skillLibrary.enable"), "check");
                    }
                    let danger = ui.p.danger;
                    top += action_label(
                        ui,
                        cx,
                        rect(x, top, w, 0.0),
                        interactive.then_some("uninstall"),
                        &tr("skillLibrary.uninstall"),
                        Some("trash-2"),
                        false,
                        Some(danger),
                    )
                    .size
                    .y;
                }
            }
            Page::Edit | Page::New => {
                let path = if self.page == Page::Edit {
                    &self.selected["path"]
                } else {
                    &self.catalog["root"]
                };
                info!(path.as_str().unwrap_or_default());
                info!(&tr("skillLibrary.format"));
                self.editor.draw(cx, scope, rect(x, top, w, editor_height));
                top += editor_height + 6.0;
                action!("review", &tr("skillLibrary.review"), "check");
            }
        }
        top - y
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        self.error = None;
        if id == "sheet:back" {
            if self.page == Page::Edit {
                self.detail(cx);
            } else {
                self.page = Page::Catalog;
            }
            return SheetFlow::Stay;
        }
        match (self.page, id) {
            (Page::Catalog, "scope") => {
                self.global = !self.global;
                self.search.set_text(cx, "");
                self.load(ops);
            }
            (Page::Catalog, "reload") => self.load(ops),
            (Page::Catalog, "next") if self.offset + PAGE_SIZE < self.matches.len() => {
                self.offset += PAGE_SIZE
            }
            (Page::Catalog, "previous") => self.offset = self.offset.saturating_sub(PAGE_SIZE),
            (Page::Catalog, "new") => {
                self.editor = Field::new("", &tr("skillLibrary.sample"))
                    .multiline()
                    .autofocus();
                self.page = Page::New;
            }
            (Page::Catalog, "import") => {
                self.page = Page::Import;
                self.path = Field::new("", &tr("skillLibrary.path")).autofocus();
            }
            (Page::Catalog, _) => {
                if let Some(index) = id.strip_prefix("inspect:").and_then(|s| s.parse().ok()) {
                    self.inspect(ops, index);
                }
            }
            (Page::Import, "read") => {
                let path = self.path.text();
                if path.trim().is_empty() || path.len() > 1024 {
                    self.error = Some(tr("skillLibrary.relative"));
                } else {
                    self.submit(
                        ops,
                        json!({"action":"import", "path":path.trim()}),
                        "import",
                    );
                }
            }
            (Page::Detail, "edit" | "copy") => {
                self.page = if id == "edit" { Page::Edit } else { Page::New };
                self.editor.set_read_only(cx, false);
                self.editor.focus(cx);
            }
            (Page::Detail, "enable" | "disable" | "uninstall") => {
                return self.confirm(ops, id, None);
            }
            (Page::New | Page::Edit, "review") => self.review(ops),
            _ => {}
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.pending.is_some() {
            return SheetFlow::Stay;
        }
        match self.page {
            Page::Catalog => {
                if self.search.handle_event(cx, event, scope).is_some() {
                    self.filter();
                }
            }
            Page::Import => {
                self.path.handle_event(cx, event, scope);
            }
            _ => {
                self.editor.handle_event(cx, event, scope);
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
        if self.pending != Some(tag) {
            return SheetFlow::Stay;
        }
        self.pending = None;
        if self.owner.live(&ops.state, &self.target).is_none() {
            self.error = Some(tr("work.unavailable"));
            return SheetFlow::Stay;
        }
        let data = match desk::result(ops, &self.target, result) {
            Ok(data) => data,
            Err(error) => {
                self.error = Some(error);
                return SheetFlow::Stay;
            }
        };
        match tag {
            "list" => {
                self.catalog = data.clone();
                self.filter();
            }
            "inspect" => {
                self.selected = data.clone();
                self.detail(cx);
            }
            "import" => {
                self.editor = Field::new(j::text(data, "content"), "").multiline();
                self.page = Page::New;
            }
            "preview" => {
                let action = if self.page == Page::Edit {
                    "save"
                } else {
                    "install"
                };
                return self.confirm(ops, action, Some(data));
            }
            "change" => {
                ops.toast(
                    tr_args("skillLibrary.applied", &[("scope", &self.scope())]),
                    false,
                );
                self.search.set_text(cx, "");
                self.load(ops);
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
        if tag == "apply"
            && let Some(change) = self.proposal.take()
            && value.as_bool() == Some(true)
            && self.pending.is_none()
        {
            self.submit(ops, change, "change");
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_keeps_original_source_when_skill_names_collide() {
        let skills = [
            json!({"name":"review", "source":"omp", "description":"English"}),
            json!({"name":"review", "source":".codex", "description":"검토 도우미"}),
        ];
        assert_eq!(matches(&skills, "  CODEX "), [1]);
        assert_eq!(matches(&skills, "검토"), [1]);
        assert_eq!(matches(&skills, "review"), [0, 1]);
    }
}
