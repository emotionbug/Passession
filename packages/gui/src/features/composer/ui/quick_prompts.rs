//! Quick prompts use the shell's anchored menu, compact sheet and prompt dialogs.

use super::panel::{ComposerPanel, Item};
use crate::common::overlay::{self, MenuEntry, MenuItem, SelectOption, SelectRequest};
use crate::common::{UiContext, UiEffect};
use crate::features::composer::agent_form::provider_entry;
use crate::features::composer::controller::Outputs;
use crate::features::composer::drafts::Draft;
use crate::features::composer::i18n::{t, t_args};
use crate::features::composer::json::{get, non_empty_list, non_empty_obj, s};
use crate::features::composer::suggestions::{
    QuickPrompt, Reply, command_name, project_preference, quick_prompt_text, saved_prompts,
};
use crate::features::workspace::host;
use makepad_widgets::Rect;
use serde_json::{Value, json};

struct Scope {
    draft_key: String,
    project_key: Option<String>,
}

pub(super) struct PendingQuickPrompt {
    pub(super) id: u64,
    scope: Scope,
    step: Step,
}

enum Step {
    Menu {
        provider: String,
        replies: &'static [Reply],
    },
    Command {
        provider: String,
    },
    NewLabel,
    NewText {
        label: String,
    },
    Rename {
        id: String,
    },
    EditText {
        id: String,
    },
    Remove {
        id: String,
    },
}

// Presence in the provider's actual catalog gates every shortcut. Keep arguments out
// of the hint and never present native controls that replace a session's identity.
const OMP_SHORTCUTS: &[(&str, &str, &str)] = &[
    ("queue", "", "quickPrompts.ompQueue"),
    ("compact", "", "quickPrompts.ompCompact"),
    ("follow-up", "", "quickPrompts.ompFollowUp"),
    ("todo", "help ", "quickPrompts.ompTodo"),
];

fn has_attachments(draft: &Value) -> bool {
    non_empty_list(get(draft, "attachments")) || non_empty_list(get(draft, "images"))
}

