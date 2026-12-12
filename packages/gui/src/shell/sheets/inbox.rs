//! Cross-host work queue. Only the selected session requests a read-only preview.

use std::cmp::Reverse;
use std::sync::Arc;

use makepad_widgets::*;
use paseo_gui_core::{CoreError, CoreState};
use serde_json::{Value, json};

use super::{Sheet, SheetFlow, SheetOps, hint, row, row_leading, row_trailing, separator};
use crate::common::paint::{Font, rect};
use crate::common::widgets::{
    RowMetrics, STATUS_BUCKET_ORDER, StatusBucket, agent_live_status_bucket, status_dot_color,
};
use crate::common::{PanelTarget, TabPlacement, UiContext, json as j, tr, tr_args};
use crate::features::timeline::{permission, store};
use crate::shell::{PaseoShell, ShellRegion, commands, hosts, overlays, sidebar, ui::Ui};

pub(crate) fn open(shell: &mut PaseoShell, cx: &mut Cx) {
    shell.data.overlays.open_sheet(Box::new(Inbox::default()));
    shell.invalidate_region(cx, ShellRegion::Overlays);
}

const PAGE: usize = 30;
const FILTERS: [&str; 8] = [
    "work.all",
    "sidebar.statusBucket.needsInput",
    "sidebar.statusBucket.failed",
    "sidebar.statusBucket.readyToReview",
    "sidebar.statusBucket.working",
    "agentList.status.idle",
    "work.background",
    "work.children",
];

#[derive(Default)]
struct Inbox {
    hosts: Vec<Source>,
    rows: Vec<Entry>,
    counts: [usize; FILTERS.len()],
    filter: usize,
    extra: usize,
}

#[derive(PartialEq)]
struct Source {
    id: String,
    label: String,
    connected: bool,
    loading: bool,
    key: Option<u64>,
    revision: Option<u64>,
}

struct Entry {
    host: usize,
    row: Arc<Value>,
    bucket: StatusBucket,
    priority: usize,
    time: i64,
    jobs: Option<(usize, usize, usize)>,
    child: bool,
    hit: String,
}

fn jobs(agent: &Value) -> Option<(usize, usize, usize)> {
    let summary = agent.get("backgroundWorkSummary")?;
    let count = |field| j::int(summary, field, 0).max(0) as usize;
    let counts = (count("running"), count("failed"), count("recent"));
    (counts != (0, 0, 0)).then_some(counts)
}

fn job_label((running, failed, recent): (usize, usize, usize)) -> String {
    tr_args(
        "work.jobs",
        &[
            ("running", &running.to_string()),
            ("failed", &failed.to_string()),
            ("recent", &recent.to_string()),
        ],
    )
}

fn title(agent: &Value) -> String {
    let name = j::text(agent, "title").trim();
    if name.is_empty() {
        tr("sessionNavigation.untitled")
    } else {
        name.to_owned()
    }
}

fn attention(agent: &Value) -> Option<String> {
    if let Some(request) = j::array(agent, "pendingPermissions").first() {
        let question = j::text(&request["input"]["questions"][0], "question").trim();
        return Some(if question.is_empty() {
            permission::title(request)
        } else {
            question.to_owned()
        });
    }
    (agent["status"] == "error" && !agent["lastError"].is_null())
        .then(|| hosts::error_text(&agent["lastError"]))
}

impl Entry {
    fn matches(&self, filter: usize) -> bool {
        match filter {
            0 => true,
            6 => self.jobs.is_some(),
            7 => self.child,
            _ => self.priority + 1 == filter,
        }
    }
}

