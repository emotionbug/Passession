//! OMP RPC sends ordinary `select` dialogs, including for `searchSelect`. A local
//! filter never goes on the wire. Only OMP can request another page or an `input`.

use super::{Draw, Font, HitTarget, card_button, list, t};
use makepad_widgets::{Cx2d, KeyCode, Rect, dvec2};
use serde_json::Value;
use std::ops::Range;
use std::rc::Rc;

const PAGE_SIZE: usize = 5;

#[derive(Clone, Debug)]
pub(super) struct Select {
    pub query: String,
    // Unfiltered pages index the request directly. Share filtered indices between
    // the card's measure and paint snapshots, not copies of the option strings.
    filtered: Option<Rc<Vec<usize>>>,
    actions: Range<usize>,
    page: usize,
    /// Original option index, like the hit targets and the response selections.
    pub focus: Option<usize>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Marker {
    Radio(bool),
    Checkbox(bool),
    Action,
}

impl Select {
    pub fn new(metadata: &Value, options: &[Value]) -> Option<Self> {
        if metadata["ompExtensionUi"] != true
            || metadata["extensionUiMethod"] != "select"
            || metadata["approval"] == true
        {
            return None;
        }
        // search-select.ts appends these exact labels. Keep the offered operations
        // visible even with no local matches. They're still ordinary single choices.
        let mut items = options.len();
        if let Some(label) = options.last().and_then(|o| o["label"].as_str())
            && label.starts_with("Search ")
            && label.ends_with('…')
        {
            items -= 1;
            if items > 0 && options[items - 1]["label"] == "Load more…" {
                items -= 1;
            }
        }
        let initial = metadata["initialIndex"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i < options.len());
        let focus = initial.or_else(|| (items > 0).then_some(0));
        let page = focus.filter(|&i| i < items).unwrap_or(0) / PAGE_SIZE;
        Some(Self {
            query: String::new(),
            filtered: None,
            actions: items..options.len(),
            page,
            focus,
        })
    }

    pub fn filter(&mut self, options: &[Value], query: &str) {
        query.clone_into(&mut self.query);
        let needle = query.trim().to_lowercase();
        self.filtered = (!needle.is_empty()).then(|| {
            let matches =
                options[..self.actions.start]
                    .iter()
                    .enumerate()
                    .filter_map(|(i, option)| {
                        ["label", "description"]
                            .into_iter()
                            .filter_map(|key| option[key].as_str())
                            .any(|text| text.to_lowercase().contains(&needle))
                            .then_some(i)
                    });
            Rc::new(matches.collect())
        });
        self.page = 0;
        let first = self.results().next();
        self.focus = first;
    }

    pub fn count(&self) -> usize {
        self.filtered
            .as_ref()
            .map_or(self.actions.start, |indices| indices.len())
    }

    fn pages(&self) -> usize {
        self.count().div_ceil(PAGE_SIZE)
    }

    fn results(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        let start = self.page * PAGE_SIZE;
        (start..(start + PAGE_SIZE).min(self.count()))
            .map(|i| self.filtered.as_ref().map_or(i, |indices| indices[i]))
    }

    pub fn visible(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.results().chain(self.actions.clone())
    }

    pub fn navigate(&mut self, key: KeyCode) {
        let forward = matches!(key, KeyCode::ArrowDown | KeyCode::PageDown);
        let step = matches!(key, KeyCode::ArrowUp | KeyCode::ArrowDown);
        if step {
            let next = if forward {
                adjacent(self.visible(), self.focus)
            } else {
                adjacent(self.visible().rev(), self.focus)
            };
            if next.is_some() {
                self.focus = next;
                return;
            }
        }
        if forward && self.page + 1 < self.pages() {
            self.page += 1;
        } else if !forward && self.page > 0 {
            self.page -= 1;
        } else {
            return;
        }
        let focus = if step && !forward {
            self.results().next_back()
        } else {
            self.results().next()
        };
        self.focus = focus;
    }

    /// A checkbox reflects OMP's current checks, not the single row we're sending.
    pub fn marker(&self, metadata: &Value, index: usize, selected: bool) -> Marker {
        if self.actions.contains(&index)
            || metadata["markableCount"]
                .as_u64()
                .is_some_and(|count| index as u64 >= count)
        {
            return Marker::Action;
        }
        match metadata["selectionMarker"].as_str() {
            Some("checkbox") => Marker::Checkbox(
                list(&metadata["checkedIndices"])
                    .iter()
                    .any(|i| *i == index),
            ),
            Some("radio") => Marker::Radio(self.focus == Some(index)),
            _ => Marker::Radio(selected),
        }
    }

    pub fn draw_pager(
        &self,
        cx: &mut Cx2d,
        d: &mut Draw,
        key: &str,
        pending: bool,
        rect: Rect,
    ) -> f64 {
        let pages = self.pages();
        if pages <= 1 {
            return 0.0;
        }
        let p = d.look.palette;
        let base = d.look.ui(14.0);
        let page = format!("{} / {pages}", self.page + 1);
        let size = d.kit.measure(cx, Font::Regular, base, 1.4, &page, None);
        let width = ((rect.size.x - size.x - 16.0) / 2.0).max(1.0);
        let mut height: f64 = 0.0;
        for (forward, label, icon, disabled) in [
            (false, "common.actions.back", "chevron-left", self.page == 0),
            (
                true,
                "message.question.next",
                "chevron-right",
                self.page + 1 == pages,
            ),
        ] {
            let x = if forward {
                rect.pos.x + rect.size.x - width
            } else {
                rect.pos.x
            };
            let button = card_button(
                cx,
                d,
                x,
                rect.pos.y,
                Some(width),
                width,
                &t(label),
                icon,
                p.foreground,
                None,
                p.border,
                false,
                pending || disabled,
                HitTarget::QuestionPage {
                    key: key.to_owned(),
                    forward,
                },
            );
            height = height.max(button.y);
        }
        let center = rect.pos + dvec2((rect.size.x - size.x) / 2.0, (height - size.y) / 2.0);
        d.kit
            .label(cx, Font::Regular, base, 1.4, p.muted, center, &page, None);
        height + 8.0
    }
}

fn adjacent(mut indices: impl Iterator<Item = usize>, focus: Option<usize>) -> Option<usize> {
    if let Some(current) = focus {
        indices.find(|&i| i == current)?;
    }
    indices.next()
}
