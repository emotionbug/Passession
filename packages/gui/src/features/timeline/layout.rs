//! Port of `stream/stream_layout.dart` (agent-stream/turn-membership.ts,
//! spacing.ts, layout.ts footer hosts and tool-calls/detail-level grouping).

use super::json::*;
use crate::features::settings::RequestUsageMode;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// One rendered stream row: a timeline entry, a run of consecutive tool
/// calls hosted by its latest call, or (turns level) the
/// summary of a finished turn's work.
#[derive(Clone, Debug)]
pub struct StreamRow {
    /// The rendered entry; for a group, the run's latest call; for a turn
    /// summary, a `turn_summary` item in the turn.
    pub entry: Rc<Value>,
    /// Every call of the run, oldest first.
    pub group: Option<Rc<Vec<Rc<Value>>>>,
    /// Turn summary: the work it stands for.
    pub fold: Option<Rc<TurnFold>>,
    pub usage: RowUsage,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum RowUsage {
    #[default]
    Hidden,
    /// Individual requests, including those inside a tool group.
    Each,
    /// A single disclosure below the finished turn's last row.
    Turn(Rc<UsageFacts>),
}

/// Numbers displayed in chat, not a copy of the provider's JSON payload.
/// Missing measurements must stay distinct from reported zeros.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageFacts {
    pub request_count: Option<usize>,
    pub total: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub cost: Option<f64>,
    pub cache_hit: Option<f64>,
    pub rate: Option<f64>,
    pub duration_ms: Option<f64>,
    pub ttft_ms: Option<f64>,
}

impl UsageFacts {
    pub fn request(facts: &Value) -> Self {
        Self {
            request_count: None,
            total: facts["totalTokens"].as_u64(),
            input: facts["inputTokens"].as_u64(),
            output: facts["outputTokens"].as_u64(),
            cache_read: facts["cacheReadTokens"].as_u64(),
            cache_write: facts["cacheWriteTokens"].as_u64(),
            cost: facts["totalCostUsd"].as_f64(),
            cache_hit: facts["cacheHitRatio"].as_f64(),
            rate: facts["tokensPerSecond"].as_f64(),
            duration_ms: facts["durationMs"].as_f64(),
            ttft_ms: facts["ttftMs"].as_f64(),
        }
    }

    /// Count the source requests before folding or grouping. A partial sum
    /// isn't a total, and per-request rates and latencies aren't additive.
    fn turn(turn: &[Rc<Value>]) -> Option<Self> {
        fn sum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            a?.checked_add(b?)
        }
        let mut requests = turn
            .iter()
            .filter_map(|entry| entry["item"].get("ompRequest"));
        let mut total = Self::request(requests.next()?);
        let mut count = 1;
        for facts in requests {
            let next = Self::request(facts);
            count += 1;
            total = Self {
                total: sum(total.total, next.total),
                input: sum(total.input, next.input),
                output: sum(total.output, next.output),
                cache_read: sum(total.cache_read, next.cache_read),
                cache_write: sum(total.cache_write, next.cache_write),
                cost: total.cost.zip(next.cost).map(|(a, b)| a + b),
                ..Self::default()
            };
        }
        if count > 1
            && let Some(cost) = total.cost
            && cost >= 1e-12
        {
            // Keep sub-cent costs without printing floating-point addition noise.
            total.cost = Some((cost * 1e12).round() / 1e12);
        }
        total.request_count = Some(count);
        Some(total)
    }
}

/// A finished turn's work before its last reply, folded behind one row under
/// the prompt (agent-stream/turn-collapse/model.ts collapseTurns).
#[derive(Clone, Debug, PartialEq)]
pub struct TurnFold {
    /// The prompt's identity, which keeps the turn open or closed.
    pub key: String,
    /// The folded entries, oldest first: messages, reasoning and tool calls.
    pub entries: Vec<Rc<Value>>,
    /// The folded rows show below the summary.
    pub open: bool,
}

/// How the timeline shows the agent's work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailLevel {
    /// Individual entries, with related OMP activity grouped.
    Detailed,
    /// Consecutive tool calls share one row.
    Overview,
    /// A finished turn shows its prompt, one summary row and its last reply.
    Turns,
}

impl DetailLevel {
    /// The `toolCallDetailLevel` preference; finished turns fold unless set.
    pub fn from_preference(value: &Value) -> Self {
        match value.as_str() {
            Some("detailed") => Self::Detailed,
            Some("overview") => Self::Overview,
            _ => Self::Turns,
        }
    }
}

impl StreamRow {
    pub fn kind(&self) -> &str {
        stream_kind(Some(&self.entry))
    }

    /// A side answer or command notice can arrive long after the last model
    /// turn. It isn't the end of that turn or a host for its usage and actions.
    pub(super) fn out_of_band(&self) -> bool {
        super::fold::out_of_band(&self.entry)
    }

    pub(super) fn sources(&self) -> &[Rc<Value>] {
        self.group
            .as_deref()
            .map_or_else(|| std::slice::from_ref(&self.entry), Vec::as_slice)
    }

    pub fn usage_facts(&self) -> Option<UsageFacts> {
        match &self.usage {
            RowUsage::Each if self.group.is_none() => self.entry["item"]
                .get("ompRequest")
                .map(UsageFacts::request),
            RowUsage::Turn(facts) => Some(**facts),
            _ => None,
        }
    }

    /// grouping.ts createRun: a run is identified by its first call.
    pub fn group_id(&self) -> String {
        match &self.group {
            Some(group) => str_of(get(get(&group[0], "item"), "callId")).to_owned(),
            None => String::new(),
        }
    }
}

pub fn stream_kind(entry: Option<&Value>) -> &str {
    entry
        .map(|e| str_of(get(get(e, "item"), "type")))
        .unwrap_or("")
}

/// An OMP terminal suffix can arrive after a tool or steering message separated
/// it from the text. Its disclosure is not a reply, copy source or fork target.
pub(super) fn usage_only(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("assistant_message" | "reasoning")
    ) && item.get("ompRequest").is_some()
        && str_of(&item["text"]).trim_start().is_empty()
}

pub(super) fn is_reply(entry: &Value) -> bool {
    let item = &entry["item"];
    item["type"] == "assistant_message" && !usage_only(item)
}

/// projection.ts visibleToolCallItems: approval UI owns pending plans.
/// A side question's command receipt repeats what its marker already shows.
pub fn is_visible_stream_entry(entry: &Value) -> bool {
    let item = get(entry, "item");
    if get(item, "type") != "tool_call" {
        return !super::aside::is_receipt(item);
    }
    let name = get(item, "name");
    name != "ExitPlanMode" && !(name == "plan_approval" && get(item, "status") == "running")
}

