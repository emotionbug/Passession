//! Point-in-time context and wall-time inspection. The only provider operation
//! is an explicit, confirmed /compact sent through the normal operator channel.

use makepad_widgets::*;
use paseo_gui_core::CoreError;
use serde_json::{Value, json};

use super::inbox::session_owner;
use super::{ConfirmSheet, Sheet, SheetFlow, SheetOps, action_label, apply_ops, desk, separator};
use crate::common::{
    PanelTarget, UiContext, json as j,
    paint::{Font, rect},
    tr, tr_args,
};
use crate::features::timeline::format;
use crate::shell::{PaseoShell, response_message, ui::Ui};

pub(crate) fn open(shell: &mut PaseoShell, cx: &mut Cx, ui: &mut UiContext, target: PanelTarget) {
    let mut ops = SheetOps::new(ui);
    let mut sheet = Inspector {
        target,
        data: Value::Null,
        pending: false,
        error: None,
        confirmation: None,
        expanded: [false; 5],
    };
    sheet.load(&mut ops);
    let id = shell.data.overlays.open_sheet(Box::new(sheet));
    apply_ops(shell, cx, ui, ops, Some(id));
}

const SECTIONS: [&str; 5] = ["turns", "composition", "tools", "compactions", "time"];

struct Inspector {
    target: PanelTarget,
    data: Value,
    pending: bool,
    error: Option<String>,
    confirmation: Option<Value>,
    expanded: [bool; 5],
}

fn compact_identity(agent: &Value) -> Option<Value> {
    let handle = &agent["persistence"];
    if agent["status"] == "running"
        || agent["status"] == "initializing"
        || agent["activeTurn"].is_object()
        || !j::array(agent, "pendingPermissions").is_empty()
        || agent["providerUnavailable"] == true
        || !handle["sessionId"].is_string()
        || !agent["provider"].is_string()
    {
        return None;
    }
    Some(
        json!({"provider":agent["provider"],"sessionId":handle["sessionId"],
        "nativeHandle":handle["nativeHandle"]}),
    )
}

impl Inspector {
    fn load(&mut self, ops: &mut SheetOps) {
        self.error = None;
        self.pending = desk::request(
            ops,
            &self.target,
            "inspector",
            json!({"action":"inspect"}),
            "inspect",
        );
    }
}

impl Sheet for Inspector {
    fn title(&self) -> String {
        tr("desk.inspector")
    }