impl Inbox {
    fn update(&mut self, state: &CoreState) {
        let hosts = hosts::hosts(state);
        let sources: Vec<_> = hosts
            .iter()
            .map(|h| Source {
                id: h.server_id().into(),
                label: h.display_label(),
                connected: h.connected(),
                loading: h.loading(),
                key: h.0["directoryKey"].as_u64(),
                revision: h.1.map(|d| d.revision),
            })
            .collect();
        if self.hosts == sources {
            return;
        }
        self.hosts = sources;
        self.counts.fill(0);
        self.rows.clear();
        for (host, h) in hosts.iter().enumerate().filter(|(_, h)| h.connected()) {
            let Some(directory) = h.1 else { continue };
            for row in directory.agents.iter() {
                let agent = j::agent_of(row);
                let id = j::text(agent, "id");
                if id.is_empty() || hosts::is_archived(agent) || agent["internal"] == true {
                    continue;
                }
                let jobs = jobs(agent);
                let mut bucket = agent_live_status_bucket(agent);
                if let Some((running, failed, _)) = jobs {
                    if failed > 0 && bucket != StatusBucket::NeedsInput {
                        bucket = StatusBucket::Failed;
                    } else if bucket == StatusBucket::Done && running > 0 {
                        bucket = StatusBucket::Running;
                    }
                }
                let priority = STATUS_BUCKET_ORDER
                    .iter()
                    .position(|b| *b == bucket)
                    .unwrap();
                let child = !hosts::parent_agent_id(agent).is_empty();
                self.counts[0] += 1;
                self.counts[priority + 1] += 1;
                self.counts[6] += usize::from(jobs.is_some());
                self.counts[7] += usize::from(child);
                let server = h.server_id();
                self.rows.push(Entry {
                    host,
                    row: row.clone(),
                    bucket,
                    priority,
                    jobs,
                    child,
                    time: sidebar::time_ms(agent, "updatedAt")
                        .max(sidebar::time_ms(agent, "attentionTimestamp")),
                    // Never resolve a press by rank: entries move while work completes.
                    hit: format!("{}:{server}{id}", server.len()),
                });
            }
        }
        self.rows.sort_unstable_by(|a, b| {
            (a.priority, Reverse(a.time), &a.hit).cmp(&(b.priority, Reverse(b.time), &b.hit))
        });
    }
}

impl Sheet for Inbox {
    fn title(&self) -> String {
        tr("work.inbox")
    }
    fn max_width(&self) -> f64 {
        700.0
    }
    fn sync(&mut self, _: &PaseoShell, state: &CoreState) {
        self.update(state);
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
        let p = ui.p;
        top += action(ui, cx, x, top, w, "alerts", "bell", &tr("work.alerts"));
        let spec = ui.spec(Font::Medium, 12.0, p.foreground);
        let height =
            (ui.painter.line_height(cx, spec) + 12.0).max(if ui.compact { 44.0 } else { 32.0 });
        let mut left = x;
        for (index, key) in FILTERS.iter().enumerate() {
            let label = format!("{}  {}", tr(key), self.counts[index]);
            let width = (ui.measure(cx, spec, &label) + 20.0).min(w);
            if left > x && left + width > x + w {
                left = x;
                top += height + 5.0;
            }
            let r = rect(left, top, width, height);
            let id = format!("filter:{index}");
            let selected = index == self.filter;
            ui.fill(
                cx,
                r,
                if selected {
                    p.selected
                } else if ui.is_hover(&id) {
                    p.surface3
                } else {
                    p.surface2
                },
                7.0,
            );
            ui.text_centered(cx, r, spec, &label);
            ui.control(
                cx,
                r,
                &id,
                &label,
                AccessibilityRole::Button,
                AccessibilityState {
                    selected,
                    ..Default::default()
                },
            );
            left += width + 5.0;
        }
        top += height + 4.0;
        for source in self.hosts.iter().filter(|s| !s.connected || s.loading) {
            let key = if source.connected {
                "work.loading"
            } else {
                "work.offline"
            };
            top += hint(
                ui,
                cx,
                x,
                top,
                w,
                &format!("{} · {}", source.label, tr(key)),
                false,
            );
        }
        top += separator(ui, cx, x, top, w);
        let title_spec = ui.spec(Font::Medium, 14.0, p.foreground);
        let sub = ui.small_muted();
        let metrics = RowMetrics::measure(ui.painter, cx, title_spec, Some(sub), 3.0);
        let height = metrics.height(58.0, 8.0, 16.0);
        let limit = PAGE + self.extra;
        for entry in self
            .rows
            .iter()
            .filter(|r| r.matches(self.filter))
            .take(limit)
        {
            let agent = j::agent_of(&entry.row);
            let source = &self.hosts[entry.host];
            let slots = metrics.layout(rect(x, top, w, height), 6.0, 16.0, 44.0, 8.0);
            let hit = rect(x, top, slots.trailing.pos.x - x, height);
            let id = format!("open:{}", entry.hit);
            if ui.is_pressed(&id) || ui.is_hover(&id) {
                ui.fill(cx, hit, p.surface2, 6.0);
            }
            let color = status_dot_color(&p, entry.bucket, false).unwrap_or(p.muted);
            let icon = match entry.bucket {
                StatusBucket::NeedsInput => "circle-help",
                StatusBucket::Failed => "triangle-alert",
                StatusBucket::Attention => "circle-check",
                StatusBucket::Running => "activity",
                StatusBucket::Done => "message-square",
            };
            ui.icon(cx, slots.leading, icon, 16.0, color);
            let name = title(agent);
            let status = sidebar::agent_status_label(agent, entry.bucket);
            let time = sidebar::compact_time_ago(j::text(agent, "updatedAt"));
            let mut line = format!("{status} · {}", source.label);
            if entry.child {
                line.push_str(&format!(" · {}", tr("agentPanel.conversation.subagent")));
            }
            if let Some(info) = attention(agent) {
                line.push_str(&format!(" · {info}"));
            } else if let Some(jobs) = entry.jobs {
                line.push_str(&format!(" · {}", job_label(jobs)));
            } else {
                line.push_str(&format!(" · {}", j::text(agent, "provider")));
            }
            if !time.is_empty() {
                line.push_str(&format!(" · {time}"));
            }
            ui.text(cx, slots.title, title_spec, &name);
            ui.text(cx, slots.subtitle, sub, &line);
            ui.control(
                cx,
                hit,
                &id,
                &format!("{name} · {line}"),
                AccessibilityRole::Button,
                AccessibilityState::default(),
            );
            ui.icon_button(
                cx,
                slots.trailing,
                &format!("tools:{}", entry.hit),
                "more-horizontal",
                17.0,
                6.0,
                &tr("work.tools"),
            );
            top += height;
        }
        if self.counts[self.filter] == 0 {
            top += hint(ui, cx, x, top, w, &tr("work.empty"), false);
        } else if self.counts[self.filter] > limit {
            top += action(ui, cx, x, top, w, "more", "chevron-down", &tr("work.more"));
        }
        top - y
    }

    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if id == "alerts" {
            ops.run(super::alerts::open);
        } else if id == "more" {
            self.extra += PAGE;
        } else if let Some(filter) = id
            .strip_prefix("filter:")
            .and_then(|i| i.parse::<usize>().ok())
            .filter(|i| *i < FILTERS.len())
        {
            self.filter = filter;
            self.extra = 0;
        } else if let Some((kind, hit)) = id.split_once(':')
            && let Some(entry) = self.rows.iter().find(|entry| entry.hit == hit)
        {
            let server = self.hosts[entry.host].id.clone();
            let agent = j::text(j::agent_of(&entry.row), "id").to_owned();
            if kind == "tools" {
                ops.run(move |shell, cx, ui| tools(shell, cx, ui, &server, &agent));
            } else if let Some(target) = session(&ops.state, &server, &agent) {
                navigate(ops, target, self.filter == 6);
            } else {
                ops.toast(tr("work.unavailable"), true);
            }
        }
        SheetFlow::Stay
    }
}