impl ComposerPanel {
    pub(super) fn reply_options(&self, draft: &Draft) -> &'static [Reply] {
        let ctl = self.ctl_ref();
        let Some(activity) = ctl.agent.reply_activity else {
            return &[];
        };
        if ctl.initialized
            && !ctl.is_draft()
            && !ctl.running()
            && !ctl.execution_blocked()
            && !ctl.agent.has_pending_permissions
            && !ctl.autocomplete.visible()
            && ctl.editor_text.is_empty()
            && draft.text().is_empty()
            && !has_attachments(&draft.fields)
            && !non_empty_obj(&draft.fields["pending"])
            && !non_empty_obj(&draft.fields["failedMessage"])
            && !non_empty_list(&draft.fields["queue"])
            && !ctl.sending()
            && !ctl.uploading()
        {
            return activity.replies();
        }
        &[]
    }

    pub(super) fn accept_reply(&mut self, reply: Reply) -> Option<Outputs> {
        if !self.reply_options(&self.ctl_ref().draft()).contains(&reply)
            || !self.input.text_ref().is_empty()
            || self.input.is_read_only()
        {
            return None;
        }
        Some(self.replace_quick_text(t(reply.keys().1)))
    }

    fn quick_scope(&self, ui: &UiContext) -> Scope {
        let ctl = self.ctl_ref();
        let target = &ctl.target;
        let project = host::host(&ui.state, &target.host_id).and_then(|host| {
            let project = host.workspace(&target.workspace_id).or_else(|| {
                if target.workspace_id.is_empty() && !target.cwd.is_empty() {
                    host.project_by_root(&target.cwd)
                } else {
                    None
                }
            })?;
            let id = s(get(project, "projectId"));
            (!id.is_empty()).then(|| project_preference(host.id(), id))
        });
        Scope {
            draft_key: ctl.key.clone(),
            project_key: project,
        }
    }

    pub(super) fn open_quick_prompts(&mut self, ui: &mut UiContext, anchor: Rect) {
        let scope = self.quick_scope(ui);
        let ctl = self.ctl_ref();
        let draft = ctl.draft();
        let has_text = !ctl.editor_text.is_empty() || !draft.text().is_empty();
        let draft_is_command = ctl.editor_text.trim_start().starts_with('/');
        let editable = ctl.initialized && !ctl.sending() && !self.input.is_read_only();
        let command_enabled =
            editable && !has_text && !has_attachments(&draft.fields) && !ctl.uploading();
        let mut entries = Vec::new();
        let replies = self.reply_options(&draft);
        if let Some(&first) = replies.first()
            && self.st.hits.rect_of(&Item::Reply(first)).is_none()
        {
            entries.push(MenuEntry::Label(t("quickPrompts.suggestions")));
            for (index, reply) in replies.iter().enumerate() {
                entries.push(
                    MenuItem::new(format!("reply:{index}"), t(reply.keys().0))
                        .icon("message-square")
                        .entry(),
                );
            }
            entries.push(MenuEntry::Separator);
        }
        if let Some(key) = &scope.project_key {
            let mut management = vec![
                MenuItem::new("add", t("quickPrompts.add"))
                    .icon("plus")
                    .entry(),
            ];
            let prompts = saved_prompts(ui.preference(key));
            entries.push(MenuEntry::Label(t(if prompts.is_empty() {
                "quickPrompts.noneSaved"
            } else {
                "quickPrompts.saved"
            })));
            for prompt in prompts {
                let slash = prompt.text.trim_start().starts_with('/');
                entries.push(
                    MenuItem::new(format!("insert:{}", prompt.id), &prompt.label)
                        .icon(if slash { "terminal" } else { "message-square" })
                        .enabled(if slash {
                            command_enabled
                        } else {
                            editable && !draft_is_command
                        })
                        .entry(),
                );
                management.push(MenuEntry::Submenu {
                    label: prompt.label,
                    icon: None,
                    value: None,
                    indicator: false,
                    entries: vec![
                        MenuItem::new(format!("rename:{}", prompt.id), t("quickPrompts.rename"))
                            .icon("pencil")
                            .entry(),
                        MenuItem::new(format!("edit:{}", prompt.id), t("quickPrompts.edit"))
                            .icon("file-text")
                            .entry(),
                        MenuItem::new(format!("remove:{}", prompt.id), t("quickPrompts.remove"))
                            .icon("trash-2")
                            .destructive(true)
                            .entry(),
                    ],
                });
            }
            if management.len() == 1 {
                entries.append(&mut management);
            } else {
                entries.push(MenuEntry::Submenu {
                    label: t("quickPrompts.manage"),
                    icon: Some("settings".into()),
                    value: None,
                    indicator: false,
                    entries: management,
                });
            }
        } else {
            entries.push(MenuEntry::Label(t("quickPrompts.projectUnavailable")));
        }
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::Label(t("quickPrompts.commands")));
        let config = ctl.config();
        let provider = s(get(&config, "provider")).to_owned();
        let commands = self.current_quick_commands(&provider);
        let omp = provider == "omp"
            || provider_entry(&ctl.providers, &provider)
                .is_some_and(|entry| get(entry, "extends") == "omp");
        if omp {
            for &(name, _, label) in OMP_SHORTCUTS {
                if commands
                    .iter()
                    .any(|command| command_name(command) == Some(name))
                {
                    entries.push(
                        MenuItem::new(format!("omp:{name}"), t(label))
                            .icon("terminal")
                            .hint(format!("/{name}"))
                            .enabled(command_enabled)
                            .entry(),
                    );
                }
            }
        }
        if !commands
            .iter()
            .any(|command| command_name(command).is_some())
        {
            let label = if provider.is_empty() && ctl.is_draft() {
                "agentAutocomplete.chooseModelForCommands"
            } else if ctl.autocomplete.commands_loading {
                "agentAutocomplete.loadingCommands"
            } else if ctl.autocomplete.commands_error.is_some() {
                "agentAutocomplete.failedToLoad"
            } else {
                "agentAutocomplete.noCommands"
            };
            entries.push(MenuEntry::Label(t(label)));
        } else {
            entries.push(
                MenuItem::new("browse", t("quickPrompts.browseCommands"))
                    .icon("search")
                    .enabled(command_enabled)
                    .entry(),
            );
            if !command_enabled && editable {
                entries.push(MenuEntry::Label(t("quickPrompts.commandNeedsEmpty")));
            }
        }
        let id = overlay::open_menu_with(
            ui,
            anchor,
            Some(t("quickPrompts.title")),
            entries,
            overlay::MenuOptions {
                width: 320.0,
                align_end: false,
                sheet: true,
            },
        );
        self.st.quick_prompt_overlay = Some(PendingQuickPrompt {
            id,
            scope,
            step: Step::Menu { provider, replies },
        });
    }

    fn current_quick_commands(&self, provider: &str) -> &[Value] {
        let ctl = self.ctl_ref();
        if !provider.is_empty() && ctl.command_provider == provider {
            &ctl.commands
        } else {
            &[]
        }
    }

    pub(super) fn quick_prompt_answer(&mut self, ui: &mut UiContext, args: &Value) -> Outputs {
        let Some(PendingQuickPrompt { scope, step, .. }) = self.st.quick_prompt_overlay.take()
        else {
            return Outputs::default();
        };
        if get(args, "cancelled") == &Value::Bool(true)
            || scope.draft_key != self.ctl_ref().key
            || scope.project_key != self.quick_scope(ui).project_key
        {
            return Outputs::default();
        }
        match step {
            Step::Menu { provider, replies } => {
                let value = s(get(args, "value"));
                if let Some(index) = value
                    .strip_prefix("reply:")
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    return replies
                        .get(index)
                        .and_then(|&reply| self.accept_reply(reply))
                        .unwrap_or_default();
                }
                if value == "browse" || value.starts_with("omp:") {
                    if s(get(&self.ctl_ref().config(), "provider")) != provider {
                        ui.toast(t("quickPrompts.commandsChanged"), true);
                        return Outputs::default();
                    }
                    if let Some(name) = value.strip_prefix("omp:") {
                        let Some((_, arguments, _)) =
                            OMP_SHORTCUTS.iter().find(|row| row.0 == name)
                        else {
                            return Outputs::default();
                        };
                        return self.insert_quick_command(ui, &provider, name, arguments);
                    }
                    let Some(anchor) = self.st.hits.rect_of(&Item::QuickPrompts) else {
                        return Outputs::default();
                    };
                    let options = self
                        .current_quick_commands(&provider)
                        .iter()
                        .filter_map(|command| {
                            let name = command_name(command)?;
                            let mut option =
                                SelectOption::new(name, format!("/{name}")).icon("terminal");
                            let description = s(get(command, "description"));
                            if !description.is_empty() {
                                option = option.description(description);
                            }
                            let hint = s(get(command, "argumentHint"));
                            if !hint.is_empty() {
                                option = option.trailing(hint);
                            }
                            Some(option)
                        })
                        .collect();
                    let id = overlay::open_select(
                        ui,
                        anchor,
                        SelectRequest::new(t("quickPrompts.commands"), options)
                            .searchable(Some(t("quickPrompts.searchCommands")))
                            .empty_text(t("agentAutocomplete.noCommands"))
                            .min_width(320.0),
                    );
                    self.st.quick_prompt_overlay = Some(PendingQuickPrompt {
                        id,
                        scope,
                        step: Step::Command { provider },
                    });
                    return Outputs::default();
                }
                if value == "add" && scope.project_key.is_some() {
                    let id = label_prompt(ui, "quickPrompts.add", "");
                    self.st.quick_prompt_overlay = Some(PendingQuickPrompt {
                        id,
                        scope,
                        step: Step::NewLabel,
                    });
                    return Outputs::default();
                }
                if let Some((verb, id)) = value.split_once(':')
                    && let Some(key) = &scope.project_key
                    && let Some(prompt) = saved_prompts(ui.preference(key))
                        .into_iter()
                        .find(|prompt| prompt.id == id)
                {
                    match verb {
                        "insert" => return self.insert_quick_prompt(ui, &prompt.text),
                        "rename" => {
                            let modal = label_prompt(ui, "quickPrompts.rename", &prompt.label);
                            self.st.quick_prompt_overlay = Some(PendingQuickPrompt {
                                id: modal,
                                scope,
                                step: Step::Rename { id: prompt.id },
                            });
                        }
                        "edit" => {
                            let modal = text_prompt(ui, "quickPrompts.edit", &prompt.text);
                            self.st.quick_prompt_overlay = Some(PendingQuickPrompt {
                                id: modal,
                                scope,
                                step: Step::EditText { id: prompt.id },
                            });
                        }
                        "remove" => {
                            let modal = overlay::confirm(
                                ui,
                                &t("quickPrompts.remove"),
                                &t_args("quickPrompts.removeMessage", &[("name", &prompt.label)]),
                                &t("quickPrompts.remove"),
                                true,
                            );
                            self.st.quick_prompt_overlay = Some(PendingQuickPrompt {
                                id: modal,
                                scope,
                                step: Step::Remove { id: prompt.id },
                            });
                        }
                        _ => {}
                    }
                }
            }
            Step::Command { provider } => {
                return self.insert_quick_command(ui, &provider, s(get(args, "value")), "");
            }
            Step::NewLabel => {
                if let Some(label) = entered(ui, args, "quickPrompts.nameRequired") {
                    let id = text_prompt(ui, "quickPrompts.add", "");
                    self.st.quick_prompt_overlay = Some(PendingQuickPrompt {
                        id,
                        scope,
                        step: Step::NewText { label },
                    });
                }
            }
            step => {
                let Some(key) = scope.project_key else {
                    return Outputs::default();
                };
                let mut prompts = saved_prompts(ui.preference(&key));
                match step {
                    Step::NewText { label } => {
                        let Some(text) = entered(ui, args, "quickPrompts.textRequired") else {
                            return Outputs::default();
                        };
                        prompts.push(QuickPrompt {
                            id: uuid::Uuid::new_v4().to_string(),
                            label,
                            text,
                        });
                    }
                    Step::Rename { ref id } | Step::EditText { ref id } => {
                        let renamed = matches!(&step, Step::Rename { .. });
                        let Some(prompt) = prompts.iter_mut().find(|prompt| &prompt.id == id)
                        else {
                            return Outputs::default();
                        };
                        let error_key = if renamed {
                            "quickPrompts.nameRequired"
                        } else {
                            "quickPrompts.textRequired"
                        };
                        let Some(value) = entered(ui, args, error_key) else {
                            return Outputs::default();
                        };
                        if renamed {
                            prompt.label = value;
                        } else {
                            prompt.text = value;
                        }
                    }
                    Step::Remove { id } if get(args, "confirmed") == &Value::Bool(true) => {
                        prompts.retain(|prompt| prompt.id != id);
                    }
                    _ => return Outputs::default(),
                }
                ui.push(UiEffect::SetPreference {
                    key,
                    value: if prompts.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(prompts.into_iter().map(|prompt| {
                            json!({"id":prompt.id, "label":prompt.label, "text":prompt.text})
                        }).collect())
                    },
                });
            }
        }
        Outputs::default()
    }

    fn insert_quick_command(
        &mut self,
        ui: &mut UiContext,
        provider: &str,
        name: &str,
        arguments: &str,
    ) -> Outputs {
        if s(get(&self.ctl_ref().config(), "provider")) != provider
            || !self
                .current_quick_commands(provider)
                .iter()
                .any(|cmd| command_name(cmd) == Some(name))
        {
            ui.toast(t("quickPrompts.commandsChanged"), true);
            return Outputs::default();
        }
        self.insert_quick_prompt(ui, &format!("/{name} {arguments}"))
    }

    fn insert_quick_prompt(&mut self, ui: &mut UiContext, text: &str) -> Outputs {
        let ctl = self.ctl_ref();
        if !ctl.initialized || ctl.sending() || self.st.hidden || self.input.is_read_only() {
            ui.toast(t("quickPrompts.insertUnavailable"), true);
            return Outputs::default();
        }
        let draft = ctl.draft();
        let persisted = draft.text();
        if self.input.text_ref() != persisted {
            ui.toast(t("quickPrompts.draftChanged"), true);
            return Outputs::default();
        }
        let Some(next) = quick_prompt_text(
            persisted,
            has_attachments(&draft.fields) || ctl.uploading(),
            text,
        ) else {
            ui.toast(t("quickPrompts.commandNeedsEmpty"), true);
            return Outputs::default();
        };
        self.replace_quick_text(next)
    }

    fn replace_quick_text(&mut self, next: String) -> Outputs {
        let cursor = next.len();
        let ctl = self.ctl();
        let mut out = ctl.editor_changed(next.into(), cursor, None);
        out.set_editor = Some((ctl.editor_text.clone(), cursor));
        out.focus = true;
        out
    }
}

fn label_prompt(ui: &mut UiContext, title: &str, initial: &str) -> u64 {
    overlay::prompt_text(
        ui,
        &t(title),
        None,
        initial,
        &t("quickPrompts.namePlaceholder"),
        &t("common.actions.save"),
    )
}

fn text_prompt(ui: &mut UiContext, title: &str, initial: &str) -> u64 {
    overlay::prompt_multiline(
        ui,
        &t(title),
        None,
        initial,
        &t("quickPrompts.textPlaceholder"),
        &t("common.actions.save"),
    )
}

fn entered(ui: &mut UiContext, args: &Value, error_key: &str) -> Option<String> {
    let text = s(get(args, "text")).trim();
    if text.is_empty() {
        ui.toast(t(error_key), true);
        None
    } else {
        Some(text.to_owned())
    }
}