    fn max_width(&self) -> f64 {
        620.0
    }

    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        _: &mut Scope,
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
            enabled: interactive && !self.pending,
        };
        if let Some(error) = &self.error {
            body.text(error, Font::Regular, body.ui.p.danger);
        }
        if self.pending {
            body.note(&tr("work.loading"));
        } else {
            body.action("refresh", "refresh-cw", &tr("inspector.refresh"));
        }
        let data = &self.data;
        if data.is_object() {
            body.usage(data);
            body.chart(j::array(data, "turns"), "added", "inspector.chart");
            for (index, section) in SECTIONS.iter().enumerate() {
                body.divider();
                let expanded = self.expanded[index];
                let icon = if expanded {
                    "chevron-up"
                } else {
                    "chevron-down"
                };
                body.action(section, icon, &tr(&format!("inspector.sections.{section}")));
                if expanded {
                    match *section {
                        "turns" => body.turns(data),
                        "composition" => body.composition(data),
                        "tools" => body.tools(data),
                        "compactions" => body.compactions(data),
                        "time" => body.time(&data["time"]),
                        _ => unreachable!(),
                    }
                }
            }
            body.divider();
            if data["omp"] == true {
                body.action("compact", "layers", &tr("inspector.compact"));
            }
        }
        body.action("handoff", "arrow-right", &tr("work.handoff"));
        body.action("profiles", "sliders-horizontal", &tr("desk.profiles"));
        body.y - y
    }

    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.pending {
            return SheetFlow::Stay;
        }
        if let Some(index) = SECTIONS.iter().position(|s| *s == id) {
            self.expanded[index] = !self.expanded[index];
            return SheetFlow::Stay;
        }
        match id {
            "refresh" => self.load(ops),
            "handoff" => desk::launch(ops, self.target.clone(), "handoff"),
            "profiles" => desk::launch(ops, self.target.clone(), "profiles"),
            "compact" if self.data["omp"] == true => {
                self.confirmation = session_owner(&ops.state, &self.target)
                    .and_then(|(_, agent)| compact_identity(agent));
                if self.confirmation.is_none() {
                    ops.toast(tr("inspector.busy"), true);
                    return SheetFlow::Stay;
                }
                return SheetFlow::Push(Box::new(ConfirmSheet::new(
                    ops,
                    &tr("inspector.compact"),
                    &tr("inspector.confirm"),
                    &tr("inspector.compact"),
                    true,
                    "compact",
                )));
            }
            _ => {}
        }
        SheetFlow::Stay
    }

    fn on_deliver(
        &mut self,
        _: &mut Cx,
        tag: &str,
        answer: &Value,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        let Some(expected) = self.confirmation.take() else {
            return SheetFlow::Stay;
        };
        if tag != "compact" || answer != true || self.pending {
            return SheetFlow::Stay;
        }
        let current =
            session_owner(&ops.state, &self.target).and_then(|(_, agent)| compact_identity(agent));
        if current.as_ref() != Some(&expected) {
            ops.toast(tr("work.unavailable"), true);
            return SheetFlow::Stay;
        }
        self.error = None;
        self.pending = true;
        ops.request(
            &self.target.server_id,
            json!({"type":"send_agent_message_request","agentId":self.target.id,
                "text":"/compact","messageId":uuid::Uuid::new_v4().to_string(),
                "unarchive":false,"expectedPersistence":expected,"activeTurnBehavior":"steer"}),
            "send_agent_message_response",
            "compact",
        );
        SheetFlow::Stay
    }

    fn on_response(
        &mut self,
        _: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        self.pending = false;
        if tag == "compact" {
            if let Some(error) = response_message(result) {
                self.error = Some(error);
            } else if session_owner(&ops.state, &self.target).is_some()
                && result.as_ref().is_ok_and(|body| {
                    body["agentId"].as_str() == self.target.id.as_deref()
                        && body["accepted"] == true
                })
            {
                ops.toast(tr("inspector.submitted"), false);
                self.expanded[3] = true;
                self.load(ops);
            } else {
                self.error = Some(tr("work.unavailable"));
            }
        } else {
            match desk::result(ops, &self.target, result) {
                Ok(data) => self.data = data.clone(),
                Err(error) => {
                    self.data = Value::Null;
                    self.error = Some(error);
                }
            }
        }
        SheetFlow::Stay
    }
}

fn number(value: &Value) -> String {
    value
        .as_u64()
        .map_or_else(|| tr("inspector.unknown"), |n| n.to_string())
}

fn duration(value: &Value) -> String {
    match value.as_i64() {
        Some(ms @ 1..=999) => tr_args("inspector.ms", &[("value", &ms.to_string())]),
        Some(ms) => format::duration(ms),
        None => tr("inspector.unknown"),
    }
}

struct Body<'a, 'b, 'cx, 'ui> {
    cx: &'a mut Cx2d<'b, 'cx>,
    ui: &'a mut Ui<'ui>,
    x: f64,
    y: f64,
    w: f64,
    enabled: bool,
}

impl Body<'_, '_, '_, '_> {
    fn text(&mut self, text: &str, font: Font, color: Vec4) {
        let spec = self.ui.spec(font, 14.0, color);
        let size = self.ui.painter.paragraph(
            self.cx,
            dvec2(self.x + 12.0, self.y + 4.0),
            (self.w - 24.0).max(1.0),
            spec,
            text,
        );
        self.y += size.y + 8.0;
    }

    fn title(&mut self, text: &str) {
        self.text(text, Font::Medium, self.ui.p.foreground);
    }

    fn note(&mut self, text: &str) {
        self.text(text, Font::Regular, self.ui.p.muted);
    }

    fn divider(&mut self) {
        self.y += separator(self.ui, self.cx, self.x, self.y, self.w);
    }

    fn action(&mut self, id: &str, icon: &str, label: &str) {
        self.y += action_label(
            self.ui,
            self.cx,
            rect(self.x, self.y, self.w, 0.0),
            self.enabled.then_some(id),
            label,
            Some(icon),
            false,
            None,
        )
        .size
        .y;
    }

