//! Work sets never issue a Git or file write on selection or review.
use super::{ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, apply_ops, desk, workflows::Body};
use crate::{
    common::{PanelTarget, UiContext, json as j, tr},
    shell::{PaseoShell, ui::Ui},
};
use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};
use std::{collections::BTreeSet, fmt::Write};

fn label(key: &str) -> String {
    tr(&format!("changes.{key}"))
}
fn when(value: &Value) -> String {
    value
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| label("recording"))
}
fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control()
            || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{200b}'..='\u{200f}'|'\u{feff}')
        {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}
fn summary(set: &Value) -> String {
    format!(
        "{} · {} · {}",
        label(j::text(set, "kind")),
        when(&set["start"]),
        if set["end"].is_null() {
            label("recording")
        } else {
            format!("{} {}", set["count"], label("files"))
        }
    )
}
fn numbers(indices: impl Iterator<Item = usize>) -> String {
    indices
        .map(|i| format!("#{}", i + 1))
        .collect::<Vec<_>>()
        .join(", ")
}
fn pages(block: &Value) -> Vec<String> {
    let mut text = String::new();
    for (key, sign) in [("context", ' '), ("old", '-'), ("new", '+')] {
        for row in j::text(block, key).split_inclusive('\n') {
            let _ = writeln!(
                text,
                "{sign} {}{}",
                clean(row.strip_suffix('\n').unwrap_or(row)),
                if row.ends_with('\n') {
                    "".into()
                } else {
                    format!("  [{}]", label("noNewline"))
                }
            );
        }
    }
    if text.is_empty() {
        return vec![label("emptyFile")];
    }
    let mut pages = Vec::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let limit = rest.floor_char_boundary(2048.min(rest.len()));
        let end = rest[..limit]
            .match_indices('\n')
            .take(32)
            .last()
            .map_or(limit, |(i, _)| i + 1);
        pages.push(rest[..end].to_owned());
        rest = &rest[end..];
    }
    pages
}

