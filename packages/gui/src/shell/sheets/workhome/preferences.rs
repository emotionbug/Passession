use super::*;

pub(super) const SECTIONS: [&str; 5] = ["pins", "quick", "summary", "usage", "sessions"];
pub(super) const MAX_ITEMS: usize = 8;
pub(super) const STATUSES: [(&str, &str, Option<StatusBucket>); 7] = [
    ("all", "work.all", None),
    (
        "input",
        "sidebar.statusBucket.needsInput",
        Some(StatusBucket::NeedsInput),
    ),
    (
        "failed",
        "sidebar.statusBucket.failed",
        Some(StatusBucket::Failed),
    ),
    (
        "review",
        "sidebar.statusBucket.readyToReview",
        Some(StatusBucket::Attention),
    ),
    (
        "running",
        "sidebar.statusBucket.working",
        Some(StatusBucket::Running),
    ),
    ("idle", "agentList.status.idle", Some(StatusBucket::Done)),
    ("background", "work.background", None),
];

#[derive(Clone)]
pub(super) struct Layout {
    pub pins: Vec<String>,
    pub sections: Vec<String>,
}

#[derive(Clone)]
pub(super) struct Filter {
    pub name: String,
    pub directory: bool,
    pub status: usize,
    pub query: String,
}

impl Filter {
    pub fn description(&self) -> String {
        let scope = label(if self.directory {
            "directory"
        } else {
            "project"
        });
        let mut detail = format!("{scope} · {}", tr(STATUSES[self.status].1));
        if !self.query.is_empty() {
            detail.push_str(" · ");
            detail.push_str(&self.query);
        }
        detail
    }

    pub fn valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.len() <= 96
            && self.query.len() <= 256
            && !self.name.chars().chain(self.query.chars()).any(|c| {
                c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
    }
}

#[derive(Clone)]
pub(super) struct Preferences {
    pub layout: Layout,
    pub filters: Vec<Filter>,
    pub active: Option<usize>,
}

impl Preferences {
    pub fn parse(value: &Value) -> Option<Self> {
        let keys = |name: &str, limit: usize| {
            let values = value[name].as_array().filter(|v| v.len() <= limit)?;
            let mut keys: Vec<String> = Vec::with_capacity(values.len());
            for item in values {
                let key = item.as_str()?;
                if keys.iter().any(|k| k == key) {
                    return None;
                }
                match name {
                    "sections" if !SECTIONS.contains(&key) => return None,
                    "pins"
                        if key == "workhome"
                            || !(1..=48).contains(&key.len())
                            || !key
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) =>
                    {
                        return None;
                    }
                    _ => keys.push(key.to_owned()),
                }
            }
            Some(keys)
        };
        let pins = keys("pins", MAX_ITEMS)?;
        let sections = keys("sections", SECTIONS.len()).filter(|v| !v.is_empty())?;
        let mut filters = Vec::new();
        for entry in value["filters"]
            .as_array()
            .filter(|v| v.len() <= MAX_ITEMS)?
        {
            let filter = Filter {
                name: entry["name"].as_str()?.into(),
                directory: entry["directory"].as_bool()?,
                status: STATUSES.iter().position(|s| entry["status"] == s.0)?,
                query: entry["query"].as_str()?.into(),
            };
            if !filter.valid() || filters.iter().any(|f: &Filter| f.name == filter.name) {
                return None;
            }
            filters.push(filter);
        }
        let active = match value.get("active")? {
            Value::Null => None,
            index => Some(
                usize::try_from(index.as_u64()?)
                    .ok()
                    .filter(|&i| i < filters.len())?,
            ),
        };
        Some(Self {
            layout: Layout { pins, sections },
            filters,
            active,
        })
    }

    pub fn value(&self) -> Value {
        let filters = self.filters.iter().map(|f| json!({
            "name":f.name,"status":STATUSES[f.status].0,"directory":f.directory,"query":f.query
        })).collect::<Vec<_>>();
        json!({"pins":self.layout.pins,"sections":self.layout.sections,"filters":filters,"active":self.active})
    }

    pub fn remove(&mut self, index: usize) {
        self.filters.remove(index);
        self.active = self.active.and_then(|current| match current.cmp(&index) {
            std::cmp::Ordering::Less => Some(current),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(current - 1),
        });
    }

    pub fn current(&self) -> Option<&Filter> {
        self.active.map(|i| &self.filters[i])
    }

    pub fn dashboard(
        &self,
        host: hosts::Host<'_>,
        target: &PanelTarget,
        project: &str,
        limit: usize,
    ) -> Dashboard {
        let active = self.current();
        let query = active.map(|f| f.query.to_lowercase()).unwrap_or_default();
        Dashboard::collect(
            host,
            project,
            target.id.as_deref().unwrap_or_default(),
            limit,
            |agent, bucket, jobs| {
                let Some(filter) = active else {
                    return true;
                };
                if filter.directory && agent["workspaceId"] != target.workspace_id {
                    return false;
                }
                let (key, _, expected) = STATUSES[filter.status];
                if expected.is_some_and(|status| status != bucket) || (key == "background" && !jobs)
                {
                    return false;
                }
                query.is_empty()
                    || ["title", "provider", "cwd"]
                        .iter()
                        .any(|field| j::text(agent, field).to_lowercase().contains(&query))
            },
        )
    }
}
