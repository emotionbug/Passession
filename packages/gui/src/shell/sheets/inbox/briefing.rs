//! A read-only snapshot. Acknowledging it must not consume updates that arrived
//! while the sheet was open. Event times are compared only within one session.
use super::*;
use crate::shell::sheets::{apply_ops, desk, handoff::reviewed_draft};
use std::collections::{HashMap, HashSet};

const SEEN: &str = "briefingSeen";
const AWAY: &str = "briefingAway";
const MAX_STAMPS: usize = 4096;
const BATCH: usize = 10;
const TAIL: usize = 64;
type Stamps = HashMap<String, i64>;

fn read(state: &CoreState, key: &str) -> Stamps {
    state
        .prefs
        .get(key)
        .and_then(Value::as_str)
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or_default()
}

fn store(core: &paseo_gui_core::CoreHandle, key: &str, stamps: Stamps) {
    let mut entries: Vec<_> = stamps.into_iter().collect();
    if entries.len() > MAX_STAMPS {
        entries.select_nth_unstable_by_key(MAX_STAMPS, |(_, time)| Reverse(*time));
        entries.truncate(MAX_STAMPS);
    }
    let map = entries.into_iter().map(|(k, v)| (k, v.into())).collect();
    core.save_state(&format!("prefs:{key}"), Value::Object(map));
}

pub(crate) fn checkpoint_on_leave(ui: &UiContext) {
    let mut stamps = Stamps::new();
    for host in hosts::hosts(&ui.state) {
        let server = host.server_id();
        for agent in host.agents() {
            let id = j::text(agent, "id");
            if id.is_empty() || hosts::is_archived(agent) || agent["internal"] == true {
                continue;
            }
            let time = sidebar::time_ms(agent, "updatedAt")
                .max(sidebar::time_ms(agent, "attentionTimestamp"));
            if time > 0 {
                stamps.insert(format!("{}:{server}{id}", server.len()), time);
            }
        }
    }
    if !stamps.is_empty() {
        store(&ui.core, AWAY, stamps);
    }
}

pub(crate) fn all_hosts(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext) {
    show(shell, cx, ui, None);
}

pub(crate) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    show(shell, cx, ui, Some(target));
}

fn show(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: Option<PanelTarget>) {
    let mut ops = SheetOps::new(ui);
    let mut page = Briefing {
        target,
        ..Briefing::default()
    };
    page.since_leave = ui.state.prefs.contains_key(AWAY);
    if !page.collect(&mut ops) {
        ui.toast(tr("work.unavailable"), true);
        return;
    }
    let id = shell.data.overlays.open_sheet(Box::new(page));
    apply_ops(shell, cx, ui, ops, Some(id));
}

struct Change {
    key: String,
    target: PanelTarget,
    label: String,
    bucket: StatusBucket,
    before: i64,
    through: i64,
    summary: String,
}

#[derive(Default)]
struct Briefing {
    target: Option<PanelTarget>,
    project: Option<String>,
    rows: Vec<Change>,
    since_leave: bool,
    has_leave: bool,
    offline: usize,
    limit: usize,
    cursor: usize,
    fetching: usize,
    files: HashSet<(String, String, String)>,
    partial: bool,
}

fn snapshot(
    state: &CoreState,
    target: Option<&PanelTarget>,
    project: Option<&str>,
    seen: &Stamps,
    away: &Stamps,
) -> (Vec<Change>, usize) {
    let mut inbox = Inbox::default();
    inbox.update(state);
    let dirs = target
        .and_then(|t| live_host(state, &t.server_id))
        .zip(project)
        .map(|(host, project)| overview::workspace_ids(host, project));
    let offline = inbox
        .hosts
        .iter()
        .filter(|h| target.is_none_or(|t| t.server_id == h.id) && (!h.connected || h.loading))
        .count();
    let rows = inbox
        .rows
        .into_iter()
        .filter_map(|row| {
            let h = &inbox.hosts[row.host];
            let agent = j::agent_of(&row.row);
            if target.is_some_and(|t| h.id != t.server_id)
                || dirs
                    .as_ref()
                    .is_some_and(|ids| !ids.contains(j::text(agent, "workspaceId")))
            {
                return None;
            }
            let before = seen
                .get(&row.hit)
                .into_iter()
                .chain(away.get(&row.hit))
                .copied()
                .max()
                .unwrap_or(0);
            if row.time <= before {
                return None;
            }
            let target = commands::navigation_agent_target(&h.id, agent, None);
            let label = format!(
                "{} · {} · {} · {}",
                h.label,
                title(agent),
                sidebar::agent_status_label(agent, row.bucket),
                sidebar::compact_time_ago(j::text(agent, "updatedAt"))
            );
            let summary = attention(agent)
                .or_else(|| row.jobs.map(job_label))
                .unwrap_or_default();
            Some(Change {
                key: row.hit,
                target,
                label,
                bucket: row.bucket,
                before,
                through: row.time,
                summary,
            })
        })
        .collect();
    (rows, offline)
}

