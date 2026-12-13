use super::*;
use preferences::{Filter, Layout, MAX_ITEMS, SECTIONS, STATUSES};

pub(super) struct Editor {
    pub index: Option<usize>,
    name: Field,
    query: Field,
    directory: bool,
    status: usize,
    choosing: bool,
}

impl Editor {
    fn new(saved: &Preferences, index: Option<usize>) -> Self {
        let filter = index.map(|i| &saved.filters[i]);
        Self {
            index,
            name: Field::new(filter.map_or("", |f| &f.name), &label("name")),
            query: Field::new(filter.map_or("", |f| &f.query), &label("search")),
            directory: filter.is_some_and(|f| f.directory),
            status: filter.map_or(0, |f| f.status),
            choosing: false,
        }
    }

    pub fn handle(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if !self.choosing {
            self.name.handle_event(cx, event, scope);
            self.query.handle_event(cx, event, scope);
        }
    }

    fn draw(&mut self, body: &mut Body, scope: &mut Scope) {
        if self.choosing {
            for (i, (_, key, _)) in STATUSES.iter().enumerate() {
                body.action(
                    &format!("status:{i}"),
                    if self.status == i { "check" } else { "circle" },
                    &tr(key),
                );
            }
            return;
        }
        body.field(scope, &mut self.name, &label("name"), false);
        body.field(scope, &mut self.query, &label("search"), false);
        body.action(
            "directory",
            if self.directory { "check" } else { "circle" },
            &label("onlyDirectory"),
        );
        body.action(
            "status",
            "sliders-horizontal",
            &tr_args(
                "workhome.status",
                &[("status", &tr(STATUSES[self.status].1))],
            ),
        );
        body.action("saveFilter", "check", &label("saveFilter"));
        if self.index.is_some() {
            body.action("delete", "trash-2", &label("delete"));
        }
    }

    fn save(&self, saved: &Preferences) -> Result<Preferences, String> {
        let filter = Filter {
            name: self.name.text().trim().into(),
            query: self.query.text().trim().into(),
            directory: self.directory,
            status: self.status,
        };
        if !filter.valid() {
            return Err(label("invalidFilter"));
        }
        if saved
            .filters
            .iter()
            .enumerate()
            .any(|(i, f)| Some(i) != self.index && f.name == filter.name)
        {
            return Err(label("duplicate"));
        }
        let mut next = saved.clone();
        let index = self.index.unwrap_or(next.filters.len());
        if index == next.filters.len() {
            next.filters.push(filter);
        } else {
            next.filters[index] = filter;
        }
        next.active = Some(index);
        Ok(next)
    }
}

fn filters(body: &mut Body, saved: &Preferences) {
    body.note(&label("filterHelp"), false);
    body.action(
        "all",
        if saved.active.is_none() {
            "check"
        } else {
            "circle"
        },
        &label("project"),
    );
    if saved.filters.len() < MAX_ITEMS {
        body.action("new", "plus", &label("new"));
    } else {
        body.note(&label("full"), false);
    }
    for (i, filter) in saved.filters.iter().enumerate() {
        body.divider();
        body.note(&filter.description(), false);
        pair(
            body,
            [
                (
                    &format!("use:{i}"),
                    if saved.active == Some(i) {
                        "check"
                    } else {
                        "circle"
                    },
                    &filter.name,
                ),
                (&format!("edit:{i}"), "pencil", &label("edit")),
            ],
        );
    }
}

fn controls(body: &mut Body, group: &str, i: usize, name: &str, remove: &str) {
    body.note(name, false);
    let remove_id = format!("{group}Remove:{i}");
    if i == 0 {
        body.action(&remove_id, "x", &label(remove));
    } else {
        pair(
            body,
            [
                (&format!("{group}Up:{i}"), "chevron-up", &label("up")),
                (&remove_id, "x", &label(remove)),
            ],
        );
    }
}

fn customize(body: &mut Body, layout: &Layout, tools: &[Tool], offset: Option<usize>) {
    if let Some(start) = offset {
        if start > 0 {
            body.action("prev", "chevron-left", &label("prev"));
        }
        let mut choices = tools
            .iter()
            .copied()
            .filter(|&(id, _)| !layout.pins.iter().any(|pin| pin == id))
            .skip(start)
            .peekable();
        for (key, icon) in choices.by_ref().take(MAX_ITEMS) {
            body.action(&format!("pin:{key}"), icon, &desk::label(key));
        }
        if choices.peek().is_some() {
            body.action("next", "chevron-right", &label("next"));
        }
        return;
    }
    body.action("save", "check", &label("save"));
    body.note(&label("layoutHelp"), false);
    body.divider();
    body.note(&label("pins"), false);
    if layout.pins.len() < MAX_ITEMS {
        body.action("add", "plus", &label("add"));
    } else {
        body.note(&label("full"), false);
    }
    for (i, pin) in layout.pins.iter().enumerate() {
        let title = if tool(tools, pin).is_some() {
            desk::label(pin)
        } else {
            unavailable_pin(pin)
        };
        controls(body, "pin", i, &title, "unpin");
    }
    body.divider();
    body.note(&label("sections"), false);
    for (i, section) in layout.sections.iter().enumerate() {
        controls(body, "section", i, &label(section), "hide");
    }
    for section in SECTIONS {
        if !layout.sections.iter().any(|s| s == section) {
            body.action(
                &format!("show:{section}"),
                "plus",
                &tr_args("workhome.show", &[("section", &label(section))]),
            );
        }
    }
    body.divider();
    body.action("reset", "refresh-cw", &label("reset"));
}

