use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

#[path = "timeline_stream.rs"]
mod stream;
pub(crate) use stream::SubagentReplay;
pub use stream::{StreamCoalescer, SubagentStorageUnavailable, SubagentStore, public_subagent};
#[path = "timeline_history.rs"]
mod history;
#[path = "timeline_reconcile.rs"]
mod reconcile;
#[path = "timeline_search.rs"]
mod search;
#[path = "timeline_storage.rs"]
mod storage;

pub(super) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn num(row: &Value, key: &str) -> i64 {
    row[key].as_i64().unwrap_or(0)
}
fn before_end(max: i64, cursor: Option<i64>) -> i64 {
    cursor.map_or(max, |seq| max.min(seq.saturating_sub(1)))
}
fn after_start(min: i64, cursor: Option<i64>) -> i64 {
    cursor.map_or(min, |seq| min.max(seq.saturating_add(1)))
}
fn after_key(ranges: &Value, start: i64, max: i64) -> Option<i64> {
    // Array order, not the minimum of qualifying sequence numbers.
    ranges.as_array()?.iter().find_map(|range| {
        let first = num(range, "startSeq").max(start);
        (first <= num(range, "endSeq").min(max)).then_some(first)
    })
}
fn after_end<'a>(
    selected: impl IntoIterator<Item = &'a Value>,
    start: i64,
    max: i64,
) -> Option<i64> {
    let mut ranges: Vec<(i64, i64)> = selected
        .into_iter()
        .flat_map(|row| row["sourceSeqRanges"].as_array().into_iter().flatten())
        .map(|range| (num(range, "startSeq"), num(range, "endSeq")))
        .collect();
    ranges.sort_unstable();
    let mut end = start - 1;
    for (a, b) in ranges {
        if b <= end {
            continue;
        }
        if a > end + 1 {
            break;
        }
        end = b.min(max);
    }
    (end >= start).then_some(end)
}
fn kind(item: &Value) -> &str {
    item["type"].as_str().unwrap_or("")
}
/// Tool calls belong to a turn, plugin updates to a plugin. Length-prefix
/// the scope because both parts of either identity are opaque strings.
fn identity(row: &Value) -> Option<String> {
    let item = &row["item"];
    let (kind, scope, id) = match kind(item) {
        "tool_call" => (
            't',
            row["turnId"].as_str().unwrap_or_default(),
            item["callId"].as_str()?,
        ),
        "plugin" => ('p', item["pluginId"].as_str()?, item["id"].as_str()?),
        _ => return None,
    };
    Some(format!("{kind}{}:{scope}{id}", scope.len()))
}

/// Both the projection and the stream coalescer own their pending tool
/// snapshots. Merge in place so a new output doesn't copy the previous one.
fn merge_tool_items(existing: &mut Value, incoming: Value) {
    let (Some(out), Value::Object(next)) = (existing.as_object_mut(), incoming) else {
        return;
    };
    let clear_error = matches!(
        next.get("status").and_then(Value::as_str),
        Some("completed" | "canceled")
    );
    let remove_error =
        next.get("status").is_some_and(|s| s == "failed") && !next.contains_key("error");
    for (key, value) in next {
        if key == "detail" && value["type"] == "unknown" {
            let detail = out.entry(key).or_insert(Value::Null);
            if detail["type"] == "unknown" {
                *detail = value;
            }
        } else if key == "metadata"
            && let Some(Value::Object(metadata)) = out.get_mut("metadata")
        {
            if let Value::Object(fields) = value {
                metadata.extend(fields);
            }
        } else {
            out.insert(key, value);
        }
    }
    if clear_error {
        out.insert("error".into(), Value::Null);
    } else if remove_error {
        out.remove("error");
    }
}