fn acknowledge(seen: &mut Stamps, rows: &[Change]) {
    for row in rows {
        let time = seen.entry(row.key.clone()).or_default();
        *time = (*time).max(row.through);
    }
}

/// Never include raw tool bodies, patches, private reasoning or an answer from
/// before the checkpoint. A page cut or a missing timestamp is reported as such.
fn excerpt(
    row: &mut Change,
    payload: &Value,
    files: &mut HashSet<(String, String, String)>,
) -> bool {
    let entries = j::array(payload, "entries");
    let mut partial = entries.len() >= TAIL
        && entries
            .first()
            .is_some_and(|e| sidebar::time_ms(e, "timestamp") > row.before);
    let mut message = None;
    for entry in entries {
        let at = sidebar::time_ms(entry, "timestamp");
        if at == 0 {
            partial = true;
            continue;
        }
        if at <= row.before || at > row.through {
            continue;
        }
        let item = &entry["item"];
        if item["type"] == "assistant_message" {
            let text = j::text(item, "text").trim();
            if !text.is_empty() {
                message = Some(text);
            }
        } else if item["type"] == "tool_call"
            && item["status"] == "completed"
            && matches!(j::text(&item["detail"], "type"), "edit" | "write")
        {
            for path in std::iter::once(&item["detail"]["filePath"])
                .chain(j::array(&item["metadata"], "additionalEditPaths"))
                .filter_map(Value::as_str)
                .take(64)
            {
                if path.is_empty() || path.len() > 4096 {
                    partial = true;
                    continue;
                }
                let relative = path
                    .strip_prefix(&row.target.cwd)
                    .and_then(|p| p.strip_prefix(['/', '\\']))
                    .unwrap_or(path);
                files.insert((
                    row.target.server_id.clone(),
                    row.target.cwd.clone(),
                    relative.to_owned(),
                ));
            }
        }
    }
    if let Some(text) = message {
        if !row.summary.is_empty() {
            row.summary.push('\n');
        }
        let mut chars = text.chars();
        row.summary.extend(chars.by_ref().take(280));
        if chars.next().is_some() {
            row.summary.push('…');
        }
    }
    partial
}

