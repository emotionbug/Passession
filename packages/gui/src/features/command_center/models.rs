//! Model search shares the composer's in-flight snapshot and selection rules.
//! A catalog belongs to one host/directory; activation belongs to one tab.

use psess_gui_core::CoreEvent;
use serde_json::{Value, json};

use super::results::{self, Icon, Kind, ResultRow, Run, Section};
use crate::common::{PanelTarget, UiContext, encode_component, tr};
use crate::features::composer::{agent_form, model_picks, service};
use crate::features::workspace::host;
use crate::features::workspace::rpc::{array_of, str_of, str_or};

#[derive(Default)]
pub(super) struct Catalog {
    server: String,
    cwd: String,
    request: Option<String>,
    providers: Vec<Value>,
    failed: bool,
}

pub(super) fn eligible(target: &PanelTarget) -> bool {
    matches!(target.kind.as_str(), "agent" | "draft")
        && !target.server_id.is_empty()
        && !target.cwd.is_empty()
        && target.data["paneHost"] != "sheet"
}

impl Catalog {
    fn request(&mut self, ctx: &UiContext) {
        self.failed = false;
        self.request = Some(service::with(|svc| {
            svc.request_providers(&ctx.core, &self.server, &self.cwd)
        }));
    }

    pub(super) fn sync(&mut self, ctx: &UiContext) {
        let Some(target) = ctx.layout.selected_target().filter(|t| eligible(t)) else {
            *self = Self::default();
            return;
        };
        if self.server != target.server_id || self.cwd != target.cwd {
            *self = Self {
                server: target.server_id.clone(),
                cwd: target.cwd.clone(),
                ..Self::default()
            };
            if host::host(&ctx.state, &self.server).is_some_and(|host| host.connected()) {
                self.request(ctx);
            } else {
                self.failed = true;
            }
        }
    }

    pub(super) fn handle(&mut self, ctx: &UiContext) -> bool {
        if self.server.is_empty() {
            return false;
        }
        let mut changed = false;
        for event in ctx.events.iter() {
            match event {
                CoreEvent::Connected { host_id, .. } | CoreEvent::Disconnected { host_id, .. }
                    if host_id == &self.server =>
                {
                    *self = Self::default();
                    return true;
                }
                CoreEvent::Response {
                    request_id, result, ..
                } if self.request.as_ref() == Some(request_id) => {
                    self.request = None;
                    match result {
                        Ok(payload)
                            if psess_gui_core::response_error(
                                payload,
                                "get_providers_snapshot_request",
                            )
                            .is_none() =>
                        {
                            self.providers = agent_form::provider_entries(payload);
                        }
                        _ => self.failed = true,
                    }
                    changed = true;
                }
                CoreEvent::HostEvent { host_id, event }
                    if host_id == &self.server && event["type"] == "providers_snapshot_update" =>
                {
                    let payload = &event["payload"];
                    if str_of(payload, "cwd").trim_end_matches('/')
                        != self.cwd.trim_end_matches('/')
                    {
                        continue;
                    }
                    if payload.get("entries").is_some() || payload.get("compactSnapshot").is_some()
                    {
                        // A push supersedes an older shared read; do not cancel other consumers.
                        self.request = None;
                        self.failed = false;
                        self.providers = agent_form::provider_entries(payload);
                    } else if self.request.is_none() {
                        self.request(ctx);
                    }
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    pub(super) fn loading(&self) -> bool {
        self.request.is_some()
    }

    pub(super) fn unavailable(&self) -> bool {
        self.failed || self.providers.is_empty()
    }

    pub(super) fn section(&self, ctx: &UiContext, query: &str) -> Option<Section> {
        let target = ctx.layout.selected_target().filter(|t| eligible(t))?;
        let provider = if target.kind == "agent" {
            let agent = host::host(&ctx.state, &target.server_id)?.agent(target.id.as_deref()?)?;
            if !agent["archivedAt"].is_null() {
                return None;
            }
            Some(agent["provider"].as_str()?)
        } else {
            None
        };
        Some(model_rows(&self.providers, provider, target, query))
    }
}

fn model_rows(
    providers: &[Value],
    provider: Option<&str>,
    target: &PanelTarget,
    query: &str,
) -> Section {
    let groups = model_picks::sections(providers, &Default::default(), provider).groups;
    let mut rows = Vec::new();
    let tab_key = target.key();
    let keywords = tr("shell.commandCenter.modelSearchKeywords");
    for group in groups {
        let provider = group.id();
        if provider.is_empty() {
            continue;
        }
        for model in &group.models {
            let id = str_of(model, "id");
            if id.is_empty() {
                continue;
            }
            let title = str_or(model, "label", id);
            let fields = [title, id, group.label(), provider];
            let score = if query.trim().is_empty() {
                None
            } else if let Some(score) = results::score_fields(query, &fields, &[]) {
                Some(score)
            } else {
                let mut all = fields.to_vec();
                all.extend([keywords.as_str(), "models", "모델"]);
                all.extend(array_of(model, "aliases").iter().filter_map(Value::as_str));
                let Some(matched) = super::matching::score_text_fields(query, &all, false) else {
                    continue;
                };
                Some(results::Score {
                    field_rank: 1,
                    matched,
                })
            };
            let mut row = ResultRow::new(
                format!(
                    "model:{tab_key}:{}/{}",
                    encode_component(provider),
                    encode_component(id)
                ),
                Kind::Action,
                title,
                Run::Command(
                    "command-center.model".into(),
                    json!({"tabKey":tab_key, "cwd":target.cwd, "provider":provider, "model":id}),
                ),
            );
            row.subtitle =
                results::join_subtitle(&[Some(group.label()), (title != id).then_some(id)]);
            row.icon = Icon::Provider {
                provider: provider.to_owned(),
                bucket: None,
            };
            row.score = score;
            rows.push(row);
        }
    }
    if !query.trim().is_empty() {
        rows.sort_by(|a, b| results::compare(&a.score.unwrap(), &b.score.unwrap()));
    }
    Section {
        id: "models".into(),
        band: 0,
        rank: 2,
        title: Some(tr("modelSelector.selectModel")),
        score: rows.first().and_then(|row| row.score),
        results: rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_search_cannot_select_another_provider_or_an_unavailable_model() {
        let providers = [
            json!({"provider":"omp","label":"OMP","models":[
                {"id":"a/one","label":"Alpha","aliases":["preferred"]},
                {"id":"a/two","isSelectable":false}]}),
            json!({"provider":"codex","models":[{"id":"a/one"}]}),
            json!({"provider":"disabled","enabled":false,"models":[{"id":"a/one"}]}),
        ];
        let target = PanelTarget::agent("remote", "workspace", "/repo", "agent", "Test");
        let matches = model_rows(&providers, Some("omp"), &target, "");
        let [row] = matches.results.as_slice() else {
            panic!("only one model is selectable")
        };
        let Run::Command(_, args) = &row.run else {
            panic!("expected model selection")
        };
        assert_eq!(args["tabKey"], target.key());
        assert_eq!(args["provider"], "omp");
        assert_eq!(args["model"], "a/one");
        let draft = PanelTarget::new("draft", "remote", "workspace", "/repo").with_id("draft");
        let matches = model_rows(&providers, None, &draft, "a/one");
        assert_eq!(matches.results.len(), 2);
        assert_ne!(matches.results[0].id, matches.results[1].id);
        let matches = model_rows(&providers, None, &draft, "model preferred");
        assert_eq!(matches.results[0].title, "Alpha");
    }
}