    fn bar(&mut self, share: f64) {
        let width = (self.w - 24.0).max(1.0);
        let track = rect(self.x + 12.0, self.y, width, 6.0);
        self.ui.fill(self.cx, track, self.ui.p.surface3, 3.0);
        if share > 0.0 {
            let fill = rect(self.x + 12.0, self.y, width * share.min(1.0), 6.0);
            self.ui.fill(self.cx, fill, self.ui.p.accent, 3.0);
        }
        self.y += 12.0;
    }

    fn usage(&mut self, data: &Value) {
        let usage = &data["usage"];
        let used = &usage["contextWindowUsedTokens"];
        let max = &usage["contextWindowMaxTokens"];
        self.title(&tr_args(
            "contextWindow.tokens",
            &[("used", &number(used)), ("max", &number(max))],
        ));
        if let (Some(n), Some(cap)) = (used.as_f64(), max.as_f64().filter(|v| *v > 0.0)) {
            let share = n / cap;
            self.bar(share);
            self.note(&tr_args(
                "contextWindow.used",
                &[("percentage", &format!("{:.1}", share * 100.0))],
            ));
        }
        self.title(&tr_args(
            "inspector.counts",
            &[
                ("input", &number(&usage["inputTokens"])),
                ("output", &number(&usage["outputTokens"])),
                ("cache", &number(&usage["cachedInputTokens"])),
            ],
        ));
        self.note(&tr(&format!("inspector.scope.{}", j::text(data, "scope"))));
        self.note(&tr_args(
            "inspector.rows",
            &[("rows", &number(&data["rows"]))],
        ));
        if data["older"] == true {
            self.note(&tr("inspector.older"));
        }
        if data["unverified"] == true {
            self.note(&tr("inspector.unverified"));
        }
    }

    fn chart(&mut self, turns: &[Value], field: &str, title: &str) {
        let peak = turns
            .iter()
            .filter_map(|row| row[field].as_u64())
            .max()
            .unwrap_or(0);
        if peak == 0 {
            return;
        }
        self.title(&tr_args(title, &[("peak", &peak.to_string())]));
        let width = (self.w - 24.0).max(1.0);
        let step = width / turns.len() as f64;
        for (index, row) in turns.iter().rev().enumerate() {
            let h = row[field].as_f64().unwrap_or(0.0) * 52.0 / peak as f64;
            let x = self.x + 12.0 + step * index as f64;
            let bar = (step * 0.75).min(28.0);
            if h > 0.0 {
                self.ui.fill(
                    self.cx,
                    rect(x + (step - bar) * 0.5, self.y + 52.0 - h, bar, h),
                    self.ui.p.accent,
                    1.0,
                );
            }
        }
        self.ui.painter.hline(
            self.cx,
            self.x + 12.0,
            self.y + 52.0,
            width,
            self.ui.p.border,
        );
        self.y += 58.0;
    }

    fn turns(&mut self, data: &Value) {
        self.note(&tr("inspector.grouping"));
        let turns = j::array(data, "turns");
        if turns.is_empty() {
            self.note(&tr("inspector.none"));
        }
        self.chart(turns, "used", "inspector.reported");
        for turn in turns {
            self.title(&tr_args(
                "inspector.turn",
                &[
                    ("seq", &number(&turn["seq"])),
                    ("added", &number(&turn["added"])),
                    ("used", &number(&turn["used"])),
                    ("span", &duration(&turn["span"])),
                ],
            ));
            if ["input", "output", "cache"]
                .iter()
                .any(|&key| turn[key].is_number())
            {
                self.note(&tr_args(
                    "inspector.counts",
                    &[
                        ("input", &number(&turn["input"])),
                        ("output", &number(&turn["output"])),
                        ("cache", &number(&turn["cache"])),
                    ],
                ));
            }
        }
    }

    fn composition(&mut self, data: &Value) {
        self.title(&tr_args(
            "inspector.overhead",
            &[("tokens", &number(&data["overhead"]))],
        ));
        self.note(&tr_args(
            "inspector.prompts",
            &[
                ("system", &number(&data["system"])),
                ("project", &number(&data["project"])),
                ("file", j::text(data, "instructionFile")),
            ],
        ));
        self.note(&tr_args(
            "inspector.schemas",
            &[
                ("tokens", &number(&data["schemas"])),
                ("count", &number(&data["schemaCount"])),
            ],
        ));
        self.note(&tr("inspector.configured"));
        self.title(&tr("inspector.retained"));
        let keys = ["conversation", "tools", "attachments"];
        let total: f64 = keys.iter().filter_map(|&key| data[key].as_f64()).sum();
        for key in keys {
            self.note(&tr_args(
                &format!("inspector.parts.{key}"),
                &[("tokens", &number(&data[key]))],
            ));
            if total > 0.0 {
                self.bar(data[key].as_f64().unwrap_or(0.0) / total);
            }
        }
        self.note(&tr_args(
            "inspector.attachments",
            &[
                ("files", &number(&data["files"])),
                ("images", &number(&data["images"])),
            ],
        ));
        self.note(&tr("inspector.method"));
    }