fn canonical(mut row: Value) -> Value {
    if row.get("seqStart").is_none() {
        let seq = row["seq"].clone();
        row["seqStart"] = seq.clone();
        row["seqEnd"] = seq.clone();
        row["sourceSeqRanges"] = json!([{"startSeq":seq,"endSeq":seq}]);
        row["collapsed"] = json!([]);
    }
    row["seq"] = row["seqEnd"].clone();
    row
}
fn merge_metadata(target: &mut Value, incoming: &Value, collapse: &str) {
    let ranges = target["sourceSeqRanges"]
        .as_array_mut()
        .expect("canonical ranges");
    if let Some(next) = incoming["sourceSeqRanges"].as_array() {
        for range in next {
            if let Some(last) = ranges.last_mut()
                && num(range, "startSeq") <= num(last, "endSeq") + 1
            {
                last["endSeq"] = json!(num(last, "endSeq").max(num(range, "endSeq")));
                continue;
            }
            ranges.push(range.clone());
        }
    }
    let collapsed = target["collapsed"]
        .as_array_mut()
        .expect("canonical collapse");
    if let Some(next) = incoming["collapsed"].as_array() {
        for value in next {
            if !collapsed.contains(value) {
                collapsed.push(value.clone());
            }
        }
    }
    if !collapsed.iter().any(|v| v == collapse) {
        collapsed.push(json!(collapse));
    }
}
fn merge_identity(existing: &mut Value, incoming: &mut Value) -> bool {
    let collapse = match kind(&incoming["item"]) {
        "tool_call"
            if kind(&existing["item"]) == "tool_call"
                && existing.get("turnId") == incoming.get("turnId") =>
        {
            merge_tool_items(&mut existing["item"], incoming["item"].take());
            existing["timestamp"] = incoming
                .get_mut("timestamp")
                .map(Value::take)
                .unwrap_or_default();
            existing["seqEnd"] = json!(num(existing, "seqEnd").max(num(incoming, "seqEnd")));
            "tool_lifecycle"
        }
        "plugin" if kind(&existing["item"]) == "plugin" => {
            // The latest plugin snapshot wins, but its display anchor and
            // accumulated ranges stay put. Leave the new ranges for merge_metadata.
            std::mem::swap(existing, incoming);
            for key in ["seqStart", "sourceSeqRanges", "collapsed"] {
                std::mem::swap(&mut existing[key], &mut incoming[key]);
            }
            "identity"
        }
        _ => return false,
    };
    merge_metadata(existing, incoming, collapse);
    existing["seq"] = existing["seqEnd"].clone();
    true
}
fn merge_text(previous: &mut Value, next: &Value) -> bool {
    merge_text_with(previous, next, |_| {})
}

fn merge_text_with(previous: &mut Value, next: &Value, before_merge: impl FnOnce(&Value)) -> bool {
    let ty = kind(&previous["item"]);
    if !matches!(ty, "assistant_message" | "reasoning")
        || ty != kind(&next["item"])
        || previous["item"].get("ompRequest").is_some()
        || num(previous, "seqEnd") + 1 != num(next, "seqStart")
        || previous.get("turnId") != next.get("turnId")
        || previous["item"]["metadata"].get("ompStreamMessageId")
            != next["item"]["metadata"].get("ompStreamMessageId")
    {
        return false;
    }
    if ty == "assistant_message"
        && next["item"].get("messageId").is_some()
        && previous["item"].get("messageId") != next["item"].get("messageId")
    {
        return false;
    }
    let collapse = text_collapse(ty);
    before_merge(previous);
    let text = next["item"]["text"].as_str().unwrap_or("");
    if let Some(Value::String(previous_text)) = previous["item"].get_mut("text") {
        previous_text.push_str(text);
    }
    if let Some(request) = next["item"].get("ompRequest") {
        previous["item"]["ompRequest"] = request.clone();
    }
    previous["timestamp"] = next["timestamp"].clone();
    previous["seqEnd"] = next["seqEnd"].clone();
    previous["seq"] = next["seqEnd"].clone();
    merge_metadata(previous, next, collapse);
    true
}

fn text_collapse(ty: &str) -> &'static str {
    if ty == "reasoning" {
        "reasoning_merge"
    } else {
        "assistant_merge"
    }
}