fn session(state: &CoreState, server: &str, id: &str) -> Option<PanelTarget> {
    let host = crate::shell::activity::exact_host(state, server).filter(hosts::Host::connected)?;
    let agent = host.agent(id).filter(|a| !hosts::is_archived(a))?;
    Some(commands::navigation_agent_target(server, agent, None))
}

fn navigate(ops: &mut SheetOps, target: PanelTarget, background: bool) {
    ops.run(move |shell, cx, ui| {
        overlays::dismiss_all(shell, cx, ui);
        if shell.data.page.is_some() {
            commands::close_page(shell, cx);
        }
        if shell.data.compact {
            shell.data.layout.show_sidebar(true, false);
        }
        let key = target.key();
        if background {
            shell.data.reveal_background = Some(key.clone());
        } else if target.kind == "agent" {
            shell.data.reveal_attention = Some(key.clone());
        }
        commands::open_tab(shell, cx, ui, target, TabPlacement::Main);
        if let Some(panel) = shell.data.panels.get(&key) {
            panel.layer.invalidate(cx);
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn action(
    ui: &mut Ui,
    cx: &mut Cx2d,
    x: f64,
    y: f64,
    w: f64,
    id: &str,
    icon: &str,
    label: &str,
) -> f64 {
    let (r, h) = row(ui, cx, x, y, w, Some(id), label, None);
    ui.icon(cx, row_leading(r), icon, 16.0, ui.p.muted);
    ui.icon(cx, row_trailing(r), "chevron-right", 14.0, ui.p.muted);
    h
}

pub(super) fn tail(ops: &mut SheetOps, target: &PanelTarget, limit: usize, tag: &str) -> bool {
    let Some(host) = crate::shell::activity::exact_host(&ops.state, &target.server_id) else {
        return false;
    };
    if !host.connected() || !host.supports("readOnlyAgentTimeline") {
        return false;
    }
    ops.request(
        &target.server_id,
        json!({"type":"fetch_agent_timeline_request", "agentId":target.id,
        "projection":"projected", "direction":"tail", "limit":limit, "observationOnly":true}),
        "fetch_agent_timeline_response",
        tag,
    );
    true
}

pub(crate) fn tools(
    shell: &mut PaseoShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    server: &str,
    id: &str,
) {
    let Some(target) = session(&ui.state, server, id) else {
        commands::toast(shell, cx, tr("work.unavailable"), true);
        return;
    };
    let mut ops = SheetOps::new(ui);
    let mut sheet = SessionTools {
        target,
        preview: None,
        children: Vec::new(),
        children_error: None,
        context: String::new(),
        background: false,
    };
    if tail(&mut ops, &sheet.target, 16, "preview") {
        sheet.preview = Some(tr("work.loading"));
    }
    if crate::shell::activity::exact_host(&ops.state, server)
        .is_some_and(|h| h.supports("providerSubagents"))
    {
        ops.request(
            server,
            json!({"type":"agent.provider_subagents.list.request","parentAgentId":id}),
            "agent.provider_subagents.list.response",
            "children",
        );
    }
    let key = shell.data.overlays.open_sheet(Box::new(sheet));
    super::apply_ops(shell, cx, ui, ops, Some(key));
}

struct SessionTools {
    target: PanelTarget,
    context: String,
    background: bool,
    preview: Option<String>,
    children: Vec<PanelTarget>,
    children_error: Option<String>,
}

fn preview(payload: &Value) -> Option<String> {
    let items = j::array(payload, "entries");
    let text = items.iter().rev().map(|r| &r["item"]).find_map(|item| {
        let text = j::text(item, "text").trim();
        (matches!(j::text(item, "type"), "user_message" | "assistant_message") && !text.is_empty())
            .then_some(text)
    })?;
    let mut chars = text.chars();
    let mut summary: String = chars.by_ref().take(320).collect();
    if chars.next().is_some() {
        summary.push('…');
    }
    Some(summary)
}

impl Sheet for SessionTools {
    fn title(&self) -> String {
        tr("work.tools")
    }
    fn sync(&mut self, _: &PaseoShell, state: &CoreState) {
        let Some(host) = crate::shell::activity::exact_host(state, &self.target.server_id)
            .filter(hosts::Host::connected)
        else {
            self.context = tr("work.unavailable");
            return;
        };
        let Some(agent) = host.agent(self.target.id.as_deref().unwrap_or("")) else {
            self.context = tr("work.unavailable");
            return;
        };
        let status = sidebar::agent_status_label(agent, agent_live_status_bucket(agent));
        let jobs = jobs(agent);
        self.context = format!(
            "{} · {status} · {}\n{}",
            title(agent),
            host.display_label(),
            self.target.cwd
        );
        if let Some(info) = attention(agent) {
            self.context.push_str(&format!("\n{info}"));
        }
        if let Some(counts) = jobs {
            self.context.push_str(&format!("\n{}", job_label(counts)));
        }
        self.background = jobs.is_some();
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
        let mut top = y + hint(ui, cx, x, y, w, &self.context, false);
        top += action(
            ui,
            cx,
            x,
            top,
            w,
            "open",
            "message-square",
            &tr("sessions.actions.open"),
        );
        if self.background {
            top += action(
                ui,
                cx,
                x,
                top,
                w,
                "jobs",
                "terminal",
                &tr("work.background"),
            );
        }
        top += separator(ui, cx, x, top, w);
        for (id, icon, key) in [
            ("teams", "users", "work.teams"),
            ("handoff", "arrow-right", "work.handoff"),
            ("review", "circle-check", "work.review"),
            ("workflows", "calendar-clock", "workflows.title"),
            ("extensions", "blocks", "extensions.title"),
        ] {
            top += action(ui, cx, x, top, w, id, icon, &tr(key));
        }
        if let Some(text) = &self.preview {
            top += separator(ui, cx, x, top, w);
            top += hint(
                ui,
                cx,
                x,
                top,
                w,
                &format!("{}\n{text}", tr("work.preview")),
                false,
            );
        }
        if let Some(error) = &self.children_error {
            top += hint(ui, cx, x, top, w, error, true);
        }
        if !self.children.is_empty() {
            top += separator(ui, cx, x, top, w);
            top += hint(ui, cx, x, top, w, &tr("work.children"), false);
            for child in &self.children {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    &format!("child:{}", child.key()),
                    "bot",
                    child.title.as_deref().unwrap_or_default(),
                );
            }
        }
        top - y
    }
    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        let Some(target) = session(
            &ops.state,
            &self.target.server_id,
            self.target.id.as_deref().unwrap_or(""),
        )
        .filter(|t| t.cwd == self.target.cwd && t.workspace_id == self.target.workspace_id) else {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Close;
        };
        if let Some(key) = id.strip_prefix("child:") {
            if let Some(child) = self.children.iter().find(|child| child.key() == key) {
                navigate(ops, child.clone(), false);
            }
            return SheetFlow::Stay;
        }
        let open = match id {
            "open" | "jobs" => {
                navigate(ops, target, id == "jobs");
                return SheetFlow::Stay;
            }
            "teams" => super::teams::open,
            "handoff" => super::handoff::open,
            "review" => super::review_center::open,
            "workflows" => super::workflows::open,
            "extensions" => super::extensions::open,
            _ => return SheetFlow::Stay,
        };
        ops.run(move |shell, cx, ui| {
            overlays::dismiss_all(shell, cx, ui);
            open(shell, cx, ui, target);
        });
        SheetFlow::Stay
    }
    fn on_response(
        &mut self,
        _: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        _: &mut SheetOps,
    ) -> SheetFlow {
        if tag == "preview" {
            self.preview = match result {
                Ok(payload) => preview(payload),
                Err(e) => Some(e.message.clone()),
            };
        } else if tag == "children" {
            match result {
                Err(e) => self.children_error = Some(e.message.clone()),
                Ok(payload) => store::with_store(|store| {
                    let t = &self.target;
                    for child in j::array(payload, "subagents") {
                        let id = j::text(child, "id");
                        if id.is_empty()
                            || store.subagent_hidden(
                                &t.server_id,
                                t.id.as_deref().unwrap_or(""),
                                id,
                            )
                        {
                            continue;
                        }
                        let label = ["description", "title"]
                            .iter()
                            .map(|key| j::text(child, key).trim())
                            .find(|s| !s.is_empty())
                            .unwrap_or(id);
                        self.children.push(
                            PanelTarget::new(
                                "provider_subagent",
                                &t.server_id,
                                &t.workspace_id,
                                j::text_or(child, "cwd", &t.cwd),
                            )
                            .with_id(id)
                            .with_title(label)
                            .with_data(json!({"parentAgentId":t.id})),
                        );
                    }
                }),
            }
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_gui_core::DirectorySnapshot;

    #[test]
    fn pending_beats_background_across_hosts_and_disconnected_rows_are_not_live() {
        let mut state = CoreState::new(
            json!({"hosts":[{"serverId":"a", "directoryKey":1, "status":"connected"},
            {"serverId":"b", "directoryKey":2, "status":"connected"}]}),
        );
        let directory = |rows: Vec<Value>| {
            Arc::new(DirectorySnapshot {
                revision: 1,
                agents: rows.into_iter().map(Arc::new).collect(),
                ..Default::default()
            })
        };
        state.directories = Arc::new([(1,directory(vec![json!({"agent":{"id":"dup","status":"idle", "backgroundWorkSummary":{"running":2}}}),
            json!({"id":"archived","archivedAt":"2025"})])), (2,directory(vec![json!({"id":"dup", "parentAgentId":"p", "pendingPermissionCount":1,
            "backgroundWorkSummary":{"running":1,"failed":1}}), json!({"id":"review","requiresAttention":true, "status":"idle"})]))].into());
        let mut inbox = Inbox::default();
        inbox.update(&state);
        assert_eq!(
            inbox.rows.iter().map(|r| r.bucket).collect::<Vec<_>>(),
            [
                StatusBucket::NeedsInput,
                StatusBucket::Attention,
                StatusBucket::Running
            ]
        );
        assert_ne!(inbox.rows[0].hit, inbox.rows[2].hit);
        assert_eq!((inbox.counts[6], inbox.counts[7]), (2, 1));
        state.value_mut()["hosts"][1]["status"] = json!("disconnected");
        inbox.update(&state);
        assert_eq!(inbox.counts[0], 1);
        assert!(session(&state, "b", "dup").is_none());
        assert_eq!(session(&state, "a", "dup").unwrap().server_id, "a");
    }

    #[test]
    fn preview_skips_private_reasoning_and_stale_replies() {
        let page = json!({"entries":[{"item":{"type":"assistant_message","text":"old answer"}},
            {"item":{"type":"user_message","text":"다시 확인"}}, {"item":{"type":"reasoning","text":"private"}}]});
        assert_eq!(preview(&page).as_deref(), Some("다시 확인"));
    }
}