impl Briefing {
    fn collect(&mut self, ops: &mut SheetOps) -> bool {
        if let Some(t) = &self.target {
            let Some(project) = session_owner(&ops.state, t)
                .and_then(|(h, _)| h.workspace(&t.workspace_id))
                .and_then(|w| w["projectId"].as_str())
            else {
                return false;
            };
            if self.project.as_deref().is_some_and(|p| p != project) {
                return false;
            }
            self.project = Some(project.to_owned());
        }
        self.has_leave = ops.state.prefs.contains_key(AWAY);
        let away = if self.since_leave {
            read(&ops.state, AWAY)
        } else {
            Stamps::new()
        };
        (self.rows, self.offline) = snapshot(
            &ops.state,
            self.target.as_ref(),
            self.project.as_deref(),
            &read(&ops.state, SEEN),
            &away,
        );
        self.cursor = 0;
        self.limit = BATCH.min(self.rows.len());
        self.files.clear();
        self.partial = false;
        self.load(ops);
        true
    }
    fn load(&mut self, ops: &mut SheetOps) {
        while self.fetching < 2 && self.cursor < self.limit {
            let i = self.cursor;
            self.cursor += 1;
            let row = &self.rows[i];
            if session_owner(&ops.state, &row.target).is_some()
                && tail(ops, &row.target, TAIL, &format!("tail:{i}"))
            {
                self.fetching += 1;
            } else {
                self.partial = true;
            }
        }
    }
    fn draft(&self, ops: &mut SheetOps) {
        let Some(t) = &self.target else {
            return;
        };
        let Some((host, agent)) = session_owner(&ops.state, t) else {
            ops.toast(tr("work.unavailable"), true);
            return;
        };
        let project = self.project.as_deref();
        if host
            .workspace(&t.workspace_id)
            .and_then(|w| w["projectId"].as_str())
            != project
            || self.rows[..self.limit].iter().any(|r| {
                r.target.server_id != t.server_id
                    || host
                        .workspace(&r.target.workspace_id)
                        .and_then(|w| w["projectId"].as_str())
                        != project
                    || session_owner(&ops.state, &r.target).is_none()
            })
        {
            ops.toast(tr("work.unavailable"), true);
            return;
        }
        let mut prompt = tr("desk.summaryPrompt");
        for row in &self.rows[..self.limit] {
            prompt.push('\n');
            prompt.push_str(&json!({"session":row.label,"event":row.summary}).to_string());
        }
        let draft = reviewed_draft(
            t,
            tr("desk.briefing"),
            prompt,
            j::text(agent, "provider"),
            None,
        );
        open_destination(ops, draft);
    }
}