    fn tools(&mut self, data: &Value) {
        self.title(&tr("inspector.outputs"));
        let outputs = j::array(data, "outputs");
        if outputs.is_empty() {
            self.note(&tr("inspector.none"));
        }
        for row in outputs {
            let label = tr(&format!("inspector.kind.{}", j::text(row, "kind")));
            self.note(&tr_args(
                "inspector.output",
                &[
                    ("seq", &number(&row["seq"])),
                    ("kind", &label),
                    ("tokens", &number(&row["tokens"])),
                ],
            ));
        }
        self.title(&tr("inspector.repeated"));
        let reads = j::array(data, "repeated");
        if reads.is_empty() {
            self.note(&tr("inspector.none"));
        }
        for row in reads {
            let file = row["file"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| tr("inspector.hidden"));
            self.note(&tr_args(
                "inspector.read",
                &[
                    ("file", &file),
                    ("seq", &number(&row["seq"])),
                    ("count", &number(&row["count"])),
                    ("tokens", &number(&row["tokens"])),
                ],
            ));
        }
        self.note(&tr("inspector.toolScope"));
    }

    fn compactions(&mut self, data: &Value) {
        let markers = j::array(data, "compactions");
        if markers.is_empty() {
            self.note(&tr("inspector.none"));
            return;
        }
        for row in markers {
            let status = j::text(row, "status");
            let label = if status == "unknown" {
                tr("inspector.unknown")
            } else {
                tr(&format!("message.compaction.{status}"))
            };
            let at = row["time"]
                .as_i64()
                .map(format::message_timestamp)
                .unwrap_or_else(|| tr("inspector.unknown"));
            self.title(&tr_args(
                "inspector.marker",
                &[
                    ("seq", &number(&row["seq"])),
                    ("status", &label),
                    ("time", &at),
                ],
            ));
            self.note(&tr_args(
                "inspector.beforeAfter",
                &[
                    ("before", &number(&row["before"])),
                    ("after", &number(&row["after"])),
                ],
            ));
            if row["prior"].is_number() || row["next"].is_number() {
                self.note(&tr_args(
                    "inspector.nearby",
                    &[
                        ("prior", &number(&row["prior"])),
                        ("next", &number(&row["next"])),
                    ],
                ));
            }
        }
    }

    fn time(&mut self, time: &Value) {
        if time["measured"] == 0 {
            self.note(&tr_args(
                "inspector.noTiming",
                &[("span", &duration(&time["observed"]))],
            ));
            return;
        }
        self.title(&tr_args(
            "inspector.timed",
            &[("count", &number(&time["measured"]))],
        ));
        let fields = ["response", "tool", "build", "approval", "idle"];
        let total: f64 = fields.iter().filter_map(|&key| time[key].as_f64()).sum();
        for key in fields {
            self.note(&tr_args(
                &format!("inspector.time.{key}"),
                &[("duration", &duration(&time[key]))],
            ));
            if total > 0.0
                && let Some(ms) = time[key].as_f64()
            {
                self.bar(ms / total);
            }
        }
        self.note(&tr("inspector.elapsed"));
        if time["partial"] == true {
            self.note(&tr("inspector.partialTiming"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_requires_the_confirmed_idle_native_session() {
        let mut agent = json!({"provider":"omp","status":"idle","persistence":{
            "sessionId":"one","nativeHandle":"first","metadata":{"secret":"private"}}});
        let expected = compact_identity(&agent).unwrap();
        assert!(expected.get("metadata").is_none());
        agent["status"] = json!("running");
        assert!(compact_identity(&agent).is_none());
        agent["status"] = json!("idle");
        agent["persistence"]["nativeHandle"] = json!("second");
        assert_ne!(compact_identity(&agent).unwrap(), expected);
        agent["pendingPermissions"] = json!([{"id":"ask"}]);
        assert!(compact_identity(&agent).is_none());
    }
}
