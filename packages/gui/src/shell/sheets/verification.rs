//! One explicit destination per host. Commands and failures belong to that
//! destination; the GUI only joins outcomes from the current submission.
use super::{
    ConfirmSheet, Field, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk, hint, inbox,
};
use crate::common::{PanelTarget, UiContext, json as j, paint::rect, tr};
use crate::shell::{PsessShell, hosts, ui::Ui};
use makepad_widgets::*;
use psess_gui_core::CoreError;
use serde_json::{Value, json};
use std::collections::HashSet;

pub(super) fn open(shell: &mut PsessShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut ops = SheetOps::new(ui);
    let mut sheet = Verification {
        hosts: Vec::new(),
        choices: Vec::new(),
        page: 0,
        files: Field::new("", &tr("verification.files")).multiline(),
        repairs: 0,
        confirmation: None,
        poll: None,
        refresh: false,
        serial: 0,
    };
    sheet.add(&mut ops, target);
    let key = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(key));
}

const PAGE: usize = 6;
struct Destination {
    target: PanelTarget,
    name: String,
    commands: Field,
    info: Value,
    pending: Option<(String, &'static str)>,
    error: Option<String>,
    submitted: Option<String>,
    details: bool,
}

struct Verification {
    hosts: Vec<Destination>,
    choices: Vec<(PanelTarget, String)>,
    page: usize,
    files: Field,
    repairs: u8,
    confirmation: Option<Vec<Value>>,
    poll: Option<Timer>,
    refresh: bool,
    serial: u64,
}

fn lines(s: &str) -> Vec<&str> {
    s.lines().map(str::trim).filter(|s| !s.is_empty()).collect()
}

fn shared_commit<'a>(mut rows: impl Iterator<Item = &'a Value>) -> Option<&'a str> {
    let first = rows.next()?;
    let sha = first["sha"].as_str()?;
    (first["clean"] == true
        && matches!(sha.len(), 40 | 64)
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
        && rows.all(|r| r["clean"] == true && r["sha"] == sha))
    .then_some(sha)
}

fn diagnostic(message: &str) -> Option<String> {
    let key = match message {
        "Original edit was stopped or replaced" => "verification.parentChanged",
        "Queue or resolve unfinished mission cards before final checks" => "verification.pending",
        "Distributed verification requires clean checkouts at the same full commit" => {
            "verification.mismatch"
        }
        "Mission plan changed; review again" => "verification.planChanged",
        "Another edit started; review again"
        | "Work changed during verification"
        | "Edits resumed; not repairing" => "verification.newWork",
        "Verification changed; refresh before starting"
        | "Verification changed"
        | "Verification ended" => "verification.replaced",
        "Session removed" | "Session or directory changed" | "Directory removed" => {
            "desk.errors.reopen"
        }
        "Approved model changed" | "Provider catalog unavailable" => "desk.errors.model",
        "Repair stopped or replaced" | "Repair worker identity changed" => {
            "verification.workerChanged"
        }
        "Project repair policy changed" | "Project repair limit exceeded" => {
            "verification.limitChanged"
        }
        "Timed out waiting for edits" => "verification.expired",
        "Repair time limit exceeded" => "verification.workerExpired",
        _ => return None,
    };
    Some(tr(key))
}

fn verified(info: &Value, submitted: Option<&str>, sha: &str) -> bool {
    let run = &info["run"];
    submitted
        .is_some_and(|id| run["id"] == id && run["phase"] == "passed" && run["expectedSha"] == sha)
}

fn current(target: &PanelTarget, ops: &SheetOps, info: &Value) -> bool {
    inbox::session_owner(&ops.state, target).is_some_and(|(host, _)| {
        host.supports("agentStudio")
            && host.supports("agentDesk")
            && desk::project(host, target).is_some_and(|p| info.is_null() || info["projectId"] == p)
    })
}

