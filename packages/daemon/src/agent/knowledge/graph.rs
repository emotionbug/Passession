use super::{
    Session, message,
    paths::{self, Location},
    search, text,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

const MAX_HITS: usize = 48;

struct Node {
    kind: &'static str,
    body: String,
    data: Value,
}

struct Edge {
    from: usize,
    to: usize,
    kind: &'static str,
    line: Option<u32>,
}

#[derive(Default)]
pub(super) struct Graph {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    files: HashMap<(String, String), usize>,
    sessions: HashMap<String, usize>,
    browse: Vec<usize>,
    pub partial: bool,
}

fn excerpt(body: &str, offset: usize) -> String {
    let start = body[..offset]
        .char_indices()
        .rev()
        .nth(54)
        .map_or(0, |(i, _)| i);
    let end = body[start..]
        .char_indices()
        .nth(260)
        .map_or(body.len(), |(i, _)| start + i);
    let mut out = String::new();
    if start != 0 {
        out.push('…');
    }
    for (i, word) in body[start..end].split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    if end != body.len() {
        out.push('…');
    }
    out
}

impl Graph {
    fn node(&mut self, kind: &'static str, body: String, data: Value) -> usize {
        let index = self.nodes.len();
        self.nodes.push(Node { kind, body, data });
        index
    }

    fn connect(&mut self, from: usize, to: usize, kind: &'static str, line: Option<u32>) {
        self.edges.push(Edge {
            from,
            to,
            kind,
            line,
        });
    }

    fn file(&mut self, from: usize, source: usize, loc: Location, kind: &'static str) {
        let workspace = self.nodes[source].data["anchor"]["workspaceId"]
            .as_str()
            .unwrap();
        let key = (workspace.to_owned(), loc.path);
        let id = if let Some(&id) = self.files.get(&key) {
            id
        } else {
            let id = self.node(
                "file",
                key.1.clone(),
                json!({"source": source, "line":loc.line}),
            );
            self.files.insert(key, id);
            id
        };
        if self.nodes[id].data["line"].is_null() {
            self.nodes[id].data["line"] = json!(loc.line);
        }
        self.connect(from, id, kind, loc.line);
    }

    fn references(&mut self, id: usize, source: usize) {
        let session = &self.nodes[source].data["anchor"];
        let paths = paths::mentions(
            Path::new(session["root"].as_str().unwrap()),
            Path::new(session["cwd"].as_str().unwrap()),
            &self.nodes[id].body,
        );
        for loc in paths {
            self.file(id, source, loc, "mention");
        }
    }

    pub(super) fn notes(&mut self, mut notes: Vec<Value>) {
        notes.sort_unstable_by(|a, b| text(b, "updated").cmp(&text(a, "updated")));
        static DECISION: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\b(decided?|decision|because|instead of|prefer|agreed|chosen?|use|avoid|must|never|always)\b|결정|선택|합의|대신|이유|선호|채택|반드시|항상|금지").unwrap()
        });
        for note in notes {
            let Some(body) = text(&note, "note") else {
                continue;
            };
            let reason = text(&note, "reason").unwrap_or_default();
            let source = text(&note, "source")
                .and_then(|s| self.sessions.get(s))
                .copied();
            let kind = if DECISION.is_match(body) {
                "decision"
            } else {
                "note"
            };
            let id = self.node(
                kind,
                if reason.is_empty() {
                    body.to_owned()
                } else {
                    format!("{body} — {reason}")
                },
                json!({"source":source, "date":note["updated"], "scope":note["scope"]}),
            );
            if let Some(source) = source {
                self.connect(source, id, "approved", None);
                self.references(id, source);
            }
            self.browse.push(id);
        }
    }

    pub(super) fn session(&mut self, session: Session) {
        let Session {
            anchor,
            title,
            date,
            page,
            notes,
            in_batch,
        } = session;
        let root = Path::new(anchor["root"].as_str().unwrap());
        let cwd = Path::new(anchor["cwd"].as_str().unwrap());
        let older = if page["hasOlder"] == true && page["startSeq"].is_i64() {
            json!({"epoch":page["epoch"], "seq":page["startSeq"]})
        } else {
            Value::Null
        };
        let source = self.node(
            "session",
            title,
            json!({"anchor":anchor, "date":date, "older":older}),
        );
        self.sessions
            .insert(anchor["id"].as_str().unwrap().to_owned(), source);
        if in_batch {
            self.browse.push(source);
        }
        let mut edits = Vec::new();
        let mut remaining = 192 * 1024usize;
        let mut count = 0;
        for row in page["rows"].as_array().into_iter().flatten().rev() {
            let item = &row["item"];
            if item["type"] == "tool_call" {
                paths::changes(root, cwd, item, &mut edits);
                continue;
            }
            let Some((kind, body, seq)) = message(row) else {
                continue;
            };
            if body.len() > remaining {
                self.partial = true;
                continue;
            }
            remaining -= body.len();
            let id = self.node(kind, body.to_owned(), json!({"source":source, "date":row["timestamp"], "cursor":{"epoch":page["epoch"], "seq":seq}}));
            self.connect(source, id, "message", None);
            self.references(id, source);
            count += 1;
            if count <= 2 {
                self.browse.push(id);
            }
        }
        for loc in edits {
            self.file(source, source, loc, "edit");
        }
        self.notes(notes);
    }

    pub(super) fn render(mut self, query: &str) -> Value {
        let texts: Vec<_> = self.nodes.iter().map(|node| node.body.as_str()).collect();
        let scores = search::rank(query, &texts);
        let mut hits = if query.is_empty() {
            // Keep repeated notes from any one session from crowding out
            // conversations in the initial project overview.
            self.browse
                .sort_by_key(|&i| self.nodes[i].data["scope"].is_string());
            std::mem::take(&mut self.browse)
        } else {
            let mut ids: Vec<_> = (0..scores.len())
                .filter(|&i| scores[i].score > 0.)
                .collect();
            ids.sort_by(|&a, &b| scores[b].score.total_cmp(&scores[a].score));
            ids
        };
        let total = hits.len();
        hits.truncate(MAX_HITS);
        // Keep session roots, approved notes, edits and a small neighborhood
        // even on a miss. Network size depends on the selection, not row sizes.
        let mut keep: HashSet<_> = hits.iter().copied().collect();
        let mut quota = HashMap::<(usize, bool), usize>::new();
        for (i, node) in self.nodes.iter().enumerate() {
            match node.kind {
                "session" => {
                    keep.insert(i);
                }
                "file" => {}
                _ => {
                    let source = node.data["source"]
                        .as_u64()
                        .map_or(usize::MAX, |n| n as usize);
                    let note = node.data["scope"].is_string();
                    let count = quota.entry((source, note)).or_default();
                    if *count < if source == usize::MAX { 12 } else { 3 } {
                        keep.insert(i);
                    }
                    *count += 1;
                }
            }
        }
        // Expand one hop through shared files, preferring explicit path hits,
        // then mentions in matching messages. Avoid a giant star from a file
        // touched in hundreds of rows.
        let mut files: HashSet<_> = hits
            .iter()
            .copied()
            .filter(|&i| self.nodes[i].kind == "file")
            .collect();
        for edge in &self.edges {
            if edge.kind == "mention" && keep.contains(&edge.from) {
                files.insert(edge.to);
            }
        }
        let mut retained = HashMap::<usize, usize>::new();
        let mut extra = 0;
        for edge in &self.edges {
            if edge.kind == "mention" && files.contains(&edge.to) && !keep.contains(&edge.from) {
                let count = retained.entry(edge.to).or_default();
                if *count < 4 && extra < 48 {
                    keep.insert(edge.from);
                    extra += 1;
                    *count += 1;
                }
            }
        }
        for edge in &self.edges {
            if edge.kind == "edit" || edge.kind == "mention" && keep.contains(&edge.from) {
                keep.insert(edge.to);
            }
        }
        let mut indices = HashMap::new();
        let mut nodes = Vec::with_capacity(keep.len());
        for (i, mut node) in self.nodes.into_iter().enumerate() {
            if !keep.contains(&i) {
                continue;
            }
            indices.insert(i, nodes.len());
            let data = &mut node.data;
            if let Some(source) = data["source"].as_u64() {
                data["source"] = json!(indices[&(source as usize)]);
            }
            data["kind"] = json!(node.kind);
            data["text"] = Value::String(if node.kind == "file" {
                node.body
            } else {
                excerpt(&node.body, scores[i].offset)
            });
            if !scores[i].evidence.is_empty() {
                data["terms"] = json!(scores[i].evidence);
                data["related"] = json!(scores[i].related);
            }
            nodes.push(node.data);
        }
        let edges: Vec<_> = self
            .edges
            .into_iter()
            .filter_map(|e| {
                Some(json!([
                    indices.get(&e.from)?,
                    indices.get(&e.to)?,
                    e.kind,
                    e.line
                ]))
            })
            .collect();
        let hits: Vec<_> = hits.into_iter().map(|i| indices[&i]).collect();
        json!({"nodes":nodes, "edges":edges, "hits":hits, "total":total, "partial":self.partial})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_start_near_the_match_without_splitting_utf8() {
        let prefix = "앞부분 ".repeat(400);
        let body = format!("{prefix}네트워크 재시도");
        let preview = excerpt(&body, prefix.len());
        assert!(preview.starts_with('…') && preview.ends_with("네트워크 재시도"));
    }
}
