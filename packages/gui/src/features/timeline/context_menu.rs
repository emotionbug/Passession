//! The menu owns the clicked content. Do not look up a recycled row or a newer
//! streaming revision when the overlay answers.
use super::canvas::{CHIP_PADDING, HitTarget, rect_xywh};
use super::i18n::t;
use super::links::{self, AssistantFileLinkSource, InlinePathTarget, Resolution};
use crate::common::overlay::{self, MenuEntry, MenuItem, MenuOptions};
use crate::common::{UiContext, UiEffect};
use makepad_widgets::DVec2;
use serde_json::Value;
use std::rc::Rc;
use std::sync::Arc;

/// Normal taps and explicit opens use the same resolver. Copying must not issue
/// a host lookup, probe a directory, or launch a URL.
pub(super) fn destination(target: &HitTarget, cwd: &str) -> Resolution {
    let source = match target {
        HitTarget::OpenFile(path) => {
            return Resolution::File(InlinePathTarget {
                raw: path.clone(),
                path: path.clone(),
                line_start: None,
                line_end: None,
            });
        }
        HitTarget::Link { href, kind, text } => AssistantFileLinkSource {
            href: href.to_string(),
            text: (!text.is_empty()).then(|| text.to_string()),
            kind: *kind,
        },
        _ => return Resolution::Ignored,
    };
    match links::classify_for_resolution(&source, Some(cwd)) {
        Resolution::External(url)
            if !url.split_once("://").is_some_and(|(scheme, rest)| {
                !rest.is_empty()
                    && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            }) =>
        {
            Resolution::Ignored
        }
        other => other,
    }
}

#[derive(Clone, Debug)]
pub struct CopiedSelection {
    pub text: String,
    pub html: Option<String>,
}

impl CopiedSelection {
    pub(super) fn capture(canvas: &super::canvas::Canvas) -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            text: canvas.selected_text()?,
            html: canvas.selected_html(),
        }))
    }
}

pub(super) enum ContextMenu {
    Link {
        href: Arc<str>,
        label: Option<Arc<str>>,
        destination: Resolution,
    },
    Text {
        selection: Option<Arc<CopiedSelection>>,
        message: Option<Rc<Value>>,
        workspace_root: Option<String>,
        /// The conversation can be asked a side question about this text.
        ask: bool,
    },
}

/// What a picked entry asks of the panel; copying is done here.
pub(super) enum Picked {
    Open(Resolution),
    /// Ask beside the turn, quoting this text.
    Ask(String),
}

impl ContextMenu {
    pub(super) fn link(target: HitTarget, cwd: &str) -> Option<Self> {
        let destination = destination(&target, cwd);
        let (href, label) = match target {
            HitTarget::Link { href, text, .. } => {
                let label = (!text.is_empty() && text != href).then_some(text);
                (href, label)
            }
            HitTarget::OpenFile(path) => (Arc::from(path), None),
            _ => return None,
        };
        (!href.is_empty() || label.is_some()).then_some(Self::Link {
            href,
            label,
            destination,
        })
    }

    pub(super) fn text(
        selection: Option<Arc<CopiedSelection>>,
        entry: Option<Rc<Value>>,
        ask: bool,
        workspace_root: Option<&str>,
    ) -> Option<Self> {
        let message = entry.filter(|entry| {
            let item = &entry["item"];
            matches!(
                item["type"].as_str(),
                Some("user_message" | "assistant_message")
            ) && item["text"].as_str().is_some_and(|text| !text.is_empty())
        });
        (message.is_some() || selection.is_some()).then(|| Self::Text {
            selection,
            message,
            ask,
            workspace_root: workspace_root.map(str::to_owned),
        })
    }