impl Destination {
    fn send(
        &mut self,
        ops: &mut SheetOps,
        serial: &mut u64,
        action: &'static str,
        mut input: Value,
    ) {
        if self.pending.is_some() {
            return;
        }
        *serial += 1;
        let tag = format!("verify-{serial}");
        input["action"] = json!(action);
        self.error = None;
        if current(&self.target, ops, &self.info)
            && desk::request(ops, &self.target, "verification", input, &tag)
        {
            self.pending = Some((tag, action));
        } else {
            self.error = Some(tr("work.unavailable"));
        }
    }
    fn busy(&self) -> bool {
        self.info["run"]["active"] == true || self.info["otherBusy"] == true
    }
    fn limit(&self) -> u8 {
        if j::text(&self.info, "model").is_empty() {
            0
        } else {
            j::int(&self.info, "repairMax", 0).clamp(0, 3) as u8
        }
    }
    fn ready(&self) -> bool {
        self.pending.is_none()
            && !self.busy()
            && self.error.is_none()
            && self.info["approval"].is_string()
    }
    fn reply(
        &mut self,
        cx: &mut Cx,
        ops: &SheetOps,
        action: &str,
        response: &Result<Value, CoreError>,
    ) {
        let data = match desk::result(ops, &self.target, response) {
            Ok(v) if current(&self.target, ops, v) => v,
            Ok(_) => {
                self.error = Some(tr("work.unavailable"));
                return;
            }
            Err(e) => {
                self.error = Some(diagnostic(&e).unwrap_or(e));
                return;
            }
        };
        if action == "get" {
            if self.info.is_null() || self.commands.text().trim().is_empty() {
                let commands = j::array(data, "commands")
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n");
                self.commands.set_text(cx, &commands);
            }
            self.info = data.clone();
        } else {
            for key in ["previous", "otherBusy", "run"] {
                self.info[key] = data[key].clone();
            }
        }
        if action == "start" {
            self.submitted = data["run"]["id"].as_str().map(str::to_owned);
            self.details = true;
        } else if self
            .submitted
            .as_ref()
            .is_some_and(|id| data["run"]["id"] != *id)
        {
            self.submitted = None;
            self.error = Some(tr("verification.replaced"));
        }
    }
}