/// Batch projection uses identity collapse before adjacent text merges, matching the SDK curator.
pub(crate) fn project_rows(rows: impl ExactSizeIterator<Item = Value>) -> Vec<Value> {
    let mut collapsed: Vec<Value> = Vec::with_capacity(rows.len());
    let mut identities = HashMap::new();
    for row in rows {
        let mut entry = canonical(row);
        if let Some(id) = identity(&entry) {
            if let Some(&index) = identities.get(&id)
                && merge_identity(&mut collapsed[index], &mut entry)
            {
                continue;
            }
            identities.insert(id, collapsed.len());
        }
        collapsed.push(entry);
    }
    collapsed.dedup_by(|next, previous| merge_text(previous, next));
    collapsed
}

/// Rows a loaded agent keeps in memory. A client opens a chat with a 40-item
/// tail page and model observations default to 200-row pages, so 256 rows
/// answer the live tail, catch-up pages and in-place updates of the current
/// turn without SQLite. The byte budget caps a tail of rows near the 64 KiB
/// tool-output limit. Older rows stay in SQLite and are read on demand; the
/// newest text row always stays resident because streamed text extends it.
/// A native-backed tool is a residency boundary on restart: its result should
/// not be opened just to load the recent tail.
const RESIDENT_ROWS: usize = 256;
const RESIDENT_BYTES: u64 = 4 << 20;

struct PageRequest<'a> {
    direction: &'a str,
    stale: bool,
    gap: bool,
    mode: &'a str,
    cursor: Option<i64>,
    limit: usize,
}

