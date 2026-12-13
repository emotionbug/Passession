use super::{Body, GROUPS, Impact, PAGE, Page, clean, independent, j, tr, tr_args};
use makepad_widgets::Scope;
use serde_json::Value;

pub(super) fn failure_status(row: &Value) -> String {
    let status = row["exit"].as_i64().map_or_else(
        || tr("jobHistory.failed"),
        |code| tr_args("jobHistory.exitCode", &[("code", &code.to_string())]),
    );
    let time = clean(j::text(row, "time"));
    format!(
        "{time} · {status}{}",
        if row["partial"] == true {
            format!("\n{}", tr("impact.clipped"))
        } else {
            String::new()
        }
    )
}

pub(super) fn pages(b: &mut Body, offset: usize, total: usize) {
    if offset > 0 {
        b.action("previous", "chevron-left", &tr("impact.previous"));
    }
    if offset + PAGE < total {
        b.action("next", "chevron-right", &tr("impact.next"));
    }
}

impl Impact {
    fn scope(&mut self, b: &mut Body, scope: &mut Scope) {
        b.action("failures", "file-text", &tr("impact.failures"));
        b.divider();
        b.note(&tr("impact.hint"), false);
        b.field(scope, &mut self.path, &tr("impact.path"), false);
        b.action("files", "search", &tr("impact.search"));
        if !self.paths.is_null() {
            let files = j::array(&self.paths, "paths");
            for (i, path) in files.iter().enumerate().skip(self.offset).take(PAGE) {
                b.action(
                    &format!("path:{i}"),
                    "file-text",
                    path.as_str().unwrap_or_default(),
                );
            }
            if files.is_empty() {
                b.note(&tr("impact.noFiles"), false);
            }
            pages(b, self.offset, files.len());
            if self.paths["partial"] == true {
                b.note(&tr("impact.refine"), false);
            }
        }
        b.field(scope, &mut self.symbol, &tr("impact.symbol"), false);
        if self.lsp {
            b.action("lsp", "waypoints", &tr("symbols.fromImpact"));
        }
        if !self.path.text().trim().is_empty() && self.source.is_null() {
            b.action("symbols", "list", &tr("impact.symbols"));
        } else {
            b.action("analyze", "search", &tr("impact.analyze"));
        }
        if !self.source.is_null() {
            b.action("symbols", "refresh-cw", &tr("impact.reload"));
            let symbols = j::array(&self.source, "symbols");
            b.note(
                &tr(if symbols.is_empty() {
                    "impact.noSymbols"
                } else {
                    "impact.pick"
                }),
                false,
            );
            for (i, symbol) in symbols.iter().enumerate().skip(self.offset).take(PAGE) {
                let label = format!("{} · L{}", j::text(symbol, "name"), symbol["line"]);
                b.action(&format!("symbol:{i}"), "search", &label);
            }
            pages(b, self.offset, symbols.len());
            if self.source["partial"] == true {
                b.note(&tr("impact.moreSymbols"), false);
            }
        }
    }

    fn results(&self, b: &mut Body) {
        let report = &self.report;
        let path = j::text(report, "path");
        let symbol = j::text(report, "symbol");
        if !path.is_empty() {
            b.action(
                "origin",
                "file-text",
                &format!("{path}:{}  {symbol}", report["line"]),
            );
        } else {
            b.note(symbol, false);
        }
        b.note(
            &tr_args(
                "impact.coverage",
                &[("count", &report["scanned"].to_string())],
            ),
            false,
        );
        if report["partial"] == true {
            b.note(&tr("impact.partial"), true);
        }
        if self.lsp {
            b.action("lsp", "waypoints", &tr("symbols.fromImpact"));
        }
        b.action("review", "bot", &tr("impact.review"));
        b.action("analyze", "refresh-cw", &tr("impact.analyze"));
        b.action("checks", "check", &tr("desk.checks"));
        b.divider();
        for (i, group) in GROUPS.iter().enumerate() {
            let label = format!(
                "{} · {}",
                tr(&format!("impact.{group}")),
                j::array(report, group).len()
            );
            b.action(
                &format!("group:{i}"),
                if i == self.group { "check" } else { "list" },
                &label,
            );
        }
        let rows = j::array(report, GROUPS[self.group]);
        if rows.is_empty() {
            b.note(&tr("impact.empty"), false);
        }
        for (i, row) in rows.iter().enumerate().skip(self.offset).take(PAGE) {
            let mut label = format!("{}:{}\n", j::text(row, "path"), row["line"]);
            if let Some(caller) = row["caller"].as_str() {
                label.push_str(caller);
                label.push_str(" → ");
            }
            label.push_str(j::text(row, "symbol"));
            b.action(&format!("site:{i}"), "file-text", &label);
        }
        pages(b, self.offset, rows.len());
        b.divider();
        b.note(&tr("impact.sessions"), false);
        for (i, s) in j::array(report, "sessions").iter().enumerate() {
            b.action(
                &format!("session:{i}"),
                "bot",
                &format!("{} · {}", clean(j::text(s, "title")), j::text(s, "path")),
            );
        }
        if j::array(report, "sessions").is_empty() {
            b.note(&tr("impact.empty"), false);
        }
    }