pub(super) fn side_answer(item: &Value) -> bool {
    matches!(
        item["metadata"]["source"].as_str(),
        Some("omp_btw" | "omp_btw_inject")
    )
}

/// Plans, side answers and speak calls stay standalone, including in overview.
pub fn is_groupable_tool_call(entry: &Value) -> bool {
    let item = get(entry, "item");
    if get(item, "type") != "tool_call" {
        return false;
    }
    get(get(item, "detail"), "type") != "plan"
        && !str_of(get(item, "name"))
            .trim()
            .eq_ignore_ascii_case("speak")
        && !side_answer(item)
}

/// stream.ts reduceTimelineToolCall: a Claude `TodoWrite` call becomes a task
/// list entry; None when its input does not parse (the original drops it).
fn todo_write_as_todo(entry: &Rc<Value>, fallback_provider: &str) -> Option<Rc<Value>> {
    let item = get(entry, "item");
    if get(item, "type") != "tool_call" {
        return Some(entry.clone());
    }
    let provider = str_or(get(entry, "provider"), fallback_provider);
    // Every tool call of every rebuild passes here: only Claude's are normalized.
    if provider != "claude" {
        return Some(entry.clone());
    }
    let name = str_of(get(item, "name")).trim().to_lowercase();
    let mut normalized = String::with_capacity(name.len());
    let mut last_sep = false;
    for c in name.chars() {
        if c == '.' || c == '-' || c.is_whitespace() {
            if !last_sep {
                normalized.push('_');
            }
            last_sep = true;
        } else {
            normalized.push(c);
            last_sep = false;
        }
    }
    if normalized != "todowrite" && normalized != "todo_write" {
        return Some(entry.clone());
    }
    let detail = get(item, "detail");
    let input = if get(detail, "type") == "unknown" {
        get(detail, "input")
    } else {
        &Value::Null
    };
    let todos = get(input, "todos").as_array()?;
    let mut tasks = Vec::new();
    for todo in todos {
        let content = get(todo, "content").as_str()?;
        let status = str_of(get(todo, "status"));
        if !matches!(status, "pending" | "in_progress" | "completed") {
            return None;
        }
        let active = get(todo, "activeForm")
            .as_str()
            .map(str::trim)
            .unwrap_or("");
        let text = if !active.is_empty() {
            active.to_owned()
        } else {
            content.trim().to_owned()
        };
        let text = if text.is_empty() {
            content.to_owned()
        } else {
            text
        };
        tasks.push(json!({"text": text, "completed": status == "completed"}));
    }
    let mut next = map(entry).clone();
    next.insert(
        "item".into(),
        json!({"type": "todo", "provider": provider, "items": tasks}),
    );
    Some(Rc::new(Value::Object(next)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolRun {
    Wait,
    Files,
    Overview,
    /// Side questions asked back to back share one marker.
    Aside,
}

fn tool_run(
    entry: &Value,
    omp: bool,
    overview: bool,
    previous: Option<ToolRun>,
) -> Option<ToolRun> {
    let item = &entry["item"];
    if super::aside::is_turn(item) {
        return Some(ToolRun::Aside);
    }
    if !is_groupable_tool_call(entry) {
        return None;
    }
    if omp {
        let metadata = &item["metadata"];
        if item["name"] == "wait"
            || (previous == Some(ToolRun::Wait) && metadata["customType"] == "async-notify")
        {
            return Some(ToolRun::Wait);
        }
        let detail = &item["detail"];
        let file = matches!(detail["type"].as_str(), Some("edit" | "write"))
            && non_empty_str(&detail["filePath"]).is_some_and(|path| !path.contains("://"));
        if file || !list(&metadata["ompFileChanges"]).is_empty() {
            return Some(ToolRun::Files);
        }
    }
    overview.then_some(ToolRun::Overview)
}

/// An identified turn may start before its first row arrives. Only anonymous
/// activity and a page with newer rows outstanding have to use the last row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamTail<'a> {
    Complete,
    Unfinished(Option<&'a str>),
}

fn turn_id(entry: &Value) -> Option<&str> {
    non_empty_str(&entry["turnId"])
}

/// A notice without an ID neither starts a turn nor erases the last known ID.
/// An unidentified user message still starts a legacy turn. Use these exact
/// boundaries for folding, usage and timing.
fn canonical_turns<'a, T>(
    mut rows: &'a [T],
    entry: fn(&T) -> &Value,
    tail: StreamTail<'a>,
) -> impl Iterator<Item = (&'a [T], bool)> {
    // A queued prompt is not evidence that the previous turn ended.
    let last_recorded = match tail {
        StreamTail::Complete => None,
        StreamTail::Unfinished(_) => rows.iter().rposition(|r| {
            let e = entry(r);
            e["seqStart"].is_i64() || stream_kind(Some(e)) != "user_message"
        }),
    };
    let mut end = 0;
    std::iter::from_fn(move || {
        let mut id = turn_id(entry(rows.first()?));
        let mut len = 1;
        for row in &rows[1..] {
            let next = entry(row);
            let next_id = turn_id(next);
            if match (id, next_id) {
                (Some(a), Some(b)) => a != b,
                _ => stream_kind(Some(next)) == "user_message",
            } {
                break;
            }
            id = id.or(next_id);
            len += 1;
        }
        let (turn, rest) = rows.split_at(len);
        rows = rest;
        end += len;
        let complete = match (tail, id) {
            (StreamTail::Complete, _) => true,
            (StreamTail::Unfinished(Some(active)), Some(id)) => active != id,
            _ => last_recorded.is_some_and(|last| end <= last),
        };
        Some((turn, complete))
    })
}

pub fn build_stream_rows(
    entries: &[Rc<Value>],
    level: DetailLevel,
    provider: &str,
    mut is_open: impl FnMut(&str, &[Rc<Value>]) -> bool,
    tail: StreamTail<'_>,
    usage: RequestUsageMode,
    has_older: bool,
) -> Vec<StreamRow> {
    let overview = level == DetailLevel::Overview;
    let each = usage == RequestUsageMode::Each;
    let mut rows = Vec::with_capacity(entries.len());
    if level != DetailLevel::Turns && usage != RequestUsageMode::Turn {
        append_rows(&mut rows, entries, provider, overview, each);
        return rows;
    }

    let mut start = 0;
    for (turn, complete) in canonical_turns(entries, Rc::as_ref, tail) {
        let first = rows.len();
        append_rows(&mut rows, turn, provider, overview, each);
        if complete {
            // A single visible response may span multiple canonical turns.
            // Folding one must never hide another turn's reply or summary.
            if level == DetailLevel::Turns {
                fold_turn(&mut rows, first, &mut is_open);
            }
            if usage == RequestUsageMode::Turn
                && (start > 0 || !has_older || stream_kind(Some(&turn[0])) == "user_message")
                && let Some(facts) = UsageFacts::turn(turn)
            {
                let usage = RowUsage::Turn(Rc::new(facts));
                if let Some(host) = rows[first..]
                    .iter_mut()
                    .rfind(|r| r.kind() != "todo" && !r.out_of_band())
                {
                    host.usage = usage;
                } else if let Some(source) = turn.iter().rev().find(|e| usage_only(&e["item"])) {
                    // A promptless, textless request still has a measured cost.
                    rows.push(StreamRow {
                        entry: source.clone(),
                        group: None,
                        fold: None,
                        usage,
                    });
                }
            }
        }
        start += turn.len();
    }
    rows
}

fn append_rows(
    rows: &mut Vec<StreamRow>,
    entries: &[Rc<Value>],
    provider: &str,
    overview: bool,
    show_each: bool,
) {
    let mut previous = None;
    for source in entries {
        let item = &source["item"];
        let has_usage = item.get("ompRequest").is_some();
        if !show_each && has_usage && usage_only(item) {
            continue;
        }
        let Some(entry) = todo_write_as_todo(source, provider) else {
            previous = None;
            continue;
        };
        if !is_visible_stream_entry(&entry) {
            // A side question's hidden receipt sits between it and the one before.
            if !super::aside::is_receipt(&entry["item"]) {
                previous = None;
            }
            continue;
        }
        if let Some(row) = rows.last()
            && (entry["turnId"] != row.entry["turnId"]
                || str_or(&entry["provider"], provider) != str_or(&row.entry["provider"], provider))
        {
            previous = None;
        }
        let omp = provider == "omp" || entry["provider"] == "omp";
        let run = tool_run(&entry, omp, overview, previous);
        let item = &entry["item"];
        let sealed = run == Some(ToolRun::Wait)
            && (matches!(item["status"].as_str(), Some("failed" | "canceled"))
                || item["metadata"]["ompWaitOpen"] == false);
        if run.is_some() && previous == run {
            let row = rows.last_mut().expect("previous tool run");
            let group = row
                .group
                .get_or_insert_with(|| Rc::new(vec![row.entry.clone()]));
            Rc::make_mut(group).push(entry.clone());
            row.entry = entry;
            if show_each && has_usage {
                row.usage = RowUsage::Each;
            }
        } else {
            rows.push(StreamRow {
                group: (overview && run.is_some_and(|run| run != ToolRun::Aside))
                    .then(|| Rc::new(vec![entry.clone()])),
                entry,
                fold: None,
                usage: if show_each && has_usage {
                    RowUsage::Each
                } else {
                    RowUsage::Hidden
                },
            });
        }
        previous = if sealed { None } else { run };
    }
}

/// Messages the provider accepted but has not read yet (the agent's `queuedMessages`), as
/// pending user rows, leaving out those already `recorded`. The provider records each one in
/// the timeline where the agent reads it, which also takes it off the queue.
pub fn queued_messages(agent: &Value, recorded: &HashSet<String>) -> Vec<Value> {
    list(get(agent, "queuedMessages"))
        .iter()
        .filter_map(|message| {
            let client = get(message, "clientMessageId").as_str();
            if client.is_some_and(|id| recorded.contains(id)) {
                return None;
            }
            let mut item = json!({"type": "user_message", "text": str_of(get(message, "text"))});
            let mut entry = json!({"pending": true, "queued": true});
            if let Some(client) = client {
                item["clientMessageId"] = json!(client);
                entry["clientMessageId"] = json!(client);
            }
            entry["item"] = item;
            Some(entry)
        })
        .collect()
}

/// The identity a turn's fold is kept under: its prompt's sequence, else its
/// client message id.
pub fn turn_key(prompt: &Value) -> Option<String> {
    if let Some(seq) = get(prompt, "seqStart").as_i64() {
        return Some(format!("seq:{seq}"));
    }
    get(get(prompt, "item"), "clientMessageId")
        .as_str()
        .map(|client| format!("client:{client}"))
}

/// Fold only the work before this finished turn's last reply. The caller
/// appends one turn at a time, so insertion never shifts later turns.
fn fold_turn(
    rows: &mut Vec<StreamRow>,
    start: usize,
    is_open: &mut impl FnMut(&str, &[Rc<Value>]) -> bool,
) {
    let turn = &rows[start..];
    if turn.len() < 3 || turn[0].kind() != "user_message" {
        return;
    }
    let Some(reply) = turn
        .iter()
        .rposition(|row| is_reply(&row.entry))
        .filter(|&i| i > 1)
    else {
        return;
    };
    let Some(key) = turn_key(&turn[0].entry) else {
        return;
    };
    let work = |row: &StreamRow| {
        !matches!(row.kind(), "compaction" | "user_message")
            && !row.out_of_band()
            && !side_answer(&row.entry["item"])
    };
    let entries: Vec<_> = turn[1..reply]
        .iter()
        .filter(|row| work(row))
        .flat_map(StreamRow::sources)
        .cloned()
        .collect();
    let Some(last) = entries.last() else { return };
    let mut summary = json!({"item": {"type": "turn_summary"}});
    for field in ["turnId", "timestamp"] {
        let source = if field == "turnId" { &entries[0] } else { last };
        if !get(source, field).is_null() {
            summary[field] = get(source, field).clone();
        }
    }
    let open = is_open(&key, &entries);
    if !open {
        rows.extract_if(start + 1..start + reply, |row| work(row))
            .for_each(drop);
    }
    rows.insert(
        start + 1,
        StreamRow {
            entry: Rc::new(summary),
            group: None,
            fold: Some(Rc::new(TurnFold { key, entries, open })),
            usage: RowUsage::Hidden,
        },
    );
}

/// The assistant messages of `rows`, oldest first, including those a closed
/// turn summary folds away.
pub fn response_messages(rows: &[StreamRow]) -> impl Iterator<Item = &Rc<Value>> + Clone {
    rows.iter()
        .flat_map(|row| {
            let folded = row
                .fold
                .as_deref()
                .filter(|fold| !fold.open)
                .map_or(&[][..], |fold| fold.entries.as_slice());
            folded.iter().chain(std::iter::once(&row.entry))
        })
        .filter(|entry| is_reply(entry))
}

pub fn is_tool_sequence_entry(entry: Option<&Value>) -> bool {
    matches!(
        stream_kind(entry),
        "tool_call" | "reasoning" | "todo" | "turn_summary"
    )
}

/// A visible response crosses autonomous turns, not human prompts. A
/// steering message stays in that response even after an unlabelled notice.
fn continues_response(rows: &[StreamRow], next: usize) -> bool {
    if rows[next].kind() != "user_message" {
        return true;
    }
    let Some(id) = turn_id(&rows[next].entry) else {
        return false;
    };
    for row in rows[..next].iter().rev() {
        if let Some(previous) = turn_id(&row.entry) {
            return previous == id;
        }
        if row.kind() == "user_message" {
            break;
        }
    }
    false
}

/// Completed footers need only their own immutable replies, ending at the fork host.
#[derive(Clone)]
pub enum Response {
    Single(Rc<Value>),
    Multiple(Rc<Vec<Rc<Value>>>),
}

impl Response {
    pub(super) fn sources(&self) -> &[Rc<Value>] {
        match self {
            Self::Single(entry) => std::slice::from_ref(entry),
            Self::Multiple(entries) => entries,
        }
    }

    pub(super) fn same_sources(
        &self,
        other: &Self,
        same: impl Fn(&Rc<Value>, &Rc<Value>) -> bool,
    ) -> bool {
        match (self, other) {
            (Self::Single(a), Self::Single(b)) => same(a, b),
            (Self::Multiple(a), Self::Multiple(b)) => {
                Rc::ptr_eq(a, b)
                    || (a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same(a, b)))
            }
            _ => false,
        }
    }
}

pub(super) fn response_sources(rows: &[StreamRow], host: usize) -> Response {
    let response = rows.get(..=host).unwrap_or_default();
    let mut first = response.len().saturating_sub(1);
    while first > 0 && continues_response(response, first) {
        first -= 1;
    }
    // Most turns have one reply. Don't allocate a collection per footer.
    let mut sources = response_messages(&response[first..]).cloned();
    match (sources.next(), sources.next()) {
        (Some(reply), None) => Response::Single(reply),
        (Some(first), Some(second)) => {
            let mut replies = vec![first, second];
            replies.extend(sources);
            Response::Multiple(Rc::new(replies))
        }
        _ => Response::Multiple(Rc::default()),
    }
}

/// spacing.ts getGapBetweenStreamItems.
pub fn gap_between_stream_items(entry: Option<&Value>, below: Option<&Value>) -> f64 {
    if entry.is_none() || below.is_none() {
        return 0.0;
    }
    let kind = stream_kind(entry);
    let next = stream_kind(below);
    if kind == "user_message" && next == "user_message" {
        return 4.0;
    }
    if kind == "user_message" && next == "assistant_message" {
        return 0.0;
    }
    if is_tool_sequence_entry(entry) && is_tool_sequence_entry(below) {
        return 0.0;
    }
    if kind == "user_message" && is_tool_sequence_entry(below) {
        return 16.0;
    }
    if kind == "assistant_message" && is_tool_sequence_entry(below) {
        return 4.0;
    }
    if is_tool_sequence_entry(entry) && next == "assistant_message" {
        return 4.0;
    }
    16.0
}

/// layout.ts findLatestAssistantInResponse.
pub fn latest_assistant_in_response(rows: &[StreamRow], start: usize) -> Option<usize> {
    for (index, row) in rows.get(..=start)?.iter().enumerate().rev() {
        if is_reply(&row.entry) {
            return Some(index);
        }
        if !continues_response(rows, index) {
            break;
        }
    }
    None
}

/// Preserve independent Markdown documents (e.g. a missing closing fence in
/// one reply must not swallow the next). Only parse when the button is used.
#[derive(Debug, PartialEq)]
pub struct ResponseCopy {
    pub text: String,
    boundaries: Vec<usize>,
}

impl ResponseCopy {
    pub fn html(&self, workspace_root: Option<&str>) -> String {
        let mut start = 0;
        super::markdown::copy::documents(
            self.boundaries
                .iter()
                .copied()
                .chain([self.text.len()])
                .map(|end| {
                    let source = &self.text[start..end];
                    start = end + 2;
                    source
                }),
            workspace_root,
        )
    }
}

/// Retain clipboard text by immutable response sources, not by each frame.
#[derive(Default)]
pub struct ResponseCopyCache {
    cached: Option<(Response, Arc<ResponseCopy>)>,
}

impl ResponseCopyCache {
    pub fn payload(&mut self, response: &Response) -> Arc<ResponseCopy> {
        if let Some((previous, text)) = &mut self.cached
            && previous.same_sources(response, Rc::ptr_eq)
        {
            if let (Response::Multiple(old), Response::Multiple(new)) = (previous, response)
                && !Rc::ptr_eq(old, new)
            {
                *old = new.clone();
            }
            return text.clone();
        }
        let sources = response.sources();
        let bytes = sources
            .iter()
            .map(|entry| str_of(&entry["item"]["text"]).len())
            .sum::<usize>()
            + sources.len().saturating_sub(1) * 2;
        let mut boundaries = Vec::with_capacity(sources.len().saturating_sub(1));
        let mut text = String::with_capacity(bytes);
        for (index, entry) in sources.iter().enumerate() {
            if index > 0 {
                boundaries.push(text.len());
                text.push_str("\n\n");
            }
            text.push_str(str_of(&entry["item"]["text"]));
        }
        let copy = Arc::new(ResponseCopy { text, boundaries });
        self.cached = Some((response.clone(), copy.clone()));
        copy
    }
}

/// layout.ts resolveCompletedFooter.
pub fn completed_footer_host(
    rows: &[StreamRow],
    index: usize,
    auxiliary_host: Option<usize>,
) -> Option<usize> {
    if rows[index].kind() == "user_message" || rows[index].out_of_band() {
        return None;
    }
    let mut next = index + 1;
    while rows.get(next).is_some_and(StreamRow::out_of_band) {
        next += 1;
    }
    if next == rows.len() || continues_response(rows, next) {
        return None;
    }
    let host = latest_assistant_in_response(rows, index)?;
    (Some(host) != auxiliary_host).then_some(host)
}

/// layout.ts resolveAuxiliaryTurnFooter.
pub fn auxiliary_footer_host(rows: &[StreamRow], turn_active: bool) -> Option<usize> {
    if turn_active || rows.is_empty() {
        return None;
    }
    latest_assistant_in_response(rows, rows.len() - 1)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TurnTiming {
    /// Unix milliseconds; None for a turn without a visible prompt.
    pub started_at: Option<i64>,
    pub completed_at: i64,
}

pub fn parse_time(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|t| t.timestamp_millis())
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|t| t.and_utc().timestamp_millis())
        })
}