pub(super) enum Page {
    Home,
    Customize(Layout, Option<usize>),
    Filters,
    Edit(Editor),
}

impl Page {
    pub fn title(&self) -> String {
        match self {
            Self::Home => desk::label("workhome"),
            Self::Customize(_, None) => label("customize"),
            Self::Customize(_, Some(_)) => label("add"),
            Self::Filters => label("filters"),
            Self::Edit(e) if e.choosing => label("activity"),
            Self::Edit(e) if e.index.is_some() => label("editFilter"),
            Self::Edit(_) => label("new"),
        }
    }

    pub fn draw(
        &mut self,
        body: &mut Body,
        scope: &mut Scope,
        saved: &Preferences,
        tools: &[Tool],
    ) {
        match self {
            Self::Customize(layout, start) => customize(body, layout, tools, *start),
            Self::Filters => filters(body, saved),
            Self::Edit(e) => e.draw(body, scope),
            Self::Home => unreachable!(),
        }
    }

    pub fn click(
        &mut self,
        id: &str,
        saved: &Preferences,
        tools: &[Tool],
    ) -> Result<Option<Preferences>, String> {
        let index = |prefix: &str, end: usize| {
            id.strip_prefix(prefix)
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|&i| i < end)
        };
        match self {
            Self::Home => match id {
                "customize" => *self = Self::Customize(saved.layout.clone(), None),
                "filters" => *self = Self::Filters,
                _ => (),
            },
            Self::Customize(layout, offset) => {
                if let Some(start) = *offset {
                    match id {
                        "sheet:back" => *offset = None,
                        "prev" => *offset = Some(start.saturating_sub(MAX_ITEMS)),
                        "next" if start + MAX_ITEMS < tools.len() => {
                            *offset = Some(start + MAX_ITEMS)
                        }
                        _ => {
                            if let Some(pin) = id.strip_prefix("pin:")
                                && tool(tools, pin).is_some()
                                && !layout.pins.iter().any(|s| s == pin)
                            {
                                layout.pins.push(pin.into());
                                *offset = None;
                            }
                        }
                    }
                } else if id == "sheet:back" {
                    *self = Self::Home;
                } else if id == "save" {
                    return Ok(Some(Preferences {
                        layout: layout.clone(),
                        filters: saved.filters.clone(),
                        active: saved.active,
                    }));
                } else if id == "add" && layout.pins.len() < MAX_ITEMS {
                    *offset = Some(0);
                } else if let Some(i) = index("pinRemove:", layout.pins.len()) {
                    layout.pins.remove(i);
                } else if let Some(i) = index("pinUp:", layout.pins.len()).filter(|&i| i > 0) {
                    layout.pins.swap(i, i - 1);
                } else if let Some(i) = index("sectionRemove:", layout.sections.len()) {
                    if layout.sections.len() == 1 {
                        return Err(label("last"));
                    }
                    layout.sections.remove(i);
                } else if let Some(i) =
                    index("sectionUp:", layout.sections.len()).filter(|&i| i > 0)
                {
                    layout.sections.swap(i, i - 1);
                } else if let Some(key) = id.strip_prefix("show:")
                    && SECTIONS.contains(&key)
                    && !layout.sections.iter().any(|s| s == key)
                {
                    layout.sections.push(key.into());
                }
            }
            Self::Filters => {
                if id == "sheet:back" {
                    *self = Self::Home;
                } else if id == "new" && saved.filters.len() < MAX_ITEMS {
                    *self = Self::Edit(Editor::new(saved, None));
                } else if let Some(i) = index("edit:", saved.filters.len()) {
                    *self = Self::Edit(Editor::new(saved, Some(i)));
                } else {
                    let active = index("use:", saved.filters.len());
                    if id == "all" || active.is_some() {
                        if saved.active == active {
                            *self = Self::Home;
                        } else {
                            return Ok(Some(Preferences {
                                active,
                                ..saved.clone()
                            }));
                        }
                    }
                }
            }
            Self::Edit(e) => {
                if e.choosing {
                    if let Some(i) = index("status:", STATUSES.len()) {
                        e.status = i;
                    }
                    e.choosing = false;
                } else {
                    match id {
                        "sheet:back" => *self = Self::Filters,
                        "directory" => e.directory = !e.directory,
                        "status" => e.choosing = true,
                        "saveFilter" => return e.save(saved).map(Some),
                        _ => (),
                    }
                }
            }
        }
        Ok(None)
    }
}