    fn errors(&self, b: &mut Body) {
        b.action("paste", "file-text", &tr("impact.paste"));
        b.action("releases", "activity", &tr("impact.ci"));
        b.action("checks", "check", &tr("desk.checks"));
        b.divider();
        b.note(&tr("impact.selectHint"), false);
        for (i, tab) in self.terminals.iter().enumerate() {
            let title = tab
                .title
                .as_deref()
                .or(tab.id.as_deref())
                .unwrap_or_default();
            b.action(
                &format!("terminal:{i}"),
                "terminal",
                &format!("{} · {}", tr("impact.openTerminal"), clean(title)),
            );
        }
        b.divider();
        b.action("failures", "refresh-cw", &tr("impact.recent"));
        let failures = j::array(&self.failures, "failures");
        if !self.failures.is_null() && failures.is_empty() {
            b.note(&tr("impact.noFailures"), false);
        }
        for (i, failure) in failures.iter().enumerate() {
            b.action(
                &format!("failure:{i}"),
                "terminal",
                &format!(
                    "{}\n{}",
                    failure_status(failure),
                    clean(j::text(failure, "command"))
                ),
            );
        }
    }

    fn models(&mut self, b: &mut Body, scope: &mut Scope) {
        b.field(
            scope,
            &mut self.filter,
            &tr("modelSelector.searchAllPlaceholder"),
            false,
        );
        let mut matches = self.picker.choices.iter().enumerate().filter(|(_, c)| {
            self.query.is_empty()
                || [&c.provider_label, &c.label, &c.model]
                    .iter()
                    .any(|v| v.to_lowercase().contains(&self.query))
        });
        let mut any = false;
        for (i, c) in matches.by_ref().take(30) {
            any = true;
            b.action(
                &self.picker.row_id(i),
                if self.picker.selected == Some(i) {
                    "check"
                } else {
                    "bot"
                },
                &format!("{} · {} · {}", c.provider_label, c.label, c.model),
            );
        }
        if !any {
            b.note(&tr("handoff.noModels"), false);
        } else if matches.next().is_some() {
            b.note(&tr("handoff.searchMore"), false);
        }
    }

    fn draft(&mut self, b: &mut Body, scope: &mut Scope) {
        let review = self.page == Page::Review;
        if review {
            b.note(&tr("impact.reviewHint"), false);
            b.note(
                &format!(
                    "{} · {}",
                    j::text(&self.report, "path"),
                    j::text(&self.report, "symbol")
                ),
                false,
            );
            b.field(scope, &mut self.goal, &tr("impact.goal"), true);
        } else {
            b.note(&tr("impact.saveHint"), false);
            b.field(scope, &mut self.title, &tr("impact.title"), false);
            b.field(scope, &mut self.steps, &tr("impact.steps"), true);
            b.field(scope, &mut self.evidence, &tr("impact.evidence"), true);
        }
        if self.pending.is_some() {
            return;
        }
        if !self.picker.choices.is_empty() {
            let label = self
                .picker
                .current()
                .map(|c| format!("{} · {}", c.provider_label, c.model))
                .unwrap_or_else(|| tr("impact.model"));
            b.action("choose", "bot", &label);
            if let Some(choice) = self.picker.current() {
                if review && independent(std::slice::from_ref(choice), &self.source_model).is_none()
                {
                    b.note(&tr("reviewCenter.noAlternate"), false);
                }
                if review {
                    b.action("draft", "file-text", &tr("impact.draft"));
                } else {
                    b.action("save", "check", &tr("impact.save"));
                }
            }
        } else if self.error.is_none() {
            b.note(&tr("handoff.noModels"), true);
        }
        b.action("catalog", "refresh-cw", &tr("impact.refreshModels"));
        if !review {
            b.action("missions", "list", &tr("desk.missions"));
        }
    }

    pub(super) fn draw_page(&mut self, b: &mut Body, scope: &mut Scope) {
        b.note(&self.location, false);
        if let Some(error) = &self.error {
            b.note(error, true);
        }
        if self.pending.is_some() {
            b.note(&tr("work.loading"), false);
        }
        if self.choosing {
            return self.models(b, scope);
        }
        match self.page {
            Page::Scope => self.scope(b, scope),
            Page::Results => self.results(b),
            Page::Review | Page::Diagnosis => self.draft(b, scope),
            Page::Failures => self.errors(b),
            Page::Saved(id) => {
                b.note(&tr_args("impact.saved", &[("id", &id.to_string())]), false);
                b.action("missions", "list", &tr("desk.missions"));
            }
        }
    }
}