/// timeline/turn-time.ts deriveStreamTurnTiming.
pub fn derive_turn_timing(rows: &[StreamRow], tail: StreamTail<'_>) -> HashMap<usize, TurnTiming> {
    let mut timing = HashMap::new();
    let mut end = 0;
    let timestamp = |row: &StreamRow| parse_time(get(&row.entry, "timestamp"));
    for (turn, complete) in canonical_turns(rows, |row| &row.entry, tail) {
        let start = end;
        end += turn.len();
        if !complete {
            continue;
        }

        // This runs on every stream rebuild. Only a finished turn with a reply
        // needs dates, and only its prompt and last valid timestamp matter.
        let mut assistants = turn
            .iter()
            .enumerate()
            .filter(|(_, row)| is_reply(&row.entry))
            .peekable();
        if assistants.peek().is_none() {
            continue;
        }
        let Some(completed_at) = turn
            .iter()
            .rev()
            .filter(|row| !row.out_of_band())
            .find_map(timestamp)
        else {
            continue;
        };
        let started_at = if turn[0].kind() == "user_message" {
            timestamp(&turn[0])
        } else {
            None
        };
        let times = TurnTiming {
            started_at,
            completed_at,
        };
        for (index, _) in assistants {
            timing.insert(start + index, times);
        }
    }
    timing
}