impl Verification {
    fn add(&mut self, ops: &mut SheetOps, target: PanelTarget) {
        let name = hosts::host(&ops.state, &target.server_id)
            .map(|h| h.display_label())
            .unwrap_or_else(|| target.server_id.clone());
        let mut h = Destination {
            target,
            name,
            commands: Field::new("", &tr("verification.commands")).multiline(),
            info: Value::Null,
            pending: None,
            error: None,
            submitted: None,
            details: false,
        };
        h.send(ops, &mut self.serial, "get", json!({}));
        self.hosts.push(h);
        self.repairs = 0;
        self.choices.clear();
        self.clear_batch();
    }
    fn clear_batch(&mut self) {
        for h in &mut self.hosts {
            h.submitted = None;
        }
    }
    fn select(&mut self, ops: &mut SheetOps) {
        self.page = 0;
        self.choices.clear();
        for host in hosts::hosts(&ops.state) {
            if !host.connected()
                || !host.supports("agentStudio")
                || !host.supports("agentDesk")
                || self
                    .hosts
                    .iter()
                    .any(|h| h.target.server_id == host.server_id())
            {
                continue;
            }
            let mut seen = HashSet::new();
            for a in host.agents() {
                let cwd = j::text(a, "cwd");
                if cwd.is_empty()
                    || hosts::is_archived(a)
                    || a["internal"] == true
                    || !seen.insert((j::text(a, "workspaceId"), cwd))
                {
                    continue;
                }
                if let Some(t) = inbox::session(&ops.state, host.server_id(), j::text(a, "id"))
                    && desk::project(host, &t).is_some()
                {
                    self.choices.push((
                        t,
                        format!("{} · {}\n{cwd}", host.display_label(), j::text(a, "title")),
                    ));
                }
            }
        }
        if self.choices.is_empty() {
            ops.toast(tr("verification.none"), false);
        }
    }
    fn preflight(&self, ops: &SheetOps) -> Result<(String, Vec<Value>), String> {
        let distributed = self.hosts.len() > 1;
        let sha = if distributed {
            Some(
                shared_commit(self.hosts.iter().map(|h| &h.info))
                    .ok_or_else(|| tr("verification.mismatch"))?,
            )
        } else {
            None
        };
        let mut summary = tr("verification.consent");
        if let Some(sha) = sha {
            summary.push_str(&format!("\n{sha}"));
        }
        let file_text = self.files.text();
        let files = if self.repairs == 0 {
            vec![]
        } else {
            lines(&file_text)
        };
        if self.repairs > 0
            && (distributed || self.repairs > self.hosts[0].limit() || files.is_empty())
        {
            return Err(tr("verification.files"));
        }
        let mut requests = Vec::with_capacity(self.hosts.len());
        for h in &self.hosts {
            if !h.ready() || !current(&h.target, ops, &h.info) {
                return Err(tr("work.unavailable"));
            }
            let body = h.commands.text();
            let commands = lines(&body);
            if commands.is_empty() || commands.len() > 12 || commands.iter().any(|c| c.len() > 512)
            {
                return Err(tr("verification.commands"));
            }
            summary.push_str(&format!(
                "\n\n{} · {} · {}\n{}\n{}",
                h.name,
                h.target.server_id,
                j::text(&h.info, "os"),
                h.target.cwd,
                commands.join("\n")
            ));
            if self.repairs > 0 {
                summary.push_str(&format!(
                    "\n{}: {} · {}\n{}",
                    tr("verification.repairs"),
                    self.repairs,
                    j::text(&h.info, "model"),
                    files.join("\n")
                ));
            }
            requests.push(json!({"projectId":h.info["projectId"],"approval":h.info["approval"],"expectedRun":h.info["previous"],
                "expectedSha":sha,"commands":commands,"repairs":self.repairs,"model":j::text(&h.info,"model"),"files":files,"confirmed":true}));
        }
        Ok((summary, requests))
    }
    fn schedule(&mut self, cx: &mut Cx) {
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
        if self
            .hosts
            .iter()
            .any(|h| h.busy() && h.pending.is_none() && h.error.is_none())
        {
            self.poll = Some(cx.start_timeout(2.0));
        }
    }
    fn locked(&self) -> bool {
        self.hosts.iter().any(|h| h.busy() || h.pending.is_some())
    }
}