    fn entries(&self) -> Vec<MenuEntry> {
        let item = |id, key, icon| MenuItem::new(id, t(key)).icon(icon).entry();
        let mut entries = Vec::new();
        match self {
            Self::Link {
                href,
                label,
                destination,
            } => {
                if !href.is_empty() {
                    entries.push(MenuEntry::Label(href.to_string()));
                    let path_only =
                        matches!(destination, Resolution::File(file) if file.path == href.as_ref());
                    if !path_only {
                        entries.push(item("address", "agentPanel.context.copyAddress", "copy"));
                    }
                }
                if matches!(destination, Resolution::File(_)) {
                    entries.push(item("path", "workspace.fileActions.copyPath", "copy"));
                }
                if label.is_some() {
                    entries.push(item("label", "agentPanel.context.copyLabel", "text-select"));
                }
                let open = match destination {
                    Resolution::External(_) => {
                        item("open", "agentPanel.context.openBrowser", "external-link")
                    }
                    Resolution::File(_) | Resolution::NeedsLookup { .. } => {
                        item("open", "workspace.fileActions.openFile", "file-text")
                    }
                    Resolution::Ignored => return entries,
                };
                entries.push(MenuEntry::Separator);
                entries.push(open);
            }
            Self::Text {
                selection,
                message,
                ask,
                ..
            } => {
                if selection.is_some() {
                    entries.push(item(
                        "selection",
                        "agentPanel.context.copySelection",
                        "text-select",
                    ));
                }
                if message.is_some() {
                    entries.push(item("message", "agentPanel.context.copyMessage", "copy"));
                }
                if *ask {
                    entries.push(MenuEntry::Separator);
                    if selection.is_some() {
                        entries.push(item(
                            "ask-selection",
                            "sideQuestions.askSelection",
                            "message-circle-question",
                        ));
                    }
                    if message.is_some() {
                        entries.push(item(
                            "ask-message",
                            "sideQuestions.askMessage",
                            "message-circle-question",
                        ));
                    }
                }
            }
        }
        entries
    }

    pub(super) fn show(&self, ui: &mut UiContext, at: DVec2) -> u64 {
        let title = match self {
            Self::Link { .. } => "agentPanel.context.link",
            Self::Text { .. } => "agentPanel.context.message",
        };
        overlay::open_menu_with(
            ui,
            rect_xywh(at.x, at.y, 0.0, 0.0),
            Some(t(title)),
            self.entries(),
            MenuOptions {
                width: 268.0,
                ..Default::default()
            },
        )
    }

    pub(super) fn select(self, ui: &mut UiContext, action: &str) -> Option<Picked> {
        let text = match (self, action) {
            (Self::Link { destination, .. }, "open") => return Some(Picked::Open(destination)),
            (
                Self::Text {
                    selection: Some(selection),
                    ask: true,
                    ..
                },
                "ask-selection",
            ) => return Some(Picked::Ask(super::aside::excerpt(&selection.text))),
            (
                Self::Text {
                    message: Some(entry),
                    ask: true,
                    ..
                },
                "ask-message",
            ) => {
                return Some(Picked::Ask(super::aside::excerpt(
                    entry["item"]["text"].as_str()?,
                )));
            }
            (Self::Link { href, .. }, "address") => href.to_string(),
            (
                Self::Link {
                    destination: Resolution::File(file),
                    ..
                },
                "path",
            ) => file.path,
            (
                Self::Link {
                    label: Some(text), ..
                },
                "label",
            ) => text.replace(CHIP_PADDING, ""),
            (
                Self::Text {
                    selection: Some(text),
                    ..
                },
                "selection",
            ) => {
                let CopiedSelection { text, html } = Arc::unwrap_or_clone(text);
                if let Some(html) = html {
                    ui.push(UiEffect::CopyHtml { text, html });
                    return None;
                }
                text
            }
            (
                Self::Text {
                    message: Some(entry),
                    workspace_root,
                    ..
                },
                "message",
            ) => {
                let text = entry["item"]["text"].as_str()?.to_owned();
                if entry["item"]["type"] == "assistant_message" {
                    let html = super::markdown::copy::document(&text, workspace_root.as_deref());
                    ui.push(UiEffect::CopyHtml { text, html });
                    return None;
                }
                text
            }
            _ => return None,
        };
        ui.push(UiEffect::CopyText { text, toast: None });
        None
    }
}