#[cfg(test)]
mod response_copy_tests {
    use super::*;

    fn row(kind: &str, text: &str, turn: &str) -> StreamRow {
        StreamRow {
            entry: Rc::new(json!({"turnId": turn, "item": {"type": kind, "text": text}})),
            group: None,
            fold: None,
            usage: RowUsage::Hidden,
        }
    }

    #[test]
    fn response_copy_tracks_prepends_replacements_and_response_boundaries() {
        let tail = row("assistant_message", "계속", "current");
        let initial = Rc::new(vec![tail.clone()]);
        let mut cache = ResponseCopyCache::default();
        let original = cache.payload(&response_sources(&initial, 0));
        assert_eq!(original.text, "계속");

        let expanded = Rc::new(vec![
            row("assistant_message", "다른 응답", "older"),
            row("user_message", "질문", "current"),
            row("assistant_message", "앞부분", "current"),
            tail,
        ]);
        assert_eq!(
            cache.payload(&response_sources(&expanded, 3)).text,
            "앞부분\n\n계속"
        );
        assert_eq!(original.text, "계속");

        let mut changed = (*expanded).clone();
        changed[3] = row("assistant_message", "수정된 끝", "current");
        let changed = Rc::new(changed);
        assert_eq!(
            cache.payload(&response_sources(&changed, 3)).text,
            "앞부분\n\n수정된 끝"
        );
        assert_eq!(
            cache.payload(&response_sources(&changed, 0)).text,
            "다른 응답"
        );
        assert_eq!(
            cache
                .payload(&response_sources(&changed, changed.len()))
                .text,
            ""
        );

        let fenced = vec![
            row("assistant_message", "```rust\ncode", "t"),
            row("assistant_message", "## **title**", "t"),
        ];
        let copy = cache.payload(&response_sources(&fenced, 1));
        assert_eq!(copy.text, "```rust\ncode\n\n## **title**");
        assert!(
            copy.html(None)
                .ends_with("code</code></pre><h2><strong>title</strong></h2>")
        );
    }
}