impl Sheet for Verification {
    fn title(&self) -> String {
        tr("desk.verification")
    }
    fn max_width(&self) -> f64 {
        720.0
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
        macro_rules! note {
            ($label:expr,$error:expr) => {
                top += hint(ui, cx, x, top, w, $label, $error) + 4.0;
            };
        }
        macro_rules! row {
            ($enabled:expr,$id:expr,$icon:expr,$label:expr) => {
                top += action_label(
                    ui,
                    cx,
                    rect(x, top, w, 0.),
                    (interactive && $enabled).then_some($id),
                    $label,
                    Some($icon),
                    false,
                    None,
                )
                .size
                .y + 3.;
            };
        }
        if !self.choices.is_empty() {
            row!(true, "closePicker", "arrow-left", &tr("verification.back"));
            for (i, (_, name)) in self.choices.iter().enumerate().skip(self.page).take(PAGE) {
                row!(true, &format!("pick:{i}"), "plus", name);
            }
            if self.page > 0 {
                row!(true, "prev", "arrow-left", &tr("verification.prev"));
            }
            if self.page + PAGE < self.choices.len() {
                row!(true, "next", "arrow-right", &tr("verification.next"));
            }
            return top - y;
        }
        let distributed = self.hosts.len() > 1;
        let locked = self.locked();
        let mut ready = self.hosts.iter().all(Destination::ready);
        note!(&tr("verification.hint"), false);
        if distributed {
            if let Some(sha) = shared_commit(self.hosts.iter().map(|h| &h.info)) {
                if ready
                    && self
                        .hosts
                        .iter()
                        .all(|h| verified(&h.info, h.submitted.as_deref(), sha))
                {
                    note!(&tr("verification.allPassed"), false);
                }
                note!(&tr("verification.matrix"), false);
            } else {
                ready = false;
                if !locked {
                    note!(&tr("verification.mismatch"), true);
                }
            }
        }
        for (i, h) in self.hosts.iter_mut().enumerate() {
            let info = &h.info;
            let summary = format!(
                "{} · {} · {}\n{}",
                h.name,
                j::text(info, "os"),
                h.target.server_id,
                h.target.cwd
            );
            note!(&summary, false);
            if let Some(sha) = info["sha"].as_str() {
                note!(
                    &format!(
                        "{} · {}",
                        sha,
                        tr(if info["clean"] == true {
                            "verification.clean"
                        } else {
                            "verification.dirty"
                        })
                    ),
                    false
                );
            }
            if let Some(e) = &h.error {
                note!(e, true);
            }
            if h.pending.is_some() && !h.busy() {
                note!(&tr("work.loading"), false);
            }
            if info["otherBusy"] == true {
                note!(&tr("verification.other"), true);
            }
            let run = &info["run"];
            if run.is_object() {
                let phase = j::text(run, "phase");
                let icon = match phase {
                    "passed" => "circle-check",
                    "failed" | "stopFailed" | "interrupted" => "alert-triangle",
                    _ => "activity",
                };
                let label = format!(
                    "{} · {} · {}",
                    tr("verification.last"),
                    tr(&format!("verification.{phase}")),
                    j::text(run, "id").chars().take(8).collect::<String>()
                );
                row!(true, &format!("details:{i}"), icon, &label);
                if let Some(e) = run["reason"].as_str() {
                    note!(diagnostic(e).as_deref().unwrap_or(e), true);
                }
                if run["active"] == true && phase != "stopping" {
                    row!(
                        h.pending.is_none(),
                        &format!("stop:{i}"),
                        "square",
                        &tr("verification.stop")
                    );
                }
                if h.details || h.busy() {
                    if let Some(sha) = run["expectedSha"].as_str() {
                        note!(sha, false);
                    }
                    for (n, worker) in j::array(run, "workers").iter().enumerate() {
                        row!(
                            true,
                            &format!("worker:{i}:{n}"),
                            "bot",
                            &format!(
                                "{} {} · {}",
                                tr("verification.worker"),
                                n + 1,
                                j::text(worker, "id")
                            )
                        );
                    }
                    for (n, round) in j::array(run, "rounds").iter().enumerate().rev() {
                        note!(&format!("{} {}", tr("verification.round"), n + 1), false);
                        for (k, r) in j::array(round, "results").iter().enumerate() {
                            let failed = r["exitCode"] != 0 || r["status"] != "passed";
                            let line = format!(
                                "{} · {} · {}",
                                j::text(r, "command"),
                                super::checks::status(r),
                                r["exitCode"]
                                    .as_i64()
                                    .map_or_else(|| "—".to_owned(), |v| v.to_string())
                            );
                            note!(&line, failed);
                            if failed {
                                let output = j::text(r, "output");
                                note!(output, false);
                                row!(
                                    !output.is_empty(),
                                    &format!("diagnose:{i}:{n}:{k}"),
                                    "search",
                                    &tr("verification.diagnose")
                                );
                            }
                        }
                    }
                }
            }
            if !locked && !info.is_null() {
                for criterion in j::array(info, "finalChecks")
                    .iter()
                    .filter_map(Value::as_str)
                {
                    note!(
                        &format!("{}: {criterion}", tr("verification.advice")),
                        false
                    );
                }
                note!(&tr("verification.commands"), false);
                h.commands.draw(cx, scope, rect(x, top, w, 92.));
                top += 100.;
            }
            if i > 0 {
                row!(
                    !locked || (h.error.is_some() && h.pending.is_none()),
                    &format!("remove:{i}"),
                    "minus",
                    &tr("verification.remove")
                );
            }
        }
        if !locked {
            if !distributed {
                let h = &self.hosts[0];
                if h.limit() > 0 {
                    row!(
                        ready,
                        "repairs",
                        "settings-2",
                        &format!(
                            "{}: {} / {} · {}",
                            tr("verification.repairs"),
                            self.repairs,
                            h.limit(),
                            j::text(&h.info, "model")
                        )
                    );
                    if self.repairs > 0 {
                        note!(&tr("verification.scope"), false);
                        self.files.draw(cx, scope, rect(x, top, w, 82.));
                        top += 90.;
                    }
                } else {
                    note!(&tr("verification.disabled"), false);
                }
            }
            row!(
                ready,
                "run",
                "play",
                &tr(if distributed {
                    "verification.distribute"
                } else {
                    "verification.run"
                })
            );
            row!(true, "add", "plus", &tr("verification.add"));
        }
        row!(
            self.hosts.iter().all(|h| h.pending.is_none()),
            "refresh",
            "refresh-cw",
            &tr("verification.refresh")
        );
        row!(true, "missions", "columns-3", &desk::label("missions"));
        row!(true, "checks", "circle-check", &desk::label("checks"));
        row!(true, "changes", "git-pull-request", &desk::label("changes"));
        top - y
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        let mut pieces = id.split(':');
        let action = pieces.next().unwrap_or_default();
        let mut index = || {
            pieces
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(usize::MAX)
        };
        let i = index();
        let locked = self.locked();
        match action {
            "add" if !locked => self.select(ops),
            "prev" => self.page = self.page.saturating_sub(PAGE),
            "next" if self.page + PAGE < self.choices.len() => self.page += PAGE,
            "closePicker" => self.choices.clear(),
            "pick" if !locked && i < self.choices.len() => {
                let (t, _) = self.choices.swap_remove(i);
                if current(&t, ops, &Value::Null) {
                    self.add(ops, t);
                } else {
                    ops.toast(tr("work.unavailable"), true);
                }
            }
            "remove"
                if i > 0 && i < self.hosts.len() && (!locked || self.hosts[i].error.is_some()) =>
            {
                self.hosts.remove(i);
                self.clear_batch();
            }
            "refresh" => {
                for h in &mut self.hosts {
                    h.send(ops, &mut self.serial, "get", json!({}));
                }
            }
            "repairs" if !locked && self.hosts.len() == 1 => {
                self.repairs = (self.repairs + 1) % (self.hosts[0].limit() + 1)
            }
            "run" if !locked => match self.preflight(ops) {
                Err(e) => ops.toast(e, true),
                Ok((summary, payloads)) => {
                    self.confirmation = Some(payloads);
                    let title = tr("verification.run");
                    return SheetFlow::Push(Box::new(ConfirmSheet::new(
                        ops,
                        &title,
                        &summary,
                        &tr("verification.confirm"),
                        true,
                        "verify",
                    )));
                }
            },
            "missions" => desk::launch(ops, self.hosts[0].target.clone(), "missions"),
            "changes" => desk::launch(ops, self.hosts[0].target.clone(), "changes"),
            "checks" => desk::launch(ops, self.hosts[0].target.clone(), "checks"),
            _ => {
                if let Some(h) = self.hosts.get_mut(i) {
                    match action {
                        "details" => h.details = !h.details,
                        "stop" if h.info["run"]["active"] == true => {
                            let request = json!({"expectedRun":h.info["run"]["id"]});
                            h.send(ops, &mut self.serial, "stop", request);
                        }
                        "worker" => {
                            let worker = &h.info["run"]["workers"][index()];
                            if let Some(t) = inbox::session(
                                &ops.state,
                                &h.target.server_id,
                                j::text(worker, "id"),
                            ) && t.workspace_id == h.target.workspace_id
                                && t.cwd == h.target.cwd
                            {
                                inbox::navigate(ops, t, false);
                            } else {
                                ops.toast(tr("work.unavailable"), true);
                            }
                        }
                        "diagnose" if current(&h.target, ops, &h.info) => {
                            let row = &h.info["run"]["rounds"][index()]["results"][index()];
                            let excerpt =
                                format!("{}\n{}", j::text(row, "command"), j::text(row, "output"));
                            let t = h.target.clone();
                            ops.run(move |shell, cx, ui| {
                                super::impact::open_error(shell, cx, ui, t, excerpt)
                            });
                        }
                        _ => (),
                    }
                }
            }
        }
        SheetFlow::Stay
    }
    fn on_deliver(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        answer: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        let Some(requests) = self.confirmation.take() else {
            return SheetFlow::Stay;
        };
        if tag == "verify" && answer == true {
            if self.preflight(ops).is_ok_and(|(_, now)| now == requests) {
                self.clear_batch();
                for (h, request) in self.hosts.iter_mut().zip(requests) {
                    h.send(ops, &mut self.serial, "start", request);
                }
            } else {
                ops.toast(tr("work.unavailable"), true);
            }
        }
        SheetFlow::Stay
    }
    fn on_response(
        &mut self,
        cx: &mut Cx,
        tag: &str,
        response: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if let Some(h) = self
            .hosts
            .iter_mut()
            .find(|h| h.pending.as_ref().is_some_and(|(t, _)| t == tag))
        {
            let (_, action) = h.pending.take().unwrap();
            h.reply(cx, ops, action, response);
            if action == "get" {
                self.repairs = self.repairs.min(h.limit());
            }
            self.schedule(cx);
        }
        SheetFlow::Stay
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        if self.poll.is_some_and(|t| t.is_event(event).is_some()) {
            self.poll = None;
            self.refresh = true;
        }
        if !self.locked() && self.choices.is_empty() && self.confirmation.is_none() {
            for h in &mut self.hosts {
                if !h.info.is_null() {
                    h.commands.handle_event(cx, event, scope);
                }
            }
            if self.repairs > 0 {
                self.files.handle_event(cx, event, scope);
            }
        }
        SheetFlow::Stay
    }
    fn after_event(&mut self, _cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        if std::mem::take(&mut self.refresh) {
            for h in &mut self.hosts {
                if h.busy() && h.error.is_none() {
                    h.send(ops, &mut self.serial, "status", json!({}));
                }
            }
        }
        SheetFlow::Stay
    }
    fn closed(&mut self, cx: &mut Cx, _ops: &mut SheetOps) {
        if let Some(timer) = self.poll.take() {
            cx.stop_timer(timer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_partial_or_ambiguous_matrix() {
        let sha = "c".repeat(40);
        let a = json!({"sha":sha,"clean":true,"os":"macos"});
        let b = json!({"sha":sha,"clean":true,"os":"windows"});
        let info = json!({"run":{"id":"this","phase":"passed","expectedSha":sha}});
        assert!(verified(&info, Some("this"), &sha));
        assert!(!verified(&info, Some("previous"), &sha));
        assert!(!verified(&info, Some("this"), &"d".repeat(40)));
        assert_eq!(shared_commit([&a, &b].into_iter()), Some(sha.as_str()));
        for stale in [
            Value::Null,
            json!({"sha":sha,"clean":false}),
            json!({"sha":"d".repeat(40),"clean":true}),
        ] {
            assert!(shared_commit([&a, &stale, &b].into_iter()).is_none());
        }
    }
}