pub(super) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let Some((host, _)) = super::inbox::session_owner(&ui.state, &target) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let mut sheet = Changes {
        host: host.display_label(),
        target,
        data: Value::Null,
        page: Page::List,
        pending: false,
        error: None,
        note: None,
        files: Field::new("", &label("files")).multiline(),
        patch: Field::new("", &label("patch")).multiline(),
        message: Field::new("", &label("message")),
        selected: BTreeSet::new(),
        block: 0,
        preview: Vec::new(),
        part: 0,
        confirmed: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.send(&mut ops, "list", json!({}));
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    List,
    Start,
    Patch,
    Set,
    File(usize),
    History,
    Replay,
}
struct Changes {
    host: String,
    target: PanelTarget,
    data: Value,
    page: Page,
    pending: bool,
    error: Option<String>,
    note: Option<String>,
    files: Field,
    patch: Field,
    message: Field,
    selected: BTreeSet<usize>,
    block: usize,
    preview: Vec<String>,
    part: usize,
    confirmed: Option<(String, Value)>,
}
impl Changes {
    fn owns(&self, ops: &SheetOps, data: &Value) -> bool {
        super::inbox::session_owner(&ops.state, &self.target).is_some_and(|(host, agent)| {
            agent["provider"] == data["provider"]
                && host
                    .workspace(&self.target.workspace_id)
                    .is_none_or(|w| w["projectId"] == data["projectId"])
        })
    }
    fn send(&mut self, ops: &mut SheetOps, action: &str, mut input: Value) {
        if action != "list" && !self.owns(ops, &self.data) {
            self.error = Some(tr("work.unavailable"));
            return;
        }
        input["action"] = json!(action);
        input["revision"] = self.data["revision"].clone();
        input["projectId"] = self.data["projectId"].clone();
        input["provider"] = self.data["provider"].clone();
        if input["id"].is_null() {
            input["id"] = self.data["set"]["id"].clone();
        }
        self.pending = desk::request(ops, &self.target, "changes", input, action);
        if !self.pending {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn confirm(&mut self, ops: &SheetOps, action: &str) -> SheetFlow {
        let set = &self.data["set"];
        let mut input = json!({"confirmed":true,"id":set["id"]});
        let mut details = format!(
            "{} · {}\n{}",
            clean(&self.host),
            j::text(&self.data, "provider"),
            clean(&self.target.cwd)
        );
        match self.page {
            Page::Start => {
                let files = self.files.text();
                let paths = files
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>();
                if !(1..=24).contains(&paths.len()) || files.len() > 8192 {
                    self.error = Some(label("filesHint"));
                    return SheetFlow::Stay;
                }
                input["files"] = json!(paths);
                let _ = write!(
                    details,
                    "\n{}",
                    paths
                        .iter()
                        .map(|s| clean(s))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            Page::Patch => {
                let patch = self.patch.text();
                if patch.trim().is_empty() || patch.len() > 128 * 1024 {
                    self.error = Some(label("patchHint"));
                    return SheetFlow::Stay;
                }
                input["patch"] = json!(patch);
            }
            Page::Set => {
                let _ = write!(details, "\n{}", summary(set));
            }
            Page::File(i) => {
                let file = &set["files"][i];
                if self.selected.is_empty() {
                    return SheetFlow::Stay;
                }
                input["path"] = file["path"].clone();
                input["blocks"] = json!(self.selected);
                let _ = write!(
                    details,
                    "\n{}\n{}\n{}",
                    summary(set),
                    clean(j::text(file, "path")),
                    numbers(self.selected.iter().copied())
                );
                if action == "commit" {
                    let message = self.message.text();
                    if message.trim().is_empty() || message.len() > 2048 {
                        self.error = Some(label("message"));
                        return SheetFlow::Stay;
                    }
                    input["message"] = json!(message);
                    let _ = write!(
                        details,
                        "\n{} · {}\n{}",
                        clean(j::text(set, "branch")),
                        j::text(set, "head"),
                        clean(&message)
                    );
                }
            }
            _ => return SheetFlow::Stay,
        }
        let title = label(action);
        let _ = write!(details, "\n\n{}", label(&format!("{action}Hint")));
        self.confirmed = Some((action.into(), input));
        SheetFlow::Push(Box::new(ConfirmSheet::new(
            ops,
            &title,
            &details,
            &title,
            matches!(action, "apply" | "restore" | "commit" | "forget"),
            action,
        )))
    }
    fn show_block(&mut self, index: usize) {
        if let Page::File(i) = self.page
            && let Some(block) = j::array(&self.data["set"]["files"][i], "blocks").get(index)
        {
            self.preview = pages(block);
            self.block = index;
            self.part = 0;
        }
    }
    fn file(&mut self, body: &mut Body, scope: &mut Scope, index: usize) {
        let file = &self.data["set"]["files"][index];
        let blocks = j::array(file, "blocks");
        body.note(&clean(j::text(file, "path")), false);
        if file["conflict"] == true {
            body.note(&label("conflict"), true);
        }
        let Some(block) = blocks.get(self.block) else {
            body.note(&label("unchanged"), false);
            return;
        };
        let review = if block["committed"] == true {
            "committed"
        } else if block["approved"] == true {
            "approved"
        } else if block["rejected"] == true {
            "rejected"
        } else {
            "pending"
        };
        let applied = if block["applied"] == true {
            "applied"
        } else {
            "unapplied"
        };
        body.note(
            &format!(
                "{} {}/{} · −{} +{} · {} · {}",
                label("block"),
                self.block + 1,
                blocks.len(),
                block["line"],
                block["newLine"],
                label(review),
                label(applied)
            ),
            false,
        );
        if self.block > 0 {
            body.action("prev", "chevron-left", &label("previous"));
        }
        if self.block + 1 < blocks.len() {
            body.action("next", "chevron-right", &label("next"));
        }
        if let Some(part) = self.preview.get(self.part) {
            body.note(part, false);
            if self.preview.len() > 1 {
                body.note(&format!("{}/{}", self.part + 1, self.preview.len()), false);
                if self.part > 0 {
                    body.action("up", "chevron-left", &label("previousPage"));
                }
                if self.part + 1 < self.preview.len() {
                    body.action("down", "chevron-right", &label("nextPage"));
                }
            }
        }
        if block["committed"] != true {
            if self.selected.contains(&self.block) {
                body.action("toggle", "check", &label("deselect"));
            } else {
                body.action("toggle", "plus", &label("select"));
            }
        }
        if self.selected.is_empty() {
            return;
        }
        body.divider();
        body.note(
            &format!(
                "{} · {}",
                label("selected"),
                numbers(self.selected.iter().copied())
            ),
            false,
        );
        body.action("clear", "x", &label("clear"));
        let all = |key: &str, status: bool| self.selected.iter().all(|i| blocks[*i][key] == status);
        let approved = all("approved", true);
        if !approved {
            body.action("approve", "check", &label("approve"));
        }
        if !all("rejected", true) {
            body.action("reject", "x", &label("reject"));
        }
        if file["conflict"] == true {
            return;
        }
        if all("applied", true) {
            body.action("restore", "rotate-ccw", &label("restore"));
            if approved {
                body.field(scope, &mut self.message, &label("message"), false);
                body.action("commit", "git-commit-horizontal", &label("commit"));
            }
        } else if all("applied", false) {
            if approved {
                body.action("apply", "check", &label("apply"));
            }
        } else {
            body.note(&label("mixed"), true);
        }
    }
}
impl Sheet for Changes {
    fn title(&self) -> String {
        match self.page {
            Page::List => tr("desk.changes"),
            Page::Start => label("start"),
            Page::Patch => label("patch"),
            Page::Set => label("set"),
            Page::File(_) => label("review"),
            Page::History => label("history"),
            Page::Replay => label("replay"),
        }
    }
    fn can_go_back(&self) -> bool {
        !self.pending && self.page != Page::List
    }
    fn max_width(&self) -> f64 {
        660.0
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
            cx,
            ui,
            x,
            y,
            w,
            interactive: interactive && !self.pending,
        };
        if let Some(error) = &self.error {
            body.note(error, true);
            body.action("list", "refresh-cw", &label("refresh"));
        }
        if let Some(note) = &self.note {
            body.note(note, false);
        }
        if self.pending {
            body.note(&tr("teams.pending"), false);
            return body.y - y;
        }
        if self.data.is_null() {
            return body.y - y;
        }
        let set = &self.data["set"];
        match self.page {
            Page::List => {
                body.note(
                    &format!(
                        "{} · {}\n{}",
                        clean(&self.host),
                        j::text(&self.data, "provider"),
                        clean(&self.target.cwd)
                    ),
                    false,
                );
                body.note(&label("intro"), false);
                body.action("new", "plus", &label("start"));
                body.action("patch", "clipboard", &label("patch"));
                body.action("list", "refresh-cw", &label("refresh"));
                body.divider();
                for (i, row) in j::array(&self.data, "sets").iter().enumerate() {
                    body.action(&format!("set:{i}"), "chevron-right", &summary(row));
                }
                body.action("missions", "layers", &tr("desk.missions"));
                body.action("verification", "check", &tr("desk.verification"));
            }
            Page::Start => {
                body.field(scope, &mut self.files, &label("filesHint"), true);
                body.action("start", "plus", &label("start"));
            }
            Page::Patch => {
                body.field(scope, &mut self.patch, &label("patchHint"), true);
                body.action("preview", "chevron-right", &label("preview"));
            }
            Page::Set => {
                body.note(
                    &format!(
                        "{}\n{} · {}\n{} · {}",
                        summary(set),
                        clean(j::text(set, "agent")),
                        when(&set["end"]),
                        clean(j::text(set, "branch")),
                        j::text(set, "head")
                    ),
                    false,
                );
                if set["omitted"].as_u64().is_some_and(|v| v > 0) {
                    body.note(&format!("{}: {}", label("omitted"), set["omitted"]), true);
                }
                if set["end"].is_null() {
                    if set["kind"] == "manual" {
                        body.action("finish", "check", &label("finish"));
                    }
                    body.note(&label("captureHint"), false);
                } else {
                    body.note(&label("reviewHint"), false);
                }
                for (i, file) in j::array(set, "files").iter().enumerate() {
                    let mut states = Vec::new();
                    for key in ["staged", "unstaged", "created", "deleted", "conflict"] {
                        if file[key] == true {
                            states.push(label(key));
                        }
                    }
                    let path = clean(j::text(file, "path"));
                    if file["changed"] == true {
                        body.action(&format!("file:{i}"), "chevron-right", &path);
                    } else {
                        body.note(&path, false);
                    }
                    if !states.is_empty() {
                        body.note(&states.join(" · "), file["conflict"] == true);
                    }
                }
                body.divider();
                if set["kind"] != "proposal" {
                    body.action("replay", "history", &label("replay"));
                }
                body.action("history", "history", &label("history"));
                body.action("forget", "trash-2", &label("forget"));
            }
            Page::File(i) => self.file(&mut body, scope, i),
            Page::History | Page::Replay => {
                let replay = self.page == Page::Replay;
                if replay {
                    body.note(&label("replayHint"), false);
                }
                let rows = j::array(set, if replay { "replay" } else { "history" });
                if rows.is_empty() {
                    body.note(&label("noEvents"), false);
                }
                for row in rows {
                    let blocks = numbers(
                        j::array(row, "blocks")
                            .iter()
                            .filter_map(|v| v.as_u64().map(|n| n as usize)),
                    );
                    let mut detail = if let Some(cmd) = row["command"].as_str() {
                        clean(cmd)
                    } else {
                        format!("{} {blocks}", clean(j::text(row, "path")))
                    };
                    if let Some(sha) = row["sha"].as_str() {
                        let _ = write!(detail, "\n{sha}");
                    }
                    if let Some(code) = row["exit"].as_i64() {
                        let _ = write!(detail, " · {} {code}", label("exit"));
                    }
                    body.note(
                        &format!(
                            "{} · {}\n{detail}",
                            when(&row["at"]),
                            label(j::text(row, "action"))
                        ),
                        false,
                    );
                }
            }
        }
        body.y - y
    }
    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        self.note = None;
        self.error = None;
        match id {
            "sheet:back" => {
                self.selected.clear();
                self.preview.clear();
                if matches!(self.page, Page::File(_)) {
                    self.message = Field::new("", &label("message"));
                }
                self.page = match self.page {
                    Page::File(_) | Page::History | Page::Replay => Page::Set,
                    _ => Page::List,
                };
            }
            "list" | "replay" => self.send(ops, id, json!({})),
            "new" => {
                self.page = Page::Start;
                self.files.focus(cx);
            }
            "patch" => {
                self.page = Page::Patch;
                self.patch.focus(cx);
            }
            "history" => self.page = Page::History,
            "next" => self.show_block(self.block + 1),
            "prev" if self.block > 0 => self.show_block(self.block - 1),
            "up" if self.part > 0 => self.part -= 1,
            "down" if self.part + 1 < self.preview.len() => self.part += 1,
            "toggle" => {
                if !self.selected.remove(&self.block) {
                    self.selected.insert(self.block);
                }
            }
            "clear" => self.selected.clear(),
            "start" | "preview" | "finish" | "forget" | "approve" | "reject" | "apply"
            | "restore" | "commit" => return self.confirm(ops, id),
            "missions" | "verification" => {
                desk::launch(
                    ops,
                    self.target.clone(),
                    if id == "missions" {
                        "missions"
                    } else {
                        "verification"
                    },
                );
                return SheetFlow::Close;
            }
            _ => {
                if let Some(i) = id
                    .strip_prefix("set:")
                    .and_then(|s| s.parse::<usize>().ok())
                    && let Some(set) = j::array(&self.data, "sets").get(i)
                {
                    self.send(ops, "show", json!({"id":set["id"]}));
                } else if let Some(i) = id
                    .strip_prefix("file:")
                    .and_then(|s| s.parse::<usize>().ok())
                    && let Some(file) = j::array(&self.data["set"], "files").get(i)
                {
                    self.send(ops, "show", json!({"path":file["path"]}));
                }
            }
        }
        SheetFlow::Stay
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if !self.pending && self.confirmed.is_none() {
            match self.page {
                Page::Start => {
                    self.files.handle_event(cx, event, scope);
                }
                Page::Patch => {
                    self.patch.handle_event(cx, event, scope);
                }
                Page::File(_) if !self.selected.is_empty() => {
                    self.message.handle_event(cx, event, scope);
                }
                _ => {}
            }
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
        if let Some((action, input)) = self.confirmed.take()
            && action == tag
            && value.as_bool() == Some(true)
            && !self.pending
        {
            self.send(ops, tag, input);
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
        match desk::result(ops, &self.target, result) {
            Err(e) => self.error = Some(clean(&e)),
            Ok(data)
                if !self.owns(ops, data)
                    || (tag != "list" && data["projectId"] != self.data["projectId"]) =>
            {
                self.error = Some(tr("work.unavailable"))
            }
            Ok(data) => {
                self.data = data.clone();
                let set = &self.data["set"];
                if tag != "approve" && tag != "reject" {
                    self.selected.clear();
                }
                if tag == "commit" {
                    self.message = Field::new("", &label("message"));
                }
                if tag == "preview" {
                    self.patch = Field::new("", &label("patch")).multiline();
                }
                if tag == "start" {
                    self.files = Field::new("", &label("files")).multiline();
                }
                if !matches!(tag, "list" | "show" | "replay") {
                    self.note = Some(label(&format!("{tag}Done")));
                }
                self.page = if set.is_null() {
                    Page::List
                } else if tag == "replay" {
                    Page::Replay
                } else if let Some(i) = j::array(set, "files")
                    .iter()
                    .position(|f| f["blocks"].is_array())
                {
                    Page::File(i)
                } else {
                    Page::Set
                };
                if matches!(self.page, Page::File(_)) {
                    self.show_block(if tag == "show" { 0 } else { self.block });
                }
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diff_pages_preserve_multibyte_content_and_escape_direction_controls() {
        let content = format!("{}\u{202e}\t\n", "가".repeat(2100));
        let pieces = pages(&json!({"old":"old\n","new":content}));
        assert!(pieces.iter().all(|part| part.len() <= 2048));
        assert_eq!(
            pieces.concat(),
            format!("- old\n+ {}\\u{{202e}}\\t\n", "가".repeat(2100))
        );
    }
}