#[cfg(test)]
mod turn_fold_tests {
    use super::*;

    fn entry(seq: Option<i64>, turn: &str, kind: &str, text: &str) -> Rc<Value> {
        let mut value = json!({"turnId": turn, "item": {"type": kind, "text": text}});
        if let Some(seq) = seq {
            value["seqStart"] = json!(seq);
        }
        Rc::new(value)
    }

    /// Each row as `kind:text`, a summary as `fold:<key>:<folded count>`.
    fn shape(rows: &[StreamRow]) -> Vec<String> {
        rows.iter()
            .map(|row| match &row.fold {
                Some(fold) => format!("fold:{}:{}", fold.key, fold.entries.len()),
                None => format!(
                    "{}:{}",
                    row.kind(),
                    str_of(get(get(&row.entry, "item"), "text"))
                ),
            })
            .collect()
    }

    fn build(entries: &[Rc<Value>], open: &[&str], running: bool) -> Vec<StreamRow> {
        build_stream_rows(
            entries,
            DetailLevel::Turns,
            "omp",
            |key, _| open.contains(&key),
            if running {
                StreamTail::Unfinished(None)
            } else {
                StreamTail::Complete
            },
            RequestUsageMode::Turn,
            false,
        )
    }

    fn omp_call(id: &str, turn: &str, name: &str, status: &str, metadata: Value) -> Rc<Value> {
        let kind = match name {
            "edit" => "edit",
            "write" => "write",
            "bash" => "shell",
            _ => "plain_text",
        };
        Rc::new(json!({"turnId":turn,"item":{"type":"tool_call","callId":id,
            "name":name,"status":status,"metadata":metadata,"detail":{"type":kind,"filePath":id}}}))
    }

    #[test]
    fn omp_btw_answers_are_visible_between_grouped_tools_and_after_the_turn_folds() {
        let entries = [
            entry(Some(1), "main", "user_message", "build"),
            omp_call("a", "main", "read", "completed", Value::Null),
            omp_call("q", "", "BTW", "completed", json!({"source":"omp_btw"})),
            omp_call("b", "main", "bash", "completed", Value::Null),
            omp_call(
                "i",
                "main",
                "BTW → main",
                "completed",
                json!({"source":"omp_btw_inject"}),
            ),
            entry(Some(6), "main", "assistant_message", "done"),
        ];
        for level in [DetailLevel::Turns, DetailLevel::Overview] {
            let rows = build_stream_rows(
                &entries,
                level,
                "omp",
                |_, _| false,
                StreamTail::Complete,
                RequestUsageMode::Turn,
                false,
            );
            for aside in [&entries[2], &entries[4]] {
                assert!(
                    rows.iter()
                        .any(|r| Rc::ptr_eq(&r.entry, aside) && r.group.is_none())
                );
            }
            if level == DetailLevel::Turns {
                assert_eq!(
                    rows[1].fold.as_ref().unwrap().entries,
                    [entries[1].clone(), entries[3].clone()]
                );
            }
        }
    }