#[derive(Debug)]
pub struct Timeline {
    epoch: String,
    /// Resident projected rows, at positions `base..base + rows.len()`.
    rows: Vec<Value>,
    /// Stored JSON length of each resident row while storage is in sync.
    sizes: Vec<u64>,
    /// Leading rows that live only in `storage`.
    base: usize,
    /// Largest `seqEnd` of a non-resident row; `i64::MAX` when unknown.
    evicted_seq_end: i64,
    /// Latest resident position of each tool or plugin identity.
    identities: HashMap<String, usize>,
    /// First resident position of each submitted client message.
    submitted: HashMap<String, usize>,
    next_seq: i64,
    min_seq: i64,
    storage: Option<storage::Store>,
    storage_dirty: bool,
    /// Certified native revision for these exact committed rows; never public.
    native_revision: Option<Value>,
    tool_journal: Option<crate::providers::pi_omp::ToolJournal>,
    /// Agent projections keep only a bounded tail resident once durable.
    bounded: bool,
}
impl Default for Timeline {
    fn default() -> Self {
        Self::new()
    }
}
impl Timeline {
    pub fn new() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            rows: Vec::new(),
            sizes: Vec::new(),
            base: 0,
            evicted_seq_end: 0,
            identities: HashMap::new(),
            submitted: HashMap::new(),
            next_seq: 1,
            min_seq: 0,
            storage: None,
            storage_dirty: false,
            native_revision: None,
            tool_journal: None,
            bounded: false,
        }
    }
    /// Batch inputs have no checkpoint, append indexes or timestamp requirement.
    /// Keep the temporary projection read-only.
    pub(crate) fn with_projected_rows<T>(rows: &[Value], read: impl FnOnce(&Self) -> T) -> T {
        read(&Self {
            rows: project_rows(rows.iter().cloned()),
            ..Self::new()
        })
    }
    pub fn seed(options: &Value) -> Result<Self> {
        let mut timeline = Self::new();
        if let Some(epoch) = options["epoch"].as_str() {
            timeline.epoch = epoch.into();
        }
        timeline.next_seq = options["nextSeq"].as_i64().unwrap_or(1);
        if timeline.next_seq < 1 {
            bail!("Timeline nextSeq must be positive");
        }
        if let Some(rows) = options["rows"].as_array().filter(|r| !r.is_empty()) {
            for row in rows {
                let seq = row["seq"].as_i64().context("Timeline row missing seq")?;
                if seq < 1 || !row["item"].is_object() || !row["timestamp"].is_string() {
                    bail!("Invalid timeline row");
                }
                timeline.next_seq = timeline.next_seq.max(seq + 1);
                timeline.append_row(row.clone());
            }
        } else if let Some(items) = options["items"].as_array() {
            let timestamp = options["timestamp"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(now);
            let append_options = json!({"timestamp":timestamp});
            for item in items {
                timeline.append(item.clone(), &append_options);
            }
        }
        Ok(timeline)
    }
    pub fn reset(&mut self, options: &Value) -> Result<()> {
        *self = Self::seed(options)?;
        Ok(())
    }
    pub fn epoch(&self) -> &str {
        &self.epoch
    }
    pub fn next_seq(&self) -> i64 {
        self.next_seq
    }
    /// Number of projected items, not the latest source sequence (rows can merge).
    fn len(&self) -> usize {
        self.base + self.rows.len()
    }
    /// Resident items: the whole history of a timeline that never released
    /// rows. Agent readers use `all_items`.
    pub fn items(&self) -> Vec<Value> {
        debug_assert_eq!(self.base, 0, "timeline rows are not all resident");
        self.rows.iter().map(|r| r["item"].clone()).collect()
    }
    /// Resident rows; see `items`. Agent readers use `all_rows`.
    pub fn rows(&self) -> Vec<Value> {
        debug_assert_eq!(self.base, 0, "timeline rows are not all resident");
        self.rows.clone()
    }
    pub fn enrich_submitted_user_message(&mut self, id: &str, provider_id: &str) -> Option<Value> {
        let index = *self.submitted.get(id)? - self.base;
        let row = &mut self.rows[index];
        self.storage_dirty = true;
        self.native_revision = None;
        row["providerMessageId"] = json!(provider_id);
        Some(row.clone())
    }
    pub fn enrich_submitted_persisted(
        &mut self,
        path: &Path,
        agent_id: &str,
        message_id: &str,
        provider_id: &str,
    ) -> Result<Option<Value>> {
        storage::enrich(self, path, agent_id, message_id, provider_id)
    }
    pub fn append(&mut self, item: Value, options: &Value) -> Value {
        self.storage_dirty = true;
        self.native_revision = None;
        let row = self.source_row(item, options);
        self.next_seq += 1;
        self.append_row(row.clone());
        row
    }
    /// The source row for the next sequence number; it is not yet applied.
    fn source_row(&self, mut item: Value, options: &Value) -> Value {
        // The marker is a property of a projection, never of provider input.
        if item["type"] == "tool_call"
            && let Some(metadata) = item.get_mut("metadata").and_then(Value::as_object_mut)
        {
            metadata.remove("toolDetailDeferred");
        }
        let mut row = json!({"seq":self.next_seq,"timestamp":options["timestamp"].as_str().map(str::to_owned).unwrap_or_else(now)});
        row["item"] = limit_item_content(item);
        for field in ["turnId", "providerMessageId"] {
            if let Some(value) = options[field].as_str().filter(|s| !s.is_empty()) {
                row[field] = json!(value);
            }
        }
        row
    }
    /// Projects `row` into the resident tail and returns the affected
    /// position. A stored identity outside the tail is merged by `storage`.
    fn append_row(&mut self, row: Value) -> usize {
        self.append_canonical(canonical(row), |_, _| {})
    }

    fn append_canonical(
        &mut self,
        mut entry: Value,
        before_text_merge: impl FnOnce(usize, &Value),
    ) -> usize {
        if self.min_seq == 0 {
            self.min_seq = num(&entry, "seqStart");
        }
        if let Some(id) = identity(&entry) {
            if let Some(&position) = self.identities.get(&id)
                && merge_identity(&mut self.rows[position - self.base], &mut entry)
            {
                return position;
            }
            self.identities.insert(id, self.len());
        }
        if let Some(index) = self.rows.len().checked_sub(1)
            && merge_text_with(&mut self.rows[index], &entry, |previous| {
                before_text_merge(index, previous);
            })
        {
            return self.base + index;
        }
        if kind(&entry["item"]) == "user_message"
            && let Some(id) = entry["item"]["clientMessageId"]
                .as_str()
                .filter(|s| !s.is_empty())
        {
            let position = self.len();
            self.submitted.entry(id.into()).or_insert(position);
        }
        self.rows.push(entry);
        self.len() - 1
    }
    /// Releases the oldest durable rows beyond the resident budget. Rows that
    /// are not yet committed, or whose stored size is unknown, stay resident.
    fn trim(&mut self) {
        if !self.bounded
            || self.storage.is_none()
            || self.storage_dirty
            || self.sizes.len() != self.rows.len()
        {
            return;
        }
        let mut bytes: u64 = self.sizes.iter().sum();
        let mut evict = 0;
        while self.rows.len() - evict > 1
            && (self.rows.len() - evict > RESIDENT_ROWS || bytes > RESIDENT_BYTES)
        {
            bytes -= self.sizes[evict];
            evict += 1;
        }
        if evict == 0 {
            return;
        }
        for (offset, row) in self.rows.drain(..evict).enumerate() {
            let position = self.base + offset;
            self.evicted_seq_end = self.evicted_seq_end.max(num(&row, "seqEnd"));
            if let Some(id) = identity(&row)
                && self.identities.get(&id) == Some(&position)
            {
                self.identities.remove(&id);
            }
            if kind(&row["item"]) == "user_message"
                && let Some(id) = row["item"]["clientMessageId"].as_str()
                && self.submitted.get(id) == Some(&position)
            {
                self.submitted.remove(id);
            }
        }
        self.sizes.drain(..evict);
        self.base += evict;
    }
    /// One page selected from resident rows: the whole history of a timeline
    /// that never released rows. Agent readers use `page`.
    pub fn fetch(&self, options: &Value) -> Value {
        debug_assert_eq!(self.base, 0, "timeline rows are not all resident");
        self.fetch_resident(options)
    }
    fn page_request<'a>(&self, options: &'a Value) -> PageRequest<'a> {
        let direction = options["direction"].as_str().unwrap_or("tail");
        let cursor = options.get("cursor").filter(|c| !c.is_null());
        let stale = cursor.is_some_and(|c| c["epoch"].as_str() != Some(&self.epoch));
        let cursor_seq = cursor.and_then(|c| c["seq"].as_i64());
        let gap = !stale
            && direction == "after"
            && self.min_seq != 0
            && cursor_seq.is_some_and(|s| s < self.min_seq - 1);
        let mode = if stale || gap { "tail" } else { direction };
        let limit = options["limit"]
            .as_f64()
            .map(|n| n.floor().max(0.0) as usize)
            .unwrap_or(200);
        PageRequest {
            direction,
            stale,
            gap,
            mode,
            cursor: cursor_seq,
            limit,
        }
    }
    fn page_row(row: &Value, lazy: bool) -> Value {
        if lazy && let Some(item) = crate::agent::tool_details::preview(&row["item"]) {
            return Self::with_item(row, item);
        }
        row.clone()
    }

    fn with_item(row: &Value, item: Value) -> Value {
        let mut fields = row
            .as_object()
            .expect("timeline row")
            .iter()
            .filter(|(key, _)| key.as_str() != "item")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<serde_json::Map<_, _>>();
        fields.insert("item".into(), item);
        Value::Object(fields)
    }

    fn fetch_resident(&self, options: &Value) -> Value {
        let request = self.page_request(options);
        let max = self.next_seq - 1;
        let min = self.min_seq;
        let (rows, start, end, older, newer) =
            self.select_page(request.mode, request.cursor, request.limit, min, max);
        self.page_response(
            &request,
            rows.into_iter()
                .map(|row| Self::page_row(row, options["lazyToolDetails"] == true))
                .collect(),
            start,
            end,
            older,
            newer,
        )
    }

    fn page_response(
        &self,
        request: &PageRequest<'_>,
        rows: Vec<Value>,
        start: Option<i64>,
        end: Option<i64>,
        older: bool,
        newer: bool,
    ) -> Value {
        let mut page = json!({"epoch":self.epoch,"direction":request.direction,"reset":request.stale||request.gap,"staleCursor":request.stale,"gap":request.gap,
            "window":{"minSeq":self.min_seq,"maxSeq":self.next_seq-1,"nextSeq":self.next_seq},"hasOlder":older,"hasNewer":newer,"startSeq":start,"endSeq":end});
        page["rows"] = Value::Array(rows);
        page
    }
    /// The page answered by resident rows alone, when no stored row can be
    /// selected or change its bounds; otherwise `None`.
    fn resident_page(&self, options: &Value) -> Option<Value> {
        if self.rows.is_empty() {
            return None;
        }
        let request = self.page_request(options);
        let (min, max) = (self.min_seq, self.next_seq - 1);
        let tail = match request.mode {
            "after" => {
                // A stored row is eligible only through a range reaching `start`.
                let start = after_start(min, request.cursor);
                if self.evicted_seq_end >= start {
                    return None;
                }
                false
            }
            "before" => {
                let end = before_end(max, request.cursor);
                if end >= min {
                    // Stored rows precede every resident row; more resident
                    // candidates than the limit leave them unselected.
                    if request.limit == 0
                        || self
                            .rows
                            .iter()
                            .rev()
                            .filter(|row| num(row, "seqStart") <= end)
                            .nth(request.limit)
                            .is_none()
                    {
                        return None;
                    }
                }
                false
            }
            _ => {
                if request.limit == 0 || self.rows.len() < request.limit {
                    return None;
                }
                let mut begin = self.rows.len() - request.limit;
                for i in (0..begin).rev() {
                    if num(&self.rows[i], "seqEnd") >= num(&self.rows[begin], "seqStart") {
                        begin = i;
                    }
                }
                // A stored row joins the tail only when it ends inside it.
                if self.evicted_seq_end >= num(&self.rows[begin], "seqStart") {
                    return None;
                }
                true
            }
        };
        let mut page = self.fetch_resident(options);
        if tail {
            page["hasOlder"] = json!(true);
        }
        Some(page)
    }
    fn select_page(
        &self,
        direction: &str,
        cursor: Option<i64>,
        limit: usize,
        min: i64,
        max: i64,
    ) -> (Vec<&Value>, Option<i64>, Option<i64>, bool, bool) {
        if self.rows.is_empty() {
            let (older, newer) = match direction {
                "after" => {
                    let c = cursor.unwrap_or(min - 1);
                    (c >= min, c < max)
                }
                "before" => {
                    let c = cursor.unwrap_or(max + 1);
                    (c > min, c <= max)
                }
                _ => (false, false),
            };
            return (vec![], None, None, older, newer);
        }
        if direction == "after" {
            let start = after_start(min, cursor);
            let mut eligible: Vec<(usize, i64)> = self
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    after_key(&row["sourceSeqRanges"], start, max).map(|s| (i, s))
                })
                .collect();
            if limit > 0 && limit < eligible.len() {
                // A late tool update can qualify an early display row. Pick
                // the first range hits, then restore just that page's order.
                eligible.select_nth_unstable_by_key(limit, |&(i, s)| (s, i));
                eligible.truncate(limit);
                eligible.sort_unstable_by_key(|&(i, _)| i);
            }
            let selected: Vec<&Value> = eligible.iter().map(|&(i, _)| &self.rows[i]).collect();
            let end = after_end(selected.iter().copied(), start, max);
            return (
                selected,
                end.map(|_| start),
                end,
                start > min,
                end.is_some_and(|e| e < max),
            );
        }
        if direction == "before" {
            let end = before_end(max, cursor);
            if end < min {
                return (vec![], None, None, false, end < max);
            }
            // Anchors aren't necessarily monotonic. Scan from the display
            // end, stopping as soon as one more matching row proves hasOlder.
            let mut eligible = self.rows.iter().rev().filter(|r| num(r, "seqStart") <= end);
            let count = if limit == 0 { self.rows.len() } else { limit };
            let mut selected: Vec<_> = eligible.by_ref().take(count).collect();
            let older = eligible.next().is_some();
            selected.reverse();
            let start = selected.first().map(|r| num(r, "seqStart"));
            return (selected, start, Some(end), older, end < max);
        }
        let mut begin = if limit == 0 {
            0
        } else {
            self.rows.len().saturating_sub(limit)
        };
        for i in (0..begin).rev() {
            if num(&self.rows[i], "seqEnd") >= num(&self.rows[begin], "seqStart") {
                begin = i;
            }
        }
        (
            self.rows[begin..].iter().collect(),
            Some(num(&self.rows[begin], "seqStart")),
            Some(max),
            begin > 0,
            false,
        )
    }
    /// Each projected sub-agent card's recorded log, and its log-entry
    /// identities where recorded, by call ID. A resumed provider keeps these
    /// instead of reading child transcripts.
    pub fn subagent_card_logs(
        &self,
    ) -> Result<(
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    )> {
        let mut logs = serde_json::Map::new();
        let mut entries = serde_json::Map::new();
        self.visit_subagent_cards(|item| {
            let (Some(call), Some(log)) = (
                item["callId"].as_str(),
                item["detail"]["log"].as_str().filter(|log| !log.is_empty()),
            ) else {
                return;
            };
            logs.insert(call.to_owned(), json!(log));
            if let Some(recorded) = item["metadata"]["subagentLog"].as_array() {
                entries.insert(call.to_owned(), json!(recorded));
            }
        })?;
        Ok((logs, entries))
    }
    /// An agent's projection: the bounded recent tail of its checkpoint.
    pub fn load(path: &Path, agent_id: &str) -> Result<Self> {
        storage::load(path, agent_id)
    }
    /// Whether a reusable current-format checkpoint exists, without changing it.
    pub(super) fn checkpoint_exists(path: &Path, agent_id: &str) -> Result<bool> {
        storage::checkpoint_exists(path, agent_id)
    }
    /// Reads only the validated checkpoint header, without opening a page.
    pub(super) fn saved_epoch(path: &Path, agent_id: &str) -> Result<Option<String>> {
        storage::saved_epoch(path, agent_id)
    }

    /// An existing checkpoint as one read-only snapshot with no resident rows.
    /// Saved readers page, scan and search it without hydrating history.
    pub fn open_saved(path: &Path, agent_id: &str) -> Result<Self> {
        storage::open_saved(path, agent_id)
    }
    /// One page of an existing checkpoint, read without hydrating it.
    pub fn fetch_saved(path: &Path, agent_id: &str, options: &Value) -> Result<Value> {
        storage::fetch_page(path, agent_id, options)
    }
    pub fn persist(&mut self, path: &Path, agent_id: &str) -> Result<()> {
        storage::persist(self, path, agent_id)
    }
    pub fn append_persisted(
        &mut self,
        path: &Path,
        agent_id: &str,
        item: Value,
        options: &Value,
    ) -> Result<Value> {
        storage::append(self, path, agent_id, item, options)
    }
    /// Atomically commits one coalescer flush before any source row is published.
    pub(super) fn append_batch_persisted(
        &mut self,
        path: &Path,
        agent_id: &str,
        entries: Vec<(Value, Value)>,
    ) -> Result<Vec<Value>> {
        storage::append_batch(self, path, agent_id, entries)
    }
}

pub fn limit_item_content(mut item: Value) -> Value {
    if item["type"] != "tool_call" {
        return item;
    }
    let shell = item["detail"]["type"] == "shell";
    let plain = item["detail"]["type"] == "plain_text";
    if shell {
        truncate_field(&mut item["detail"], "output", 65536, "");
        if item["status"] == "failed" {
            truncate_field(&mut item["error"], "content", 65536, "");
        }
    } else if plain {
        truncate_field(
            &mut item["detail"],
            "text",
            65536,
            "\n\n[Content truncated]",
        );
    }
    item
}
fn truncate_field(value: &mut Value, key: &str, limit: usize, suffix: &str) {
    if let Some(text) = value[key]
        .as_str()
        .filter(|s| s.len() > limit && s.encode_utf16().nth(limit).is_some())
    {
        let shortened =
            crate::activity::utf16_prefix(text, limit - suffix.encode_utf16().count()) + suffix;
        value[key] = json!(shortened);
    }
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
