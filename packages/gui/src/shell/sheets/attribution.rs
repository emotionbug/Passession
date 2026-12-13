//! Review patch evidence without changing the Commit tab's selection or draft.
use super::{Sheet, SheetFlow, SheetOps, apply_ops, desk, hint, inbox, separator};
use crate::common::{PanelTarget, TabPlacement, UiContext, UiEffect, json as j, tr, tr_args};
use crate::shell::{PsessShell, commands, hosts, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};

const PAGE: usize = 10;

pub(crate) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    show(shell, cx, ui, target, Value::Null);
}

pub(crate) fn open_git(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, args: &Value) {
    let server = j::text(args, "serverId");
    let Some(host) = hosts::host(&ui.state, server).filter(|host| host.connected()) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    if !host.supports("agentDesk") {
        ui.toast(tr("desk.update"), true);
        return;
    }
    let target = host
        .agents()
        .filter(|agent| !hosts::is_archived(agent) && agent["internal"] != true)
        .find(|agent| agent["workspaceId"] == args["workspaceId"] && agent["cwd"] == args["cwd"])
        .map(|agent| commands::navigation_agent_target(server, agent, None));
    let Some(target) = target else {
        ui.toast(tr("attribution.noSession"), true);
        return;
    };
    show(shell, cx, ui, target, args["patch"].clone());
}