    #[test]
    fn side_questions_asked_back_to_back_share_one_marker_across_their_hidden_receipts() {
        let side = |id| omp_call(id, "", "BTW", "completed", json!({"source":"omp_btw"}));
        let receipt = |text: &str| {
            Rc::new(
                json!({"turnId":"","item":{"type":"notification","level":"info",
                "message":text,"metadata":{"outOfBand":true}}}),
            )
        };
        let entries = [
            entry(Some(1), "main", "user_message", "build"),
            entry(Some(2), "main", "assistant_message", "done"),
            receipt("/btw why"),
            side("q1"),
            receipt("/btw-reply @t more"),
            side("q2"),
            receipt("/btw-history"),
            side("q3"),
        ];
        for level in [DetailLevel::Turns, DetailLevel::Overview] {
            let rows = build_stream_rows(
                &entries,
                level,
                "omp",
                |_, _| false,
                StreamTail::Complete,
                RequestUsageMode::Turn,
                false,
            );
            let sides: Vec<_> = rows
                .iter()
                .filter(|row| crate::features::timeline::aside::is_turn(&row.entry["item"]))
                .map(|row| row.sources().len())
                .collect();
            // The history listing keeps its row and so ends the run.
            assert_eq!(sides, [2, 1]);
            assert!(Rc::ptr_eq(&rows[2].entry, &entries[5]));
            assert!(
                !rows
                    .iter()
                    .any(|row| row.entry["item"]["message"] == "/btw why")
            );
        }
    }

    #[test]
    fn omp_wait_runs_preserve_polls_notices_failures_and_boundaries() {
        let poll = |id, turn| omp_call(id, turn, "wait", "completed", json!({"ompWaitOpen":true}));
        let entries = [
            poll("a", "1"),
            omp_call(
                "n",
                "1",
                "async-notify",
                "completed",
                json!({"customType":"async-notify"}),
            ),
            omp_call("b", "1", "wait", "failed", Value::Null),
            poll("c", "1"),
            omp_call("d", "1", "wait", "completed", json!({"ompWaitOpen":false})),
            poll("e", "1"),
            poll("f", "2"),
            omp_call("r", "2", "read", "completed", Value::Null),
            poll("g", "2"),
            omp_call("h", "2", "wait", "running", Value::Null),
        ];
        for level in [
            DetailLevel::Detailed,
            DetailLevel::Turns,
            DetailLevel::Overview,
        ] {
            let rows = build_stream_rows(
                &entries,
                level,
                "omp",
                |_, _| false,
                StreamTail::Unfinished(None),
                RequestUsageMode::Turn,
                false,
            );
            let members: Vec<_> = rows
                .iter()
                .map(|row| {
                    row.sources()
                        .iter()
                        .map(|entry| str_of(&entry["item"]["callId"]))
                        .collect::<Vec<_>>()
                })
                .collect();
            assert_eq!(
                members,
                [
                    vec!["a", "n", "b"],
                    vec!["c", "d"],
                    vec!["e"],
                    vec!["f"],
                    vec!["r"],
                    vec!["g", "h"]
                ]
            );
            assert_eq!(rows[0].group_id(), "a");
            assert_eq!(rows[0].entry["item"]["status"], "failed");
            let (summary, loading) =
                super::super::tools::build_overview_summary(rows[0].group.as_deref().unwrap());
            assert_eq!(summary.wait_count, 2);
            assert_eq!(summary.other_tool_count, 0);
            assert!(summary.failed && !loading);
            let last = rows.last().unwrap();
            assert_eq!(last.entry["item"]["status"], "running");
            assert!(super::super::tools::build_overview_summary(last.group.as_deref().unwrap()).1);
        }
        let other = build_stream_rows(
            &entries,
            DetailLevel::Detailed,
            "pi",
            |_, _| false,
            StreamTail::Unfinished(None),
            RequestUsageMode::Turn,
            false,
        );
        assert!(other.iter().all(|row| row.group.is_none()));
    }

    #[test]
    fn omp_file_runs_keep_every_source_when_turns_fold_and_reopen() {
        let entries = [
            entry(Some(1), "t", "user_message", "go"),
            omp_call("one", "t", "edit", "completed", Value::Null),
            omp_call(
                "two",
                "t",
                "bash",
                "failed",
                json!({"ompFileChanges":[
                    {"detail":{"type":"write","filePath":"created"}}
                ]}),
            ),
            omp_call("three", "t", "write", "running", Value::Null),
            omp_call("other", "t", "bash", "completed", Value::Null),
            omp_call("four", "t", "edit", "completed", Value::Null),
            entry(Some(7), "t", "assistant_message", "done"),
        ];
        let closed = build(&entries, &[], false);
        assert_eq!(closed[1].fold.as_ref().unwrap().entries, entries[1..6]);
        let open = build(&entries, &["seq:1"], false);
        assert_eq!(open[2].group.as_deref().unwrap(), &entries[1..4]);
        assert_eq!(open[3].entry, entries[4]);
        assert_eq!(open[4].entry, entries[5]);
    }

    fn finished_turn() -> Vec<Rc<Value>> {
        vec![
            entry(Some(1), "a", "user_message", "ask"),
            entry(Some(2), "a", "assistant_message", "looking"),
            entry(Some(3), "a", "tool_call", "read"),
            entry(Some(4), "a", "compaction", ""),
            entry(Some(5), "a", "user_message", "steer"),
            entry(Some(6), "a", "tool_call", "edit"),
            entry(Some(7), "a", "assistant_message", "done"),
        ]
    }

