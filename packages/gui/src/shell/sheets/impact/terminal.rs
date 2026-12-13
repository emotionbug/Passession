//! A terminal belongs to a directory, not to the last focused agent.
use super::{
    Body, PAGE, PanelTarget, PsessShell, Sheet, SheetFlow, SheetOps, Ui, UiContext, clean, desk,
    inbox, j, open_error, tr,
};
use crate::shell::{ShellRegion, hosts};
use makepad_widgets::{Cx, Cx2d, Scope};
use serde_json::Value;

struct Recipient {
    terminal: PanelTarget,
    project: String,
    excerpt: String,
    choices: Vec<(String, String)>,
    offset: usize,
}

fn candidate(tab: &PanelTarget, agent: &Value) -> bool {
    let cwd = j::text(agent, "cwd");
    let cwd = if cwd.is_empty() {
        j::text(&agent["project"]["checkout"], "cwd")
    } else {
        cwd
    };
    agent["internal"] != true
        && !hosts::is_archived(agent)
        && !j::text(agent, "id").is_empty()
        && j::text(agent, "workspaceId") == tab.workspace_id
        && !cwd.is_empty()
        && cwd == tab.cwd
}

pub(crate) fn open_terminal(
    shell: &mut PsessShell,
    cx: &mut Cx,
    ui: &mut UiContext,
    terminal: PanelTarget,
    excerpt: String,
) {
    let Some(host) = inbox::live_host(&ui.state, &terminal.server_id)
        .filter(|h| terminal.kind == "terminal" && h.supports("agentStudio"))
    else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let Some(project) = desk::project(host, &terminal) else {
        ui.toast(tr("work.unavailable"), true);
        return;
    };
    let choices: Vec<_> = host
        .agents()
        .filter(|a| candidate(&terminal, a))
        .map(|a| {
            let id = j::text(a, "id");
            let title = j::text(a, "title");
            (
                id.to_owned(),
                format!(
                    "{} · {}",
                    j::text(a, "provider"),
                    clean(if title.is_empty() { id } else { title })
                ),
            )
        })
        .collect();
    if choices.is_empty() {
        ui.toast(tr("impact.noSession"), true);
        return;
    }
    shell.data.overlays.open_sheet(Box::new(Recipient {
        terminal,
        project: project.to_owned(),
        excerpt,
        choices,
        offset: 0,
    }));
    shell.invalidate_region(cx, ShellRegion::Overlays);
}

impl Sheet for Recipient {
    fn title(&self) -> String {
        tr("impact.newCard")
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
        let mut b = Body {
            cx,
            ui,
            x,
            y,
            w,
            interactive,
        };
        b.note(
            &format!("{} · {}", self.terminal.server_id, self.terminal.cwd),
            false,
        );
        b.note(&tr("impact.session"), false);
        for (i, (_, title)) in self.choices.iter().enumerate().skip(self.offset).take(PAGE) {
            b.action(&format!("session:{i}"), "bot", title);
        }
        super::view::pages(&mut b, self.offset, self.choices.len());
        b.y - y
    }
    fn click(&mut self, _: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if id == "previous" {
            self.offset = self.offset.saturating_sub(PAGE);
        } else if id == "next" {
            self.offset += PAGE;
        } else if let Some((id, _)) = id
            .strip_prefix("session:")
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|i| self.choices.get(i))
        {
            let Some(target) =
                inbox::session(&ops.state, &self.terminal.server_id, id).filter(|t| {
                    t.workspace_id == self.terminal.workspace_id
                        && t.cwd == self.terminal.cwd
                        && inbox::session_owner(&ops.state, t).is_some_and(|(host, _)| {
                            desk::project(host, t) == Some(self.project.as_str())
                        })
                })
            else {
                ops.toast(tr("work.unavailable"), true);
                return SheetFlow::Stay;
            };
            let title = self
                .terminal
                .title
                .as_deref()
                .or(self.terminal.id.as_deref())
                .unwrap_or_default();
            let excerpt = format!(
                "{} · {title}\n{}",
                tr("impact.terminalSource"),
                self.excerpt
            );
            ops.run(move |shell, cx, ui| open_error(shell, cx, ui, target, excerpt));
            return SheetFlow::Close;
        }
        SheetFlow::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn impact_terminal_picker_excludes_neighbor_directories_and_internal_workers() {
        let tab = PanelTarget::new("terminal", "host", "workspace", "/project");
        let mut agent = json!({"id":"s","workspaceId":"workspace","cwd":"/project"});
        assert!(candidate(&tab, &agent));
        agent["cwd"] = json!("/project-other");
        assert!(!candidate(&tab, &agent));
        agent["cwd"] = json!("/project");
        agent["internal"] = json!(true);
        assert!(!candidate(&tab, &agent));
        agent["internal"] = json!(false);
        agent["workspaceId"] = json!("neighbor");
        assert!(!candidate(&tab, &agent));
    }
}