fn show(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    target: PanelTarget,
    patch: Value,
) {
    let mut sheet = Attribution {
        target,
        patch,
        data: Value::Null,
        filter: Filter::All,
        since: false,
        visible: Vec::new(),
        unmatched_line: false,
        screen: Screen::Files,
        page: 0,
        busy: false,
        error: None,
    };
    let mut ops = SheetOps::new(ui);
    sheet.load(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Files,
    Filters,
    File(usize),
    Range(usize, usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Unknown,
    Shared,
    Overlap,
    Worker(usize),
}

impl Filter {
    fn matches(self, file: &Value) -> bool {
        match self {
            Self::All => true,
            Self::Unknown => file["unknown"] == true,
            Self::Shared => j::array(file, "workers").len() > 1,
            Self::Overlap => file["overlap"] == true,
            Self::Worker(index) => j::array(file, "workers")
                .iter()
                .any(|v| v.as_u64() == Some(index as u64)),
        }
    }

    fn label(self, data: &Value) -> String {
        match self {
            Self::All => tr("attribution.all"),
            Self::Unknown => tr("attribution.unknownFilter"),
            Self::Shared => tr("attribution.shared"),
            Self::Overlap => tr("attribution.overlap"),
            Self::Worker(i) => worker_label(&data["workers"][i]),
        }
    }
}

fn worker_label(worker: &Value) -> String {
    let id = worker["childId"]
        .as_str()
        .unwrap_or(j::text(worker, "agentId"));
    let short = id.chars().take(8).collect::<String>();
    format!(
        "{} · {} · {short}",
        j::text(worker, "title"),
        j::text(worker, "provider")
    )
}

fn worker_summary(data: &Value, row: &Value) -> String {
    let matches = j::array(row, "workers");
    let Some(first) = matches.first().and_then(Value::as_u64) else {
        return tr("attribution.unknown");
    };
    let mut label = worker_label(&data["workers"][first as usize]);
    if matches.len() > 1 {
        label.push_str(&format!(" +{}", matches.len() - 1));
    }
    label
}

fn line_label(range: &Value) -> String {
    let start = j::int(range, "start", 0);
    let end = j::int(range, "end", 0);
    let sign = if range["added"] == true { '+' } else { '−' };
    if start == end {
        format!("{sign}{start}")
    } else {
        format!("{sign}{start}–{end}")
    }
}

fn selected_range(file: &Value, patch: &Value) -> Option<usize> {
    let line = patch["line"].as_u64()?;
    j::array(file, "ranges").iter().position(|range| {
        range["added"] == patch["added"]
            && range["start"].as_u64().is_some_and(|start| start <= line)
            && range["end"].as_u64().is_some_and(|end| end >= line)
    })
}

struct Attribution {
    target: PanelTarget,
    patch: Value,
    data: Value,
    filter: Filter,
    since: bool,
    visible: Vec<usize>,
    unmatched_line: bool,
    screen: Screen,
    page: usize,
    busy: bool,
    error: Option<String>,
}

impl Attribution {
    fn load(&mut self, ops: &mut SheetOps) {
        let mut input = json!({"action":"list"});
        if self.patch.is_object() {
            input["sha"] = self.patch["sha"].clone();
            input["path"] = self.patch["path"].clone();
        }
        self.busy = desk::request(ops, &self.target, "attribution", input, "list");
        self.error = (!self.busy).then(|| tr("work.unavailable"));
    }

    fn refilter(&mut self) {
        self.visible.clear();
        self.visible.extend(
            j::array(&self.data, "files")
                .iter()
                .enumerate()
                .filter(|(_, file)| {
                    (!self.since || file["reviewed"] != true) && self.filter.matches(file)
                })
                .map(|(index, _)| index),
        );
        self.screen = Screen::Files;
        self.page = 0;
    }

    fn update(&mut self, data: &Value) {
        if let Filter::Worker(index) = self.filter {
            // The host assigns compact indices anew on each read.
            let old = &self.data["workers"][index];
            self.filter = j::array(data, "workers")
                .iter()
                .position(|worker| {
                    worker["agentId"] == old["agentId"] && worker["childId"] == old["childId"]
                })
                .map_or(Filter::All, Filter::Worker);
        }
        self.data = data.clone();
        self.refilter();
        if self.patch.is_object()
            && let Some(&i) = self.visible.first()
        {
            let file = &self.data["files"][i];
            let range = selected_range(file, &self.patch);
            self.unmatched_line = self.patch["line"].is_number() && range.is_none();
            self.screen = range.map_or(Screen::File(i), |n| Screen::Range(i, n));
        }
    }

    fn destination(&self, ops: &mut SheetOps, index: usize) -> Option<PanelTarget> {
        let worker = &self.data["workers"][index];
        let server = &self.target.server_id;
        let parent = inbox::session(&ops.state, server, j::text(worker, "agentId"))?;
        if parent.workspace_id != self.target.workspace_id || parent.cwd != self.target.cwd {
            return None;
        }
        if let Some(id) = worker["childId"].as_str() {
            Some(
                PanelTarget::new(
                    "provider_subagent",
                    server,
                    &parent.workspace_id,
                    j::text(worker, "cwd"),
                )
                .with_id(id)
                .with_title(j::text(worker, "title"))
                .with_data(json!({"parentAgentId":parent.id})),
            )
        } else {
            Some(parent)
        }
    }

    fn back(&mut self) {
        self.page = 0;
        self.screen = match self.screen {
            Screen::Range(file, range) => {
                self.page = range / PAGE;
                Screen::File(file)
            }
            Screen::File(index) => {
                self.page = self.visible.iter().position(|&i| i == index).unwrap_or(0) / PAGE;
                Screen::Files
            }
            _ => Screen::Files,
        };
    }
}

impl Sheet for Attribution {
    fn title(&self) -> String {
        tr(if self.screen == Screen::Filters {
            "attribution.filter"
        } else {
            "desk.attribution"
        })
    }

    fn can_go_back(&self) -> bool {
        !self.busy
            && self.error.is_none()
            && match self.screen {
                Screen::Files => false,
                Screen::File(_) => self.patch.is_null(),
                _ => true,
            }
    }

    fn max_width(&self) -> f64 {
        680.0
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
        let mut top = y;
        macro_rules! info {
            ($label:expr) => {
                top += hint(ui, cx, x, top, w, $label, false)
            };
        }
        macro_rules! row {
            ($id:expr, $icon:expr, $label:expr) => {
                top += inbox::action(ui, cx, x, top, w, $id, $icon, $label)
            };
        }
        if self.busy {
            return hint(ui, cx, x, y, w, &tr("attribution.loading"), false);
        }
        if let Some(error) = &self.error {
            top += hint(ui, cx, x, top, w, error, true);
            row!("refresh", "refresh-cw", &tr("attribution.refresh"));
            return top - y;
        }
        let files = j::array(&self.data, "files");
        let workers = j::array(&self.data, "workers");
        let start = self.page * PAGE;
        let count;
        match self.screen {
            Screen::Files => {
                info!(&tr("attribution.explanation"));
                if self.data["partial"] == true {
                    info!(&tr("attribution.partial"));
                }
                row!("refresh", "refresh-cw", &tr("attribution.refresh"));
                row!(
                    "filters",
                    "list-filter",
                    &format!(
                        "{} · {}",
                        tr("attribution.filter"),
                        self.filter.label(&self.data)
                    )
                );
                row!(
                    "since",
                    if self.since { "check" } else { "history" },
                    &tr(if self.since {
                        "attribution.showReviewed"
                    } else {
                        "attribution.since"
                    })
                );
                count = self.visible.len();
                if count == 0 {
                    info!(&tr(if files.is_empty() {
                        "attribution.clean"
                    } else {
                        "attribution.noMatches"
                    }));
                }
                for &i in self.visible.iter().skip(start).take(PAGE) {
                    let file = &files[i];
                    let mut summary = worker_summary(&self.data, file);
                    if file["overlap"] == true {
                        summary.push_str(&format!(" · {}", tr("attribution.overlap")));
                    } else if j::array(file, "workers").len() > 1 {
                        summary.push_str(&format!(" · {}", tr("attribution.shared")));
                    }
                    if file["unknown"] == true && !j::array(file, "workers").is_empty() {
                        summary.push_str(&format!(" · {}", tr("attribution.unknown")));
                    }
                    let label = format!(
                        "{}  +{} −{}\n{summary}",
                        j::text(file, "path"),
                        file["added"],
                        file["removed"]
                    );
                    row!(
                        &format!("file:{i}"),
                        if file["reviewed"] == true {
                            "check"
                        } else {
                            "file-text"
                        },
                        &label
                    );
                }
            }
            Screen::Filters => {
                for (key, filter) in [
                    ("all", Filter::All),
                    ("unknown", Filter::Unknown),
                    ("shared", Filter::Shared),
                    ("overlap", Filter::Overlap),
                ] {
                    row!(
                        key,
                        if self.filter == filter {
                            "check"
                        } else {
                            "list-filter"
                        },
                        &filter.label(&self.data)
                    );
                }
                top += separator(ui, cx, x, top, w);
                count = workers.len();
                for (i, worker) in workers.iter().enumerate().skip(start).take(PAGE) {
                    row!(
                        &format!("worker:{i}"),
                        if self.filter == Filter::Worker(i) {
                            "check"
                        } else {
                            "users"
                        },
                        &worker_label(worker)
                    );
                }
            }
            Screen::File(i) | Screen::Range(i, _) => {
                let file = &files[i];
                if self.patch.is_object() {
                    info!(&format!(
                        "{} · {}",
                        tr("attribution.commit"),
                        j::text(&self.patch, "sha")
                            .chars()
                            .take(12)
                            .collect::<String>()
                    ));
                }
                info!(j::text(file, "path"));
                if self.data["partial"] == true {
                    info!(&tr("attribution.partial"));
                }
                let ranges = j::array(file, "ranges");
                if let Screen::Range(_, n) = self.screen {
                    let range = &ranges[n];
                    let owners = j::array(range, "workers");
                    info!(&line_label(range));
                    if owners.is_empty() {
                        info!(&tr("attribution.unknown"));
                    }
                    let competing = j::array(range, "competing");
                    if owners.len() > 1 || !competing.is_empty() {
                        info!(&tr("attribution.overlap"));
                    }
                    count = owners.len() + competing.len();
                    for (position, worker) in owners
                        .iter()
                        .chain(competing)
                        .enumerate()
                        .skip(start)
                        .take(PAGE)
                    {
                        let Some(owner) = worker.as_u64() else {
                            continue;
                        };
                        if position == owners.len().max(start) {
                            info!(&tr("attribution.displaced"));
                        }
                        row!(
                            &format!("open:{owner}"),
                            "message-square",
                            &worker_label(&workers[owner as usize])
                        );
                    }
                    if self.patch.is_null() && range["added"] == true {
                        row!("source", "file-text", &tr("attribution.openLine"));
                    }
                } else {
                    if self.unmatched_line {
                        info!(&tr("attribution.noLine"));
                    }
                    if self.patch.is_null() {
                        if let Some(last) = file["lastReview"].as_str() {
                            info!(&tr_args("attribution.lastReview", &[("time", last)]));
                        }
                        if self.data["canReview"] != true {
                            info!(&tr("attribution.readOnly"));
                        } else if file["revision"].is_string() {
                            if file["reviewed"] == true {
                                row!("unreview", "history", &tr("attribution.unreview"));
                            } else {
                                row!("review", "check", &tr("attribution.review"));
                            }
                        } else {
                            info!(&tr("attribution.unavailable"));
                        }
                        if file["deleted"] != true {
                            row!("source", "file-text", &tr("attribution.source"));
                        }
                    }
                    let touched = j::array(file, "touched");
                    if !touched.is_empty() {
                        info!(&tr("attribution.pathOnly"));
                        for id in touched.iter().filter_map(Value::as_u64) {
                            row!(
                                &format!("open:{id}"),
                                "history",
                                &worker_label(&workers[id as usize])
                            );
                        }
                    }
                    top += separator(ui, cx, x, top, w);
                    info!(&tr("attribution.lines"));
                    count = ranges.len();
                    if count == 0 {
                        info!(&tr("attribution.unknown"));
                    }
                    for (n, range) in ranges.iter().enumerate().skip(start).take(PAGE) {
                        let mut summary = format!(
                            "{} · {}",
                            line_label(range),
                            worker_summary(&self.data, range)
                        );
                        if !j::array(range, "competing").is_empty()
                            || j::array(range, "workers").len() > 1
                        {
                            summary.push_str(&format!(" · {}", tr("attribution.overlap")));
                        }
                        row!(&format!("range:{n}"), "git-branch", &summary);
                    }
                }
            }
        }
        if count > PAGE {
            info!(&format!("{} / {}", self.page + 1, count.div_ceil(PAGE)));
            if self.page > 0 {
                row!("previous", "chevron-left", &tr("attribution.previous"));
            }
            if start + PAGE < count {
                row!("next", "chevron-right", &tr("attribution.next"));
            }
        }
        top - y
    }

    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.busy {
            return SheetFlow::Stay;
        }
        if inbox::session_owner(&ops.state, &self.target).is_none() {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        }
        let index = |prefix: &str| {
            id.strip_prefix(prefix)
                .and_then(|n| n.parse::<usize>().ok())
        };
        match id {
            "sheet:back" => self.back(),
            "refresh" => self.load(ops),
            "previous" => self.page = self.page.saturating_sub(1),
            "next" => self.page += 1,
            "filters" => {
                self.screen = Screen::Filters;
                self.page = 0;
            }
            "since" => {
                self.since = !self.since;
                if self.since {
                    self.load(ops);
                } else {
                    self.refilter();
                }
            }
            "review" | "unreview" => {
                if let Screen::File(i) = self.screen {
                    let file = &self.data["files"][i];
                    let input = json!({"action":id, "path":file["path"], "revision":file["revision"], "lastReview":file["lastReview"]});
                    self.busy = desk::request(ops, &self.target, "attribution", input, "review");
                }
            }
            "source" => {
                let (file, line) = match self.screen {
                    Screen::File(i) => (&self.data["files"][i], Value::Null),
                    Screen::Range(i, n) => {
                        let file = &self.data["files"][i];
                        (file, file["ranges"][n]["start"].clone())
                    }
                    _ => return SheetFlow::Stay,
                };
                let path = j::text(file, "path");
                let target = PanelTarget::new(
                    "file",
                    &self.target.server_id,
                    &self.target.workspace_id,
                    j::text(&self.data, "root"),
                )
                .with_id(path)
                .with_title(path.rsplit('/').next().unwrap_or(path))
                .with_data(json!({"path":path, "line":line}));
                inbox::open_destination(
                    ops,
                    UiEffect::OpenTab {
                        target,
                        placement: TabPlacement::Main,
                    },
                );
                return SheetFlow::Close;
            }
            _ if self.screen == Screen::Filters => {
                self.filter = match id {
                    "all" => Filter::All,
                    "unknown" => Filter::Unknown,
                    "shared" => Filter::Shared,
                    "overlap" => Filter::Overlap,
                    _ => index("worker:").map_or(self.filter, Filter::Worker),
                };
                self.refilter();
            }
            _ => {
                if let Some(i) = index("file:") {
                    self.screen = Screen::File(i);
                    self.page = 0;
                } else if let Some(n) = index("range:")
                    && let Screen::File(i) = self.screen
                {
                    self.screen = Screen::Range(i, n);
                    self.page = 0;
                } else if let Some(i) = index("open:") {
                    if let Some(target) = self.destination(ops, i) {
                        inbox::open_destination(
                            ops,
                            UiEffect::OpenTab {
                                target,
                                placement: TabPlacement::Main,
                            },
                        );
                        return SheetFlow::Close;
                    }
                    ops.toast(tr("work.unavailable"), true);
                }
            }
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
        self.busy = false;
        match desk::result(ops, &self.target, result) {
            Err(error) => self.error = Some(error),
            Ok(_) if tag == "review" => {
                ops.toast(tr("attribution.saved"), false);
                self.load(ops);
            }
            Ok(data) => self.update(data),
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_git_focus_keeps_old_and_new_line_numbers_separate() {
        let file = json!({"ranges":[
            {"added":false,"start":5,"end":7},
            {"added":true,"start":5,"end":9}
        ]});
        assert_eq!(
            selected_range(&file, &json!({"added":true,"line":7})),
            Some(1)
        );
        assert_eq!(
            selected_range(&file, &json!({"added":false,"line":7})),
            Some(0)
        );
        assert_eq!(
            selected_range(&file, &json!({"added":false,"line":8})),
            None
        );
    }

    #[test]
    fn attribution_path_history_does_not_count_as_a_matched_worker() {
        let file = json!({"workers":[0,2],"touched":[1],"overlap":false,"unknown":true});
        assert!(Filter::Shared.matches(&file));
        assert!(Filter::Worker(2).matches(&file));
        assert!(Filter::Unknown.matches(&file));
        assert!(!Filter::Worker(1).matches(&file));
        assert!(!Filter::Overlap.matches(&file));
    }
}