    #[test]
    fn usage_waits_for_completion_and_counts_grouped_and_folded_requests_once() {
        let mut entries = finished_turn();
        Rc::make_mut(&mut entries[2])["item"]["ompRequest"] = json!({
            "totalTokens": 35, "inputTokens": 0, "totalCostUsd": 0.1, "durationMs": 500,
            "cacheReadTokens": 8, "tokensPerSecond": 10, "cacheHitRatio": 0.4
        });
        let mut second = omp_call("next", "a", "bash", "completed", Value::Null);
        Rc::make_mut(&mut second)["item"]["ompRequest"] = json!({
            "totalTokens": 65, "inputTokens": 9, "totalCostUsd": 0.2, "durationMs": 200
        });
        entries.insert(3, second);
        entries.push(entry(None, "", "user_message", "queued"));
        assert!(
            build(&entries, &[], true)
                .iter()
                .all(|r| r.usage_facts().is_none())
        );
        let expected = UsageFacts {
            request_count: Some(2),
            total: Some(100),
            input: Some(9),
            cost: Some(0.3),
            ..UsageFacts::default()
        };
        for level in [
            DetailLevel::Turns,
            DetailLevel::Overview,
            DetailLevel::Detailed,
        ] {
            for open in [false, true] {
                let rows = build_stream_rows(
                    &entries,
                    level,
                    "omp",
                    |key, _| open && key == "seq:1",
                    StreamTail::Complete,
                    RequestUsageMode::Turn,
                    false,
                );
                assert_eq!(
                    rows.iter()
                        .filter_map(StreamRow::usage_facts)
                        .collect::<Vec<_>>(),
                    [expected]
                );
                assert_eq!(rows[rows.len() - 2].usage_facts(), Some(expected));
            }
        }
        let rows = build_stream_rows(
            &entries,
            DetailLevel::Overview,
            "omp",
            |_, _| false,
            StreamTail::Unfinished(None),
            RequestUsageMode::Each,
            false,
        );
        let group = rows
            .iter()
            .find(|r| r.group.as_ref().is_some_and(|g| g.len() == 2))
            .unwrap();
        assert_eq!(group.usage, RowUsage::Each);
        assert!(
            group.usage_facts().is_none(),
            "don't repeat the last call on its group"
        );
    }

    #[test]
    fn autonomous_turn_keeps_the_previous_summary_and_its_own_live_boundary() {
        let mut entries = finished_turn();
        Rc::make_mut(&mut entries[6])["item"]["ompRequest"] = json!({"totalTokens": 5});
        let project = |entries: &[Rc<Value>], tail| {
            build_stream_rows(
                entries,
                DetailLevel::Turns,
                "omp",
                |_, _| false,
                tail,
                RequestUsageMode::Turn,
                false,
            )
        };
        let active = StreamTail::Unfinished(Some("autonomous"));
        let before = project(&entries, active);
        assert_eq!(before.last().unwrap().usage_facts().unwrap().total, Some(5));
        assert!(before[1].fold.is_some());

        let mut next = entry(Some(8), "autonomous", "assistant_message", "second");
        Rc::make_mut(&mut next)["item"]["ompRequest"] = json!({"totalTokens": 7});
        entries.push(next);
        let during = project(&entries, active);
        assert!(during.last().unwrap().usage_facts().is_none());
        let finished = Rc::new(project(&entries, StreamTail::Complete));
        let totals = finished
            .iter()
            .filter_map(|r| r.usage_facts()?.total)
            .collect::<Vec<_>>();
        assert_eq!(totals, [5, 7]);
        assert_eq!(
            ResponseCopyCache::default()
                .payload(&response_sources(&finished, finished.len() - 1))
                .text,
            "looking\n\ndone\n\nsecond"
        );
    }

    #[test]
    fn usage_suffix_is_not_an_empty_reply_or_a_copy_or_fork_target() {
        let mut entries = finished_turn();
        let mut end = entry(Some(8), "a", "assistant_message", "  \n");
        Rc::make_mut(&mut end)["item"]["ompRequest"] = json!({"totalTokens": 12});
        entries.push(end);
        for mode in [
            RequestUsageMode::Turn,
            RequestUsageMode::Each,
            RequestUsageMode::Hidden,
        ] {
            let rows = Rc::new(build_stream_rows(
                &entries,
                DetailLevel::Turns,
                "omp",
                |_, _| false,
                StreamTail::Complete,
                mode,
                false,
            ));
            let host = auxiliary_footer_host(&rows, false).unwrap();
            assert_eq!(rows[host].entry["seqStart"], 7);
            assert_eq!(
                ResponseCopyCache::default()
                    .payload(&response_sources(&rows, host))
                    .text,
                "looking\n\ndone"
            );
            assert_eq!(
                rows.iter().filter_map(StreamRow::usage_facts).count(),
                usize::from(mode != RequestUsageMode::Hidden)
            );
        }
        let alone = build(&entries[7..], &[], false);
        assert_eq!(alone[0].usage_facts().unwrap().total, Some(12));
        assert_eq!(auxiliary_footer_host(&alone, false), None);
    }

    #[test]
    fn usage_only_rows_leave_no_empty_badge_or_incomplete_totals() {
        let mut entries = [
            entry(Some(1), "a", "user_message", "ask"),
            entry(Some(2), "a", "reasoning", ""),
            entry(Some(3), "a", "assistant_message", "reply"),
            entry(Some(4), "b", "user_message", "next"),
            entry(Some(5), "b", "assistant_message", "in progress"),
        ];
        for index in [1, 4] {
            Rc::make_mut(&mut entries[index])["item"]["ompRequest"] =
                json!({"totalTokens":10, "ttftMs":3});
        }
        let project = |start, mode, older| {
            build_stream_rows(
                &entries[start..],
                DetailLevel::Detailed,
                "omp",
                |_, _| false,
                StreamTail::Unfinished(None),
                mode,
                older,
            )
        };
        let turn = project(0, RequestUsageMode::Turn, false);
        assert_eq!(turn[1].entry["item"]["text"], "reply");
        assert_eq!(turn[1].usage_facts().unwrap().ttft_ms, Some(3.0));
        assert!(turn.last().unwrap().usage_facts().is_none());
        let hidden = project(0, RequestUsageMode::Hidden, false);
        assert_eq!(shape(&hidden), shape(&turn));
        assert!(hidden.iter().all(|r| r.usage == RowUsage::Hidden));
        let each = project(0, RequestUsageMode::Each, false);
        assert_eq!(each[1].usage_facts().unwrap().total, Some(10));
        assert_eq!(each.last().unwrap().usage_facts().unwrap().total, Some(10));
        let partial = project(1, RequestUsageMode::Turn, true);
        assert!(partial.iter().all(|r| r.usage_facts().is_none()));
    }

    #[test]
    fn a_finished_turn_folds_its_work_but_keeps_markers_steering_and_the_reply() {
        assert_eq!(
            shape(&build(&finished_turn(), &[], false)),
            [
                "user_message:ask",
                "fold:seq:1:3",
                "compaction:",
                "user_message:steer",
                "assistant_message:done"
            ]
        );
        // Opened, the folded rows follow the summary in order.
        assert_eq!(
            shape(&build(&finished_turn(), &["seq:1"], false)),
            [
                "user_message:ask",
                "fold:seq:1:3",
                "assistant_message:looking",
                "tool_call:read",
                "compaction:",
                "user_message:steer",
                "tool_call:edit",
                "assistant_message:done"
            ]
        );
    }