impl Sheet for Briefing {
    fn title(&self) -> String {
        tr("desk.briefing")
    }
    fn max_width(&self) -> f64 {
        720.0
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
        let count = |bucket| self.rows.iter().filter(|r| r.bucket == bucket).count();
        let totals = tr_args(
            "desk.briefCounts",
            &[
                (
                    "done",
                    &(count(StatusBucket::Done) + count(StatusBucket::Attention)).to_string(),
                ),
                ("waiting", &count(StatusBucket::NeedsInput).to_string()),
                ("failed", &count(StatusBucket::Failed).to_string()),
                ("running", &count(StatusBucket::Running).to_string()),
                ("files", &self.files.len().to_string()),
            ],
        );
        let mut top = y + hint(
            ui,
            cx,
            x,
            y,
            w,
            &tr(if self.since_leave {
                "desk.sinceAway"
            } else {
                "desk.unread"
            }),
            false,
        );
        top += hint(ui, cx, x, top, w, &totals, false);
        if self.offline > 0 {
            top += hint(
                ui,
                cx,
                x,
                top,
                w,
                &tr_args("desk.offline", &[("count", &self.offline.to_string())]),
                true,
            );
        }
        if self.partial || self.limit < self.rows.len() {
            top += hint(ui, cx, x, top, w, &tr("desk.partial"), false);
        }
        if self.fetching == 0 {
            if self.has_leave {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    "toggle",
                    "history",
                    &tr(if self.since_leave {
                        "desk.unread"
                    } else {
                        "desk.sinceAway"
                    }),
                );
            }
            top += action(
                ui,
                cx,
                x,
                top,
                w,
                "refresh",
                "refresh-cw",
                &tr("reviewCenter.refresh"),
            );
            if self.target.is_some() && self.limit > 0 {
                top += action(
                    ui,
                    cx,
                    x,
                    top,
                    w,
                    "summary",
                    "sparkles",
                    &tr("desk.summary"),
                );
            }
        } else {
            top += hint(ui, cx, x, top, w, &tr("work.loading"), false);
        }
        if self.rows.is_empty() {
            top += hint(ui, cx, x, top, w, &tr("desk.empty"), false);
        }
        for row in &self.rows[..self.limit] {
            top += separator(ui, cx, x, top, w);
            top += hint(ui, cx, x, top, w, &row.label, false);
            if !row.summary.is_empty() {
                top += hint(ui, cx, x, top, w, &row.summary, false);
            }
            let key = match row.bucket {
                StatusBucket::NeedsInput => "desk.approvals",
                StatusBucket::Failed => "desk.troubleshoot",
                _ => "sessions.actions.open",
            };
            top += action(
                ui,
                cx,
                x,
                top,
                w,
                &format!("open:{}", row.key),
                "message-square",
                &tr(key),
            );
            top += action(
                ui,
                cx,
                x,
                top,
                w,
                &format!("review:{}", row.key),
                "circle-check",
                &tr("work.review"),
            );
        }
        if self.fetching == 0 && self.limit > 0 {
            if self.limit < self.rows.len() {
                top += action(ui, cx, x, top, w, "more", "chevron-down", &tr("work.more"));
            }
            top += action(
                ui,
                cx,
                x,
                top,
                w,
                "seen",
                "circle-check",
                &tr_args("desk.ack", &[("count", &self.limit.to_string())]),
            );
        }
        top - y
    }
    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if let Some((action, key)) = id.split_once(':')
            && let Some(row) = self.rows[..self.limit].iter().find(|r| r.key == key)
        {
            if session_owner(&ops.state, &row.target).is_none() {
                ops.toast(tr("work.unavailable"), true);
            } else if action == "review" {
                desk::launch(ops, row.target.clone(), "review");
            } else if action == "open" {
                navigate(ops, row.target.clone(), false);
            }
        } else if self.fetching == 0 {
            match id {
                "seen" => {
                    let mut seen = read(&ops.state, SEEN);
                    acknowledge(&mut seen, &self.rows[..self.limit]);
                    store(&ops.core, SEEN, seen);
                    return SheetFlow::Close;
                }
                "more" => {
                    self.limit = (self.limit + BATCH).min(self.rows.len());
                    self.load(ops);
                }
                "refresh" | "toggle" => {
                    if id == "toggle" {
                        self.since_leave = !self.since_leave;
                    }
                    if !self.collect(ops) {
                        ops.toast(tr("work.unavailable"), true);
                        return SheetFlow::Close;
                    }
                }
                "summary" => {
                    self.draft(ops);
                    return SheetFlow::Close;
                }
                _ => (),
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
        if let Some(row) = tag
            .strip_prefix("tail:")
            .and_then(|v| v.parse::<usize>().ok())
            .and_then(|i| self.rows.get_mut(i))
        {
            if let Ok(payload) = result
                && payload["agentId"].as_str() == row.target.id.as_deref()
                && session_owner(&ops.state, &row.target).is_some()
                && payload["entries"].is_array()
            {
                self.partial |= excerpt(row, payload, &mut self.files);
            } else {
                self.partial = true;
            }
            self.fetching -= 1;
            self.load(ops);
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event() -> Change {
        Change {
            key: "1:ab".into(),
            target: PanelTarget::agent("a", "dir", "/repo", "b", ""),
            label: "task".into(),
            bucket: StatusBucket::Attention,
            before: 1000,
            through: 3000,
            summary: String::new(),
        }
    }
    #[test]
    fn earlier_answer_private_events_and_newer_updates_are_not_in_the_brief() {
        let mut row = event();
        let mut files = HashSet::new();
        let payload = json!({"entries":[
            {"timestamp":"1970-01-01T00:00:01Z","item":{"type":"assistant_message","text":"old"}},
            {"timestamp":"1970-01-01T00:00:02Z","item":{"type":"assistant_message","text":"finished"}},
            {"timestamp":"1970-01-01T00:00:02Z","item":{"type":"reasoning","text":"secret"}},
            {"timestamp":"1970-01-01T00:00:02Z","item":{"type":"tool_call","status":"completed","detail":{"type":"edit","filePath":"/repo/a"},"metadata":{"additionalEditPaths":["a","b"]}}},
            {"timestamp":"1970-01-01T00:00:03Z","item":{"type":"tool_call","status":"failed","detail":{"type":"write","filePath":"failed"}}},
            {"timestamp":"1970-01-01T00:00:04Z","item":{"type":"assistant_message","text":"unseen"}}]});
        assert!(!excerpt(&mut row, &payload, &mut files));
        assert_eq!(row.summary, "finished");
        assert_eq!(files.len(), 2);
        let mut marks = Stamps::from([("1:ab".into(), 3500), ("2:ab".into(), 4000)]);
        acknowledge(&mut marks, &[row]);
        assert_eq!(marks["1:ab"], 3500);
        assert_eq!(marks["2:ab"], 4000);
    }
}