    #[test]
    fn the_running_turn_stays_unfolded_even_behind_a_queued_message() {
        let mut entries = finished_turn();
        entries.push(entry(None, "", "user_message", "queued"));
        let rows = build(&entries, &[], true);
        assert!(
            rows.iter().all(|row| row.fold.is_none()),
            "{:?}",
            shape(&rows)
        );
        // The next recorded prompt finishes the turn before it.
        let mut entries = finished_turn();
        entries.push(entry(Some(8), "b", "user_message", "next"));
        entries.push(entry(Some(9), "b", "tool_call", "bash"));
        entries.push(entry(Some(10), "b", "assistant_message", "partial"));
        let rows = build(&entries, &[], true);
        assert_eq!(
            shape(&rows)[..3],
            ["user_message:ask", "fold:seq:1:3", "compaction:"]
        );
        assert!(rows[rows.len() - 3..].iter().all(|row| row.fold.is_none()));
    }

    #[test]
    fn a_turn_without_work_before_its_reply_or_without_a_reply_stays_as_is() {
        let entries = [
            entry(Some(1), "a", "user_message", "hi"),
            entry(Some(2), "a", "assistant_message", "hello"),
            entry(Some(3), "b", "user_message", "go"),
            entry(Some(4), "b", "tool_call", "bash"),
        ];
        assert_eq!(
            shape(&build(&entries, &[], false)),
            [
                "user_message:hi",
                "assistant_message:hello",
                "user_message:go",
                "tool_call:bash"
            ]
        );
    }

    fn timed_row(turn: Option<&str>, kind: &str, timestamp: &str) -> StreamRow {
        StreamRow {
            entry: Rc::new(json!({
                "turnId": turn, "item": {"type": kind}, "timestamp": timestamp
            })),
            group: None,
            fold: None,
            usage: RowUsage::Hidden,
        }
    }

    #[test]
    fn timing_keeps_the_original_prompt_and_last_valid_time_until_the_next_turn() {
        let rows = [
            timed_row(Some("a"), "user_message", "1970-01-01T00:00:01Z"),
            timed_row(Some("a"), "assistant_message", "1970-01-01T00:00:02Z"),
            timed_row(Some("a"), "user_message", "1970-01-01T00:00:03Z"),
            timed_row(Some("a"), "assistant_message", "1970-01-01T00:00:04Z"),
            timed_row(Some("a"), "tool_call", "1970-01-01T00:00:05Z"),
            timed_row(Some("a"), "tool_call", "invalid"),
            timed_row(Some("b"), "assistant_message", "1970-01-01T00:00:06Z"),
        ];
        let finished = TurnTiming {
            started_at: Some(1000),
            completed_at: 5000,
        };
        assert_eq!(
            derive_turn_timing(&rows, StreamTail::Unfinished(None)),
            HashMap::from([(1, finished), (3, finished)])
        );
        // A new canonical turn without a visible prompt shares the response
        // but not its start time.
        assert_eq!(
            derive_turn_timing(&rows, StreamTail::Complete)[&6],
            TurnTiming {
                started_at: None,
                completed_at: 6000,
            }
        );
    }

    #[test]
    fn unlabelled_markers_keep_steering_and_autonomous_turns_distinct() {
        let mut history = vec![
            entry(Some(1), "a", "user_message", "start"),
            entry(Some(2), "a", "assistant_message", "first"),
            entry(Some(3), "", "compaction", ""),
            entry(Some(4), "a", "user_message", "steer"),
            entry(Some(5), "a", "assistant_message", "second"),
            entry(Some(6), "", "notification", "notice"),
            entry(Some(7), "b", "assistant_message", "third"),
        ];
        for (i, total) in [(1, 10), (4, 20), (6, 40)] {
            let row = Rc::make_mut(&mut history[i]);
            row["item"]["ompRequest"] = json!({"totalTokens":total});
            row["timestamp"] = json!(format!("1970-01-01T00:00:0{i}Z"));
        }
        for level in [DetailLevel::Detailed, DetailLevel::Turns] {
            for (tail, expected) in [
                (StreamTail::Unfinished(Some("b")), vec![30]),
                (StreamTail::Unfinished(Some("c")), vec![30, 40]),
                (StreamTail::Complete, vec![30, 40]),
            ] {
                let rows = Rc::new(build_stream_rows(
                    &history,
                    level,
                    "omp",
                    |_, _| false,
                    tail,
                    RequestUsageMode::Turn,
                    false,
                ));
                assert_eq!(
                    rows.iter()
                        .filter_map(|r| r.usage_facts()?.total)
                        .collect::<Vec<_>>(),
                    expected
                );
                let host = rows.len() - 1;
                let timing = derive_turn_timing(&rows, tail);
                assert_eq!(timing[&(host - 2)].completed_at, 4000);
                assert_eq!(timing.contains_key(&host), expected.len() == 2);
                assert_eq!(
                    ResponseCopyCache::default()
                        .payload(&response_sources(&rows, host))
                        .text,
                    "first\n\nsecond\n\nthird"
                );
            }
        }
    }

    #[test]
    fn timing_never_borrows_dates_across_legacy_prompt_boundaries() {
        let rows = [
            timed_row(None, "assistant_message", "1970-01-01T00:00:01Z"),
            timed_row(None, "user_message", ""),
            timed_row(None, "assistant_message", ""),
            timed_row(None, "user_message", "1970-01-01T00:00:04"),
            timed_row(None, "assistant_message", ""),
        ];
        let partial = TurnTiming {
            started_at: None,
            completed_at: 1000,
        };
        let prompt_only = TurnTiming {
            started_at: Some(4000),
            completed_at: 4000,
        };
        assert_eq!(
            derive_turn_timing(&rows, StreamTail::Complete),
            HashMap::from([(0, partial), (4, prompt_only)])
        );
    }

    #[test]
    fn copying_a_folded_response_includes_its_folded_messages() {
        let rows = Rc::new(build(&finished_turn(), &[], false));
        let reply = rows.len() - 1;
        let mut cache = ResponseCopyCache::default();
        assert_eq!(
            cache.payload(&response_sources(&rows, reply)).text,
            "looking\n\ndone"
        );
    }
}
