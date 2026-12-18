use super::Timeline;
use crate::providers::api::HistoryCoverage;
use crate::providers::pi_omp::{OMP_USER_PREFIX, omp_user_digest};
use anyhow::Result;
use rusqlite::{Connection, Rows, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, hash_map::Entry};

/// The OMP journal has no RPC stream marker. It is an identity, not
/// content; every other piece of metadata must still match exactly.
fn stream_identity(item: &Value) -> Option<&Value> {
    let metadata = item.get("metadata")?;
    (matches!(
        item["type"].as_str(),
        Some("assistant_message" | "reasoning")
    ) && metadata.as_object()?.len() == 1
        && metadata["ompStreamMessageId"].is_string())
    .then_some(metadata)
}

/// The live custom card gets a UUID; replay uses the journal entry ID.
fn omp_custom(item: &Value) -> bool {
    item["type"] == "tool_call"
        && item["metadata"]["synthetic"] == true
        && item["metadata"]["customType"].is_string()
        && item["callId"]
            .as_str()
            .is_some_and(|id| id.starts_with("omp-custom-"))
}

fn daemon_owned(row: &Value) -> bool {
    let item = &row["item"];
    item["daemonOwned"] == true
        || item["type"] == "notification"
        // Older failure rows predate daemonOwned and have no provider or turn.
        || (item["type"] == "assistant_message"
            && row["turnId"].is_null()
            && row["providerMessageId"].is_null()
            && item["messageId"].is_null()
            && item["text"]
                .as_str()
                .and_then(|s| s.strip_prefix(crate::agent::runtime::SYSTEM_ERROR_PREFIX))
                .is_some_and(|s| s.starts_with(' ')))
}

fn identity_field(item: &Value, key: &str) -> bool {
    matches!(key, "messageId" | "clientMessageId")
        || (key == "callId" && omp_custom(item))
        || (key == "trigger" && item["type"] == "compaction")
        || (key == "metadata" && stream_identity(item).is_some())
        // A journal can enrich an existing checkpoint (or lack live timing).
        // Accounting is not message content and cannot disambiguate repeated text.
        || (key == "ompRequest"
            && matches!(item["type"].as_str(), Some("assistant_message" | "reasoning"))
            && item["text"].as_str().is_some_and(|text| !text.is_empty()))
}

fn content_digest(item: &Value) -> String {
    use serde::{
        Serialize,
        ser::{SerializeMap, Serializer},
    };
    let mut digest = Sha256::new();
    let mut serializer = serde_json::Serializer::new(crate::digest::DigestWriter(&mut digest));
    if let Some(object) = item.as_object() {
        let mut map = serializer.serialize_map(None).expect("JSON item");
        for (key, value) in object {
            if !identity_field(item, key) {
                map.serialize_entry(key, value).expect("JSON item field");
            }
        }
        map.end().expect("JSON item");
    } else {
        item.serialize(&mut serializer).expect("JSON item");
    }
    hex::encode(digest.finalize())
}

fn omp_locator(row: &Value) -> Option<(&str, &str)> {
    row["providerMessageId"]
        .as_str()?
        .strip_prefix(OMP_USER_PREFIX)?
        .split_once(':')
}

fn history_blocks(item: &Value) -> impl Iterator<Item = &Value> {
    item["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| crate::providers::prompt::is_chat_history(block))
        .map(|block| &block["text"])
}

/// A handoff used to display the two prompt blocks concatenated. Only accept
/// the provider's separator at this boundary and with the same native locator.
fn same_submission(row: &Value, replay: &Value) -> bool {
    let item = &row["item"];
    let next = &replay["item"];
    if (row["providerMessageId"].is_string()
        && replay["providerMessageId"].is_string()
        && row["providerMessageId"] != replay["providerMessageId"])
        || (item["clientMessageId"].is_string()
            && next["clientMessageId"].is_string()
            && item["clientMessageId"] != next["clientMessageId"])
    {
        return false;
    }
    if item["text"] == next["text"] {
        // The same operator prompt in two different forks is not the same submission.
        return history_blocks(item).eq(history_blocks(next));
    }
    if omp_locator(row).is_none() || row["providerMessageId"] != replay["providerMessageId"] {
        return false;
    }
    if item["text"] == "" && next["text"] == "[Image]" {
        return true;
    }
    const END: &str = "</chat-history-summary>";
    let Some((summary, prompt)) = item["text"].as_str().and_then(|s| s.rsplit_once(END)) else {
        return false;
    };
    next["text"]
        .as_str()
        .and_then(|s| s.strip_prefix(summary))
        .and_then(|s| s.strip_prefix(END))
        .and_then(|s| s.strip_prefix("\n\n"))
        == Some(prompt)
}

fn keys(row: &Value) -> Vec<String> {
    let item = &row["item"];
    let mut keys = Vec::new();
    for value in [
        &row["providerMessageId"],
        &item["messageId"],
        &item["clientMessageId"],
    ] {
        if let Some(id) = value.as_str().filter(|id| !id.is_empty()) {
            let key = format!("message:{}:{id}", item["type"].as_str().unwrap_or(""));
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    if item["type"] == "tool_call" {
        if let Some(id) = item["callId"].as_str() {
            keys.push(format!("tool:{id}"));
            if row["turnId"].is_string() {
                keys.push(super::identity(row).unwrap());
            }
        }
    } else if item["type"] == "plugin"
        && let (Some(plugin), Some(id)) = (item["pluginId"].as_str(), item["id"].as_str())
    {
        keys.push(format!("plugin:{plugin}:{id}"));
    }
    if item["type"] != "user_message" {
        keys.push(format!("content:{}", content_digest(item)));
    }
    keys
}

#[derive(Default)]
struct RepeatedThought {
    positions: Vec<usize>,
    matched_by_order: bool,
}

#[derive(Default)]
struct ReplayIndex {
    unique: HashMap<String, Option<usize>>,
    repeated_thoughts: HashMap<String, RepeatedThought>,
    users: Vec<usize>,
    user_digests: HashMap<String, Option<usize>>,
    has_tool_turns: bool,
    todos: usize,
}

impl ReplayIndex {
    fn add(&mut self, row: &Value, index: usize) {
        let item = &row["item"];
        if item["type"] == "user_message" {
            self.users.push(index);
            if let Some((_, digest)) = omp_locator(row) {
                self.user_digests
                    .entry(digest.to_owned())
                    .and_modify(|position| *position = None)
                    .or_insert(Some(index));
            }
        } else if item["type"] == "todo" {
            self.todos += 1;
        } else if item["type"] == "tool_call" && row["turnId"].is_string() {
            self.has_tool_turns = true;
        }
        for key in keys(row) {
            match self.unique.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(Some(index));
                }
                Entry::Occupied(mut entry) => {
                    let first = entry.get_mut().take();
                    if item["type"] == "reasoning"
                        && item["text"].as_str().is_some_and(|s| !s.is_empty())
                        && entry.key().starts_with("content:")
                    {
                        let group = self
                            .repeated_thoughts
                            .entry(entry.key().clone())
                            .or_default();
                        group.positions.extend(first);
                        group.positions.push(index);
                    }
                }
            }
        }
    }

    /// A pre-locator submission must be plain text, unique in this journal,
    /// at the same user ordinal, and recorded at the time of submission.
    /// Never infer an image or a queued delivery from display text alone.
    fn legacy_user(&self, row: &Value, ordinal: usize, replay: &Timeline) -> Result<Option<usize>> {
        let item = &row["item"];
        if !row["providerMessageId"].is_null()
            || !row["turnId"].is_string()
            || item["clientMessageId"].as_str().is_none_or(str::is_empty)
            || item["clientMessageId"] != item["messageId"]
            || !item["images"].is_null()
            || !item["attachments"].is_null()
            || item["text"].as_str().is_none_or(|s| s.trim().is_empty())
        {
            return Ok(None);
        }
        let Some(digest) = omp_user_digest(&item["text"]) else {
            return Ok(None);
        };
        let Some(&Some(index)) = self.user_digests.get(&digest) else {
            return Ok(None);
        };
        if self.users.get(ordinal) != Some(&index) {
            return Ok(None);
        }
        let native = replay.history_row(index)?;
        let submitted = row["timestamp"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        let recorded = omp_locator(&native).and_then(|(s, _)| s.parse::<i64>().ok());
        // An immediate echo is near the prompt timestamp. A queued steer
        // can be read much later, at the journal entry's exact timestamp.
        Ok(submitted.zip(recorded).and_then(|(sent, seen)| {
            (sent.timestamp_millis().abs_diff(seen) <= 5_000
                || row["timestamp"] == native["timestamp"])
                .then_some(index)
        }))
    }
}

/// A steering message can split one streamed thought. Only combine pieces
/// with the same stream marker and turn; the complete text must still match
/// a journal row exactly. The intervening user rows are matched separately.
fn joined_thought(
    previous: &Timeline,
    row: &Value,
    start: usize,
) -> Result<Option<(Value, usize)>> {
    let item = &row["item"];
    if item["type"] != "reasoning" || stream_identity(item).is_none() || !row["turnId"].is_string()
    {
        return Ok(None);
    }
    let mut joined = None;
    let mut end = start;
    while end + 2 < previous.len() {
        let user = previous.history_row(end + 1)?;
        if user["item"]["type"] != "user_message"
            || user["turnId"] != row["turnId"]
            || !user["item"]["clientMessageId"].is_string()
        {
            break;
        }
        let next = previous.history_row(end + 2)?;
        let part = &next["item"];
        let current = joined.as_ref().unwrap_or(item);
        if next["turnId"] != row["turnId"]
            || stream_identity(part) != stream_identity(item)
            || part["type"] != item["type"]
            || part["messageId"] != item["messageId"]
            || current.get("ompRequest").is_some()
            || part.as_object().unwrap().keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "text" | "type" | "metadata" | "messageId" | "ompRequest"
                )
            })
        {
            break;
        }
        let (Some(text), Some(Value::String(full))) = (
            part["text"].as_str(),
            joined.get_or_insert_with(|| item.clone()).get_mut("text"),
        ) else {
            return Ok(None);
        };
        full.push_str(text);
        if let Some(request) = part.get("ompRequest") {
            joined.as_mut().unwrap()["ompRequest"] = request.clone();
        }
        end += 2;
    }
    Ok(joined.map(|item| (item, end)))
}

/// Tool updates can leave a sequence gap between text and its empty closing
/// delta. Replay records both on the text row. Never drop an unverified charge.
fn closes_replayed_request(row: &Value, prior: &Value, replay: &Value) -> bool {
    let item = &row["item"];
    let previous = &prior["item"];
    let native = &replay["item"];
    item["type"] == previous["type"]
        && row["turnId"] == prior["turnId"]
        && item["messageId"] == previous["messageId"]
        && stream_identity(item).is_some()
        && stream_identity(item) == stream_identity(previous)
        && previous.get("ompRequest").is_none()
        && native["ompRequest"] == item["ompRequest"]
        && same_content(previous, native)
}

fn append_reconciled(timeline: &mut Timeline, row: Value, staged: bool) -> Result<()> {
    if staged {
        timeline.append_history_row(row)
    } else {
        timeline.append_row(row);
        Ok(())
    }
}

fn next_edit(rows: &mut Rows<'_>) -> Result<Option<(usize, Value)>> {
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let position = usize::try_from(row.get::<_, i64>(0)?)?;
    let value = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
    Ok(Some((position, value)))
}

fn same_content(left: &Value, right: &Value) -> bool {
    if left["type"] == "compaction"
        && left["trigger"].is_string()
        && right["trigger"].is_string()
        && left["trigger"] != right["trigger"]
    {
        return false;
    }
    if let (Some(old), Some(new)) = (stream_identity(left), stream_identity(right))
        && old != new
    {
        return false;
    }
    match (left.as_object(), right.as_object()) {
        (Some(old), Some(new)) => {
            old.keys().filter(|key| !identity_field(left, key)).count()
                == new.keys().filter(|key| !identity_field(right, key)).count()
                && old
                    .iter()
                    .all(|(key, value)| identity_field(left, key) || new.get(key) == Some(value))
        }
        _ => left == right,
    }
}

fn moderated_message_id(item: &Value) -> Option<&str> {
    (item["type"] == "notification" && item["metadata"]["codexModeration"] == true)
        .then(|| item["messageId"].as_str())
        .flatten()
        .filter(|id| !id.is_empty())
}

impl Timeline {
    pub(in crate::agent) fn native_revision(&self) -> Option<&Value> {
        self.native_revision.as_ref()
    }

    pub(in crate::agent) fn matches_native_revision(&self, revision: Option<&Value>) -> bool {
        self.native_revision
            .as_ref()
            .zip(revision)
            .is_some_and(|(saved, current)| saved == current)
    }

    pub(in crate::agent) fn certify_native_revision(
        &mut self,
        revision: Option<Value>,
    ) -> Result<()> {
        super::storage::certify(self, revision)
    }

    pub(in crate::agent) fn set_replay_revision(&mut self, revision: Option<Value>) {
        self.native_revision = revision;
    }
    /// Non-destructive refresh requires unique, ordered matches for conversation
    /// rows. Complete provider history can omit daemon-owned rows: retain those
    /// beside the next matched row rather than dropping them or refusing recovery.
    /// `previous` is streamed once; stored rows are decoded one at a time.
    pub(in crate::agent) fn reconcile_history(
        &mut self,
        previous: &Self,
        coverage: HistoryCoverage,
        allow_removal: bool,
    ) -> Result<bool> {
        if allow_removal && coverage != HistoryCoverage::Complete {
            return Ok(false);
        }
        if previous.len() == 0 {
            return Ok(true);
        }
        // Only identity/digest indices live in RAM. Restored attachments and
        // daemon notices can themselves be large, so stage those on disk too.
        let file = tempfile::NamedTempFile::new()?;
        let edits = Connection::open(file.path())?;
        edits.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
             PRAGMA cache_size=-2048; PRAGMA temp_store=FILE;
             CREATE TABLE restores(position INTEGER PRIMARY KEY, row_json TEXT NOT NULL);
             CREATE TABLE notices(ordinal INTEGER PRIMARY KEY, position INTEGER, row_json TEXT NOT NULL);
             CREATE INDEX notice_position ON notices(position, ordinal);
             BEGIN;",
        )?;
        let mut candidates = ReplayIndex::default();
        let mut moderated = HashMap::<String, usize>::new();
        let mut index = 0;
        self.scan(&[], |row| {
            if let Some(id) = moderated_message_id(&row["item"]) {
                moderated.entry(id.to_owned()).or_insert(index);
            }
            candidates.add(&row, index);
            index += 1;
            Ok(true)
        })?;
        let complete = !allow_removal && coverage == HistoryCoverage::Complete;
        // OMP appends just the final todo list after replaying the messages.
        // Keep intermediate snapshots at their original anchors. Only an
        // identical terminal list can be redundant; a new outcome must survive.
        let terminal_todo = complete
            && candidates.todos == 1
            && self.history_row(self.len() - 1)?["item"]["type"] == "todo";
        let mut last_todo = None;
        let mut used = HashSet::new();
        let mut insertions = Vec::new();
        let mut previous_index = None;
        let mut last_user: Option<(usize, Option<String>)> = None;
        let mut users = 0;
        let mut accepted = true;
        let mut position = 0;
        let mut joined_until = None;
        let mut pending_notices = false;
        let mut save_restore = edits.prepare("INSERT INTO restores VALUES (?1, ?2)")?;
        previous.scan(&[], |row| {
            let old_index = position;
            position += 1;
            let item = &row["item"];
            if joined_until.is_some_and(|end| old_index <= end) && item["type"] == "reasoning" {
                return Ok(true);
            }
            let is_user = item["type"] == "user_message";
            let retain_todo = terminal_todo && item["type"] == "todo";
            if retain_todo {
                last_todo = Some(old_index);
            }
            if complete
                && item["text"] == ""
                && crate::activity::usage_only(item)
                && let Some(index) = previous_index
                && closes_replayed_request(
                    &row,
                    previous.history_row(old_index - 1)?.as_ref(),
                    self.history_row(index)?.as_ref(),
                )
            {
                return Ok(true);
            }
            if let Some(id) = moderated_message_id(item)
                && candidates
                    .unique
                    .contains_key(&format!("message:assistant_message:{id}"))
            {
                // A replay lacking the directive cannot resurrect text Codex
                // already withdrew for this exact provider message.
                accepted = false;
                return Ok(false);
            }
            let redaction = if item["type"] == "assistant_message" {
                item["messageId"]
                    .as_str()
                    .and_then(|id| moderated.get(id).copied())
            } else {
                None
            };
            if redaction.is_some_and(|index| used.contains(&index)) {
                // Later interleaved chunks of the same withdrawn message.
                return Ok(true);
            }
            let mut resolved = HashSet::new();
            let mut exact_row = None;
            if !retain_todo {
                for key in keys(&row) {
                    let mut candidate = candidates.unique.get(&key).copied().flatten();
                    if candidate.is_none()
                        && resolved.is_empty()
                        && complete
                        && stream_identity(item).is_some()
                        && let Some(group) = candidates.repeated_thoughts.get_mut(&key)
                    {
                        // A native ID can identify one occurrence alone. Only
                        // matching by order requires the entire group below.
                        group.matched_by_order = true;
                        let next = group
                            .positions
                            .partition_point(|&i| previous_index >= Some(i));
                        candidate = group.positions.get(next).copied();
                    }
                    if let Some(index) = candidate {
                        if key.starts_with("content:") {
                            let native = self.history_row(index)?;
                            if !same_content(item, &native["item"]) {
                                continue;
                            }
                            exact_row = Some((index, native));
                        }
                        resolved.insert(index);
                    }
                }
            }
            let mut joined = None;
            if complete && resolved.is_empty() && redaction.is_none() {
                if is_user {
                    if let Some(index) = candidates.legacy_user(&row, users, self)? {
                        resolved.insert(index);
                    }
                } else if let Some((thought, end)) = joined_thought(previous, &row, old_index)? {
                    let key = format!("content:{}", content_digest(&thought));
                    if let Some(&Some(index)) = candidates.unique.get(&key) {
                        let native = self.history_row(index)?;
                        if same_content(&thought, &native["item"]) {
                            exact_row = Some((index, native));
                            resolved.insert(index);
                            joined_until = Some(end);
                            joined = Some(thought);
                        }
                    }
                }
            }
            let item = joined.as_ref().unwrap_or(item);
            let native_row = |index| match &exact_row {
                Some((position, row)) if *position == index => Ok(Cow::Borrowed(row.as_ref())),
                _ => self.history_row(index),
            };
            let exact = exact_row.as_ref().map(|(index, _)| *index);
            let matched = redaction
                .or_else(|| (resolved.len() == 1).then(|| *resolved.iter().next().unwrap()));
            if !allow_removal && let Some(index) = matched {
                let mut steering = false;
                if is_user {
                    let next = self.history_row(index)?;
                    if !same_submission(&row, &next)
                        || last_user.as_ref().is_some_and(|(last, _)| index <= *last)
                    {
                        accepted = false;
                        return Ok(false);
                    }
                    // A submitted steer may move past tools in its own turn,
                    // never past another user or a different turn.
                    let turn = row["turnId"].as_str();
                    steering = complete
                        && omp_locator(&next).is_some()
                        && item["clientMessageId"].is_string()
                        && turn.is_some()
                        && last_user
                            .as_ref()
                            .is_some_and(|(_, prior)| prior.as_deref() == turn);
                    last_user = Some((index, turn.map(str::to_owned)));
                    users += 1;
                } else if candidates.has_tool_turns
                    && item["type"] == "tool_call"
                    && row["turnId"].is_string()
                {
                    let next = native_row(index)?;
                    if next["turnId"].is_string() && row["turnId"] != next["turnId"] {
                        accepted = false;
                        return Ok(false);
                    }
                } else if redaction.is_none()
                    && exact != Some(index)
                    && let Some(text) = item["text"].as_str().filter(|text| !text.is_empty())
                    && !self.history_row(index)?["item"]["text"]
                        .as_str()
                        .is_some_and(|next| next.starts_with(text))
                {
                    accepted = false;
                    return Ok(false);
                }
                if !steering {
                    if previous_index >= Some(index)
                        || last_user.as_ref().is_some_and(|(last, turn)| {
                            *last > index && turn.as_deref() != row["turnId"].as_str()
                        })
                    {
                        accepted = false;
                        return Ok(false);
                    }
                    previous_index = Some(index);
                }
            }
            match matched.filter(|index| used.insert(*index)) {
                Some(index) => {
                    if pending_notices {
                        let inserted = edits.execute(
                            "UPDATE notices SET position = ?1 WHERE position IS NULL",
                            [index as i64],
                        )?;
                        pending_notices = false;
                        let anchor = native_row(index)?;
                        insertions.extend(std::iter::repeat_n(
                            super::num(&anchor, "seqStart"),
                            inserted,
                        ));
                    }
                    let mut restore = Value::Null;
                    for key in ["turnId", "providerMessageId"] {
                        if let Some(value) = row.get(key).filter(|value| !value.is_null()) {
                            restore[key] = value.clone();
                        }
                    }
                    if let Some(metadata) = stream_identity(item) {
                        restore["streamIdentity"] = metadata.clone();
                    }
                    if let Some(request) = item.get("ompRequest") {
                        restore["ompRequest"] = request.clone();
                    }
                    if omp_custom(item) && exact == Some(index) {
                        restore["item"]["callId"] = item["callId"].clone();
                    }
                    if item["type"] == "compaction" && item["trigger"].is_string() {
                        restore["item"]["trigger"] = item["trigger"].clone();
                    }
                    for key in ["messageId", "clientMessageId", "images", "attachments"] {
                        if let Some(value) = row["item"].get(key).filter(|value| !value.is_null()) {
                            restore["item"][key] = value.clone();
                        }
                    }
                    if !restore.is_null() {
                        save_restore
                            .execute(params![index as i64, serde_json::to_string(&restore)?])?;
                    }
                }
                None if allow_removal => {}
                None if complete
                    && (daemon_owned(&row)
                        || matches!(item["type"].as_str(), Some("todo" | "compaction"))) =>
                {
                    edits.execute(
                        "INSERT INTO notices(position, row_json) VALUES (NULL, ?1)",
                        [serde_json::to_string(row.as_ref())?],
                    )?;
                    pending_notices = true;
                }
                None => {
                    accepted = false;
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if !accepted
            || candidates.repeated_thoughts.values().any(|group| {
                group.matched_by_order && !group.positions.iter().all(|i| used.contains(i))
            })
        {
            return Ok(false);
        }
        let mut end = self.len();
        if let Some(last) = last_todo {
            let tail = self.history_row(end - 1)?;
            if tail["seqStart"] == tail["seqEnd"]
                && super::num(&tail, "seqEnd") == self.next_seq - 1
                && tail["item"] == previous.history_row(last)?["item"]
            {
                end -= 1;
            } else if pending_notices {
                // An unanchored checkpoint snapshot must come before a newer
                // journal list, or it would replace the new list on resume.
                let count = edits.execute(
                    "UPDATE notices SET position = ?1 WHERE position IS NULL",
                    [(end - 1) as i64],
                )?;
                insertions.extend(std::iter::repeat_n(super::num(&tail, "seqStart"), count));
                pending_notices = false;
            }
        }
        drop(candidates);
        drop(used);
        if pending_notices {
            edits.execute(
                "UPDATE notices SET position = ?1 WHERE position IS NULL",
                [end as i64],
            )?;
        }
        edits.execute_batch("COMMIT")?;
        let staged = self.storage.is_some();
        let mut rebuilt = if staged {
            Self::history_stage()?
        } else {
            Self::new()
        };
        rebuilt.epoch = self.epoch.clone();
        rebuilt.next_seq = self.next_seq - (self.len() - end) as i64;
        rebuilt.storage_dirty = !staged;
        // A tool displayed before a retained notice can complete after it.
        // Shift each source endpoint, not the entire row at its display offset.
        insertions.sort_unstable();
        let shifted = |seq: i64| seq + insertions.partition_point(|&at| at <= seq) as i64;
        let mut shift = 0i64;
        let mut index = 0;
        // A steer can match out of order. Merge each indexed edit stream in
        // replay order instead of probing both tables for every replayed row.
        let mut restores =
            edits.prepare("SELECT position, row_json FROM restores ORDER BY position")?;
        let mut notices =
            edits.prepare("SELECT position, row_json FROM notices ORDER BY position, ordinal")?;
        let mut restores = restores.query([])?;
        let mut notices = notices.query([])?;
        let mut restore = next_edit(&mut restores)?;
        let mut notice = next_edit(&mut notices)?;
        let mut append_notices =
            |rebuilt: &mut Timeline, at, anchor: Option<&Value>| -> Result<()> {
                while let Some((_, mut retained)) = notice.take_if(|(position, _)| *position == at)
                {
                    let seq = anchor.map_or(rebuilt.next_seq, |row| super::num(row, "seqStart"));
                    retained["seq"] = json!(seq + shift);
                    for key in ["seqStart", "seqEnd", "sourceSeqRanges", "collapsed"] {
                        retained.as_object_mut().unwrap().remove(key);
                    }
                    append_reconciled(rebuilt, retained, staged)?;
                    shift += 1;
                    notice = next_edit(&mut notices)?;
                }
                Ok(())
            };
        self.scan(&[], |source| {
            if index == end {
                return Ok(false);
            }
            let mut row = source.into_owned();
            if let Some((_, mut patch)) = restore.take_if(|(position, _)| *position == index) {
                for key in ["turnId", "providerMessageId"] {
                    if let Some(value) = patch.get_mut(key) {
                        row[key] = value.take();
                    }
                }
                if let Some(metadata) = patch.get_mut("streamIdentity")
                    && row["item"].get("metadata").is_none()
                {
                    row["item"]["metadata"] = metadata.take();
                }
                if let Some(Value::Object(request)) = patch.get_mut("ompRequest") {
                    // Some journals retain counts but omit the live timing, or vice versa.
                    // A recorded value, including zero, always wins over the checkpoint.
                    for (key, value) in request {
                        if row["item"]["ompRequest"].get(key).is_none() {
                            row["item"]["ompRequest"][key] = value.take();
                        }
                    }
                }
                if let Some(Value::Object(fields)) = patch.get_mut("item") {
                    for (key, value) in fields {
                        row["item"][key] = value.take();
                    }
                }
                restore = next_edit(&mut restores)?;
            }
            append_notices(&mut rebuilt, index, Some(&row))?;
            if !insertions.is_empty() {
                for key in ["seq", "seqStart", "seqEnd"] {
                    row[key] = json!(shifted(super::num(&row, key)));
                }
                for range in row["sourceSeqRanges"].as_array_mut().unwrap() {
                    for key in ["startSeq", "endSeq"] {
                        range[key] = json!(shifted(super::num(range, key)));
                    }
                }
            }
            append_reconciled(&mut rebuilt, row, staged)?;
            index += 1;
            Ok(true)
        })?;
        append_notices(&mut rebuilt, end, None)?;
        rebuilt.next_seq += shift;
        *self = rebuilt;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_request_replay_enriches_old_checkpoints_and_keeps_live_only_usage() -> Result<()> {
        let mut previous = Timeline::new();
        previous.append(
            json!({"type":"assistant_message","text":"answer","messageId":"live",
                "metadata":{"ompStreamMessageId":"live"}}),
            &json!({"turnId":"turn"}),
        );
        let mut journal = json!({"type":"assistant_message","text":"answer","messageId":"native"});
        let mut enriched = Timeline::new();
        journal["ompRequest"] = json!({"totalTokens":50,"durationMs":123});
        enriched.append(journal.clone(), &json!({}));
        assert!(enriched.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        let rows = enriched.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["item"]["messageId"], "live");
        assert_eq!(rows[0]["item"]["ompRequest"]["totalTokens"], 50);

        let mut replay = Timeline::new();
        journal.as_object_mut().unwrap().remove("ompRequest");
        replay.append(journal.clone(), &json!({}));
        assert!(replay.reconcile_history(&enriched, HistoryCoverage::Complete, false)?);
        let restored = replay.rows();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0]["item"], rows[0]["item"]);
        assert_eq!(restored[0]["turnId"], "turn");

        let mut partial = Timeline::new();
        journal["ompRequest"] = json!({"durationMs":0});
        partial.append(journal, &json!({}));
        assert!(partial.reconcile_history(&replay, HistoryCoverage::Complete, false)?);
        assert_eq!(
            partial.items()[0]["ompRequest"],
            json!({"totalTokens":50,"durationMs":0})
        );
        Ok(())
    }

    #[test]
    fn omp_request_replay_keeps_tool_completion_reachable_across_a_retained_notice() -> Result<()> {
        let mut previous = Timeline::new();
        let turn = json!({"turnId":"turn"});
        let mut call = json!({"type":"tool_call","callId":"tool","status":"running"});
        let answer = json!({"type":"assistant_message","text":"answer"});
        let mut replay = Timeline::history_stage()?;
        replay.append_history_item(call.clone(), &json!({}))?;
        call["ompRequest"] = json!({"totalTokens":42});
        previous.append(call, &turn);
        previous.append(json!({"type":"notification","message":"notice"}), &turn);
        previous.append(answer.clone(), &turn);
        replay.append_history_item(answer, &json!({}))?;
        let done = json!({"type":"tool_call","callId":"tool","status":"completed"});
        previous.append(done.clone(), &turn);
        replay.append_history_item(done, &json!({}))?;
        assert!(replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeline.sqlite3");
        replay.commit_history(&path, "agent")?;
        let saved = Timeline::open_saved(&path, "agent")?;
        for timeline in [&replay, &saved] {
            let page = timeline.page(&json!({"direction":"after","limit":1,
                "cursor":{"epoch":timeline.epoch(),"seq":3}}))?;
            assert_eq!(page["endSeq"], 4);
            let row = &page["rows"][0];
            assert_eq!(row["turnId"], "turn");
            assert_eq!(row["item"]["ompRequest"]["totalTokens"], 42);
            assert_eq!(row["item"]["status"], "completed");
            assert_eq!(
                row["sourceSeqRanges"],
                json!([
                    {"startSeq":1,"endSeq":1},{"startSeq":4,"endSeq":4}
                ])
            );
        }
        Ok(())
    }

    #[test]
    fn staged_replay_streams_sparse_edits_across_the_resident_boundary() -> Result<()> {
        use super::super::{RESIDENT_ROWS, storage};

        let mut previous = Timeline::new();
        let mut replay = Timeline::history_stage()?;
        let turn = json!({"turnId":"turn"});
        let notice = |text| json!({"type":"notification","text":text});
        previous.append(notice("first"), &turn);
        previous.append(notice("second"), &turn);
        for (id, options) in [("early", turn.clone()), ("no-restore", json!({}))] {
            let tool = json!({"type":"tool_call","callId":id,"status":"completed"});
            previous.append(tool.clone(), &options);
            replay.append_history_item(tool, &options)?;
        }
        for i in 2..RESIDENT_ROWS {
            replay
                .append_history_item(json!({"type":"user_message","text":i.to_string()}), &turn)?;
        }
        let mut prompt = json!({"type":"user_message","text":"last","messageId":"native"});
        replay.append_history_item(prompt.clone(), &json!({}))?;
        previous.append(notice("before prompt"), &turn);
        prompt["clientMessageId"] = json!("client");
        prompt["attachments"] = json!([{"type":"text","text":"kept"}]);
        previous.append(prompt.clone(), &turn);
        previous.append(notice("tail"), &turn);

        storage::take_read_counts();
        assert!(replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        // The evicted tool is read once each for indexing, matching and rebuilding.
        // Turn verification and both notice anchors reuse the exact match.
        assert!(storage::take_read_counts().0 <= 3);
        let rows = replay.all_rows()?;
        assert_eq!(rows[0]["item"], notice("first"));
        assert_eq!(rows[1]["item"], notice("second"));
        assert_eq!(rows[2]["item"]["callId"], "early");
        assert_eq!(rows[3]["item"]["callId"], "no-restore");
        assert_eq!(rows[RESIDENT_ROWS + 2]["item"], notice("before prompt"));
        assert_eq!(rows[RESIDENT_ROWS + 3]["item"], prompt);
        assert_eq!(rows[RESIDENT_ROWS + 4]["item"], notice("tail"));
        for (position, row) in rows.iter().enumerate() {
            assert_eq!(row["seq"], position + 1);
        }
        assert_eq!(replay.next_seq(), rows.len() as i64 + 1);
        Ok(())
    }

    #[test]
    fn replay_absorbs_a_separate_request_closure_only_with_identical_accounting() -> Result<()> {
        let turn = json!({"turnId":"turn"});
        let start = json!({"type":"reasoning","text":"checking",
            "metadata":{"ompStreamMessageId":"stream"}});
        let mut previous = Timeline::new();
        let call = |status: &str| json!({"type":"tool_call","callId":"a","status":status});
        previous.append(call("running"), &turn);
        previous.append(start, &turn);
        previous.append(call("completed"), &turn);
        previous.append(
            json!({"type":"reasoning","text":"","metadata":{"ompStreamMessageId":"stream"},
                "ompRequest":{"totalTokens":33}}),
            &turn,
        );
        for tokens in [33, 44] {
            let mut replay = Timeline::new();
            replay.append(call("completed"), &json!({}));
            replay.append(
                json!({"type":"reasoning","text":"checking","ompRequest":{"totalTokens":tokens}}),
                &json!({}),
            );
            let accepted = replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?;
            assert_eq!(accepted, tokens == 33);
            if accepted {
                assert_eq!(replay.len(), 2);
                assert_eq!(replay.items()[1]["ompRequest"]["totalTokens"], 33);
            }
        }
        Ok(())
    }

    #[test]
    fn progress_snapshots_survive_a_replay_that_keeps_only_their_outcome() -> Result<()> {
        let turn = json!({"turnId":"turn"});
        let todo = |status: &str| {
            json!({"type":"todo","items":[{"text":"task","status":status,
                "completed":status == "completed"}]})
        };
        let answer = |text: &str| json!({"type":"assistant_message","text":text});
        let mut previous = Timeline::new();
        previous.append(todo("in_progress"), &turn);
        previous.append(answer("working"), &turn);
        previous.append(
            json!({"type":"compaction","status":"loading","trigger":"auto"}),
            &turn,
        );
        previous.append(
            json!({"type":"compaction","status":"completed","trigger":"auto","preTokens":9}),
            &turn,
        );
        previous.append(todo("completed"), &turn);
        previous.append(answer("done"), &turn);
        let mut replay = Timeline::new();
        replay.append(answer("working"), &json!({}));
        replay.append(
            json!({"type":"compaction","status":"completed","preTokens":9}),
            &json!({}),
        );
        replay.append(answer("done"), &json!({}));
        replay.append(todo("completed"), &json!({}));
        assert!(replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        assert_eq!(replay.items(), previous.items());

        assert_eq!(replay.next_seq(), previous.next_seq());

        let mut changed = Timeline::new();
        changed.append(answer("working"), &json!({}));
        changed.append(
            json!({"type":"compaction","status":"completed","preTokens":9}),
            &json!({}),
        );
        changed.append(answer("done"), &json!({}));
        let compact = json!({"type":"compaction","status":"completed","preTokens":44});
        changed.append(compact.clone(), &json!({}));
        changed.append(todo("pending"), &json!({}));
        assert!(changed.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        let mut expected = previous.items();
        expected.extend([compact, todo("pending")]);
        assert_eq!(changed.items(), expected);
        let tail = changed.next_seq() - 1;
        assert_eq!(changed.rows().last().unwrap()["seq"], tail);

        let mut previous_tail = Timeline::new();
        previous_tail.append(todo("in_progress"), &turn);
        let mut newer = Timeline::history_stage()?;
        newer.append_history_item(todo("completed"), &json!({}))?;
        assert!(newer.reconcile_history(&previous_tail, HistoryCoverage::Complete, false)?);
        assert_eq!(newer.all_items()?, [todo("in_progress"), todo("completed")]);
        assert_eq!(newer.last_item()?, Some(todo("completed")));

        // Without a complete replay the checkpoint is kept as it is.
        let mut partial = Timeline::new();
        partial.append(answer("working"), &json!({}));
        partial.append(answer("done"), &json!({}));
        assert!(!partial.reconcile_history(&previous, HistoryCoverage::Unverified, false)?);
        Ok(())
    }

    #[test]
    fn replay_reconciles_steering_custom_messages_and_daemon_errors() -> Result<()> {
        let turn = json!({"turnId":"turn"});
        let call = |id: &str| json!({"type":"tool_call","callId":id,"status":"completed"});
        let custom = |id: &str| {
            json!({"type":"tool_call","callId":format!("omp-custom-{id}"),"name":"irc:incoming",
                "metadata":{"synthetic":true,"customType":"irc:incoming"},
                "status":"completed","detail":{"type":"plain_text","text":"hello"}})
        };
        let steering = json!({"type":"user_message","text":"also check this",
            "clientMessageId":"steer","messageId":"steer"});
        let thought = |text: &str| json!({"type":"reasoning","text":text,"metadata":{"ompStreamMessageId":"live"}});
        let question = json!({"type":"user_message","text":"check","messageId":"question"});
        let mut previous = Timeline::new();
        previous.append(question.clone(), &turn);
        previous.append(call("first"), &turn);
        previous.append(thought("checking A"), &turn);
        // Sent while the model was thinking; it read it after the second call.
        previous.append(
            steering,
            &json!({"turnId":"turn","providerMessageId":"omp:user:1:steer"}),
        );
        previous.append(thought("\n\nthen B"), &turn);
        previous.append(call("second"), &turn);
        previous.append(custom("00000000-0000-4000-8000-000000000001"), &turn);
        previous.append(
            json!({"type":"assistant_message","text":"[System Error] Provider run failed"}),
            &json!({}),
        );
        let mut replay = Timeline::history_stage()?;
        replay.append_history_item(question, &json!({}))?;
        replay.append_history_item(call("first"), &json!({}))?;
        replay.append_history_item(
            json!({"type":"reasoning","text":"checking A\n\nthen B"}),
            &json!({}),
        )?;
        replay.append_history_item(call("second"), &json!({}))?;
        replay.append_history_item(
            json!({"type":"user_message","text":"also check this","messageId":"entry"}),
            &json!({"providerMessageId":"omp:user:1:steer"}),
        )?;
        replay.append_history_item(custom("ec2d2c1c"), &json!({}))?;
        assert!(replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        let rows = replay.all_rows()?;
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[2]["item"], thought("checking A\n\nthen B"));
        assert_eq!(rows[4]["item"]["clientMessageId"], "steer");
        assert_eq!(rows[5]["turnId"], "turn");
        assert_eq!(
            rows[5]["item"],
            custom("00000000-0000-4000-8000-000000000001")
        );
        assert_eq!(
            rows[6]["item"]["text"],
            "[System Error] Provider run failed"
        );

        // A block whose rows do not add up to the replayed one stays unmatched.
        let mut previous = Timeline::new();
        previous.append(thought("checking A"), &turn);
        previous.append(thought(" and C"), &json!({"turnId":"other"}));
        let mut replay = Timeline::new();
        replay.append(thought("checking A then B"), &json!({}));
        assert!(!replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        Ok(())
    }

    #[test]
    fn fork_replay_restores_the_operator_identity_only_for_the_same_history() -> Result<()> {
        let attached = |text| {
            crate::activity::build_fork_context(&json!({"rows":[
                {"seq":1,"item":{"type":"assistant_message","text":text}}
            ]}))
            .map(|mut result| result["attachment"].take())
        };
        let history = attached("first answer")?;
        let mut previous = Timeline::new();
        let locator = json!({"providerMessageId":"omp:user:2:fork","turnId":"turn"});
        previous.append(
            json!({"type":"user_message","text":"continue","clientMessageId":"client",
            "messageId":"client","attachments":[history]}),
            &locator,
        );
        let replay = |attachment: &Value| -> Result<Timeline> {
            let mut replay = Timeline::history_stage()?;
            let echo = json!({"type":"user_message","messageId":"native",
                "text":format!("{}\n\ncontinue", attachment["text"].as_str().unwrap())});
            for item in crate::agent::notifications::project_agent_messages(&echo) {
                replay.append_history_item(item, &locator)?;
            }
            Ok(replay)
        };
        let mut same = replay(&history)?;
        assert!(same.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        let row = same.submitted_user_message("client")?.unwrap();
        assert_eq!(row["item"]["text"], "continue");
        assert_eq!(row["item"]["attachments"][0], history);
        let mut different = replay(&attached("different answer")?)?;
        assert!(!different.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        Ok(())
    }

    #[test]
    fn submitted_messages_match_replay_despite_legacy_ids_and_block_spacing() -> Result<()> {
        let summary = "<chat-history-summary>\nearlier\n</chat-history-summary>";
        let submitted = |text: &str, client: &str| json!({"type":"user_message","text":text,"clientMessageId":client,"messageId":client});
        let replayed =
            |text: &str, entry: &str| json!({"type":"user_message","text":text,"messageId":entry});
        let answer = json!({"type":"assistant_message","text":"answer"});
        let mut previous = Timeline::new();
        // Saved before submitted messages recorded their provider message.
        previous.append(
            submitted("first", "legacy"),
            &json!({"turnId":"one","timestamp":"2026-01-01T00:00:00Z"}),
        );
        previous.append(answer.clone(), &json!({"turnId":"one"}));
        // Its blocks were joined without the separator the provider received.
        previous.append(
            submitted(&format!("{summary}next"), "current"),
            &json!({"turnId":"two","providerMessageId":"omp:user:2:handoff"}),
        );
        let replay = |first: &str| -> Result<Timeline> {
            let mut replay = Timeline::history_stage()?;
            let digest = omp_user_digest(&json!(first)).unwrap();
            replay.append_history_item(
                replayed(first, "entry-1"),
                &json!({"providerMessageId":format!("omp:user:1767225600100:{digest}"),
                    "timestamp":"2026-01-01T00:00:30Z"}),
            )?;
            replay.append_history_item(answer.clone(), &json!({}))?;
            replay.append_history_item(
                replayed(&format!("{summary}\n\nnext"), "entry-2"),
                &json!({"providerMessageId":"omp:user:2:handoff"}),
            )?;
            Ok(replay)
        };
        let mut matched = replay("first")?;
        assert!(matched.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        let rows = matched.all_rows()?;
        assert_eq!(rows[0]["item"]["clientMessageId"], "legacy");
        assert_eq!(rows[0]["turnId"], "one");
        assert_eq!(rows[2]["item"]["clientMessageId"], "current");
        assert_eq!(rows[2]["item"]["text"], format!("{summary}\n\nnext"));

        let mut queued = Timeline::new();
        queued.append(
            submitted("first", "delivered"),
            &json!({"turnId":"one","timestamp":"2026-01-01T00:00:30Z"}),
        );
        let mut delivered = replay("first")?;
        assert!(delivered.reconcile_history(&queued, HistoryCoverage::Complete, false)?);
        assert_eq!(delivered.all_items()?[0]["clientMessageId"], "delivered");

        // A legacy message never matches different text at its place.
        let mut different = replay("other")?;
        assert!(!different.reconcile_history(&previous, HistoryCoverage::Complete, false)?);

        let mut duplicate = replay("first")?;
        duplicate.append_history_item(
            replayed("first", "entry-3"),
            &json!({"providerMessageId":format!("omp:user:1767225600900:{}", omp_user_digest(&json!("first")).unwrap())}),
        )?;
        assert!(!duplicate.reconcile_history(&previous, HistoryCoverage::Complete, false)?);

        let mut no_locator = Timeline::new();
        no_locator.append(
            submitted("", "image"),
            &json!({"turnId":"one","timestamp":"2026-01-01T00:00:00Z"}),
        );
        let mut image = Timeline::new();
        image.append(
            replayed("[Image]", "entry-image"),
            &json!({"providerMessageId":"omp:user:1767225600100:image"}),
        );
        assert!(!image.reconcile_history(&no_locator, HistoryCoverage::Complete, false)?);

        for (text, timestamp) in [
            ("", "2026-01-01T00:00:00Z"),
            ("fi rst", "2026-01-01T00:00:00Z"),
            ("first", "2026-01-01T01:00:00Z"),
        ] {
            let mut old = Timeline::new();
            old.append(
                submitted(text, "legacy"),
                &json!({"turnId":"one","timestamp":timestamp}),
            );
            assert!(!replay("first")?.reconcile_history(&old, HistoryCoverage::Complete, false)?);
        }
        Ok(())
    }

    #[test]
    fn a_steer_cannot_move_past_another_user_or_cross_a_turn() -> Result<()> {
        let user = |id: &str| json!({"type":"user_message","clientMessageId":id,"text":id});
        let first = json!({"turnId":"a","providerMessageId":"omp:user:1:first"});
        let steer = json!({"turnId":"a","providerMessageId":"omp:user:2:steer"});
        let next = json!({"turnId":"b","providerMessageId":"omp:user:3:next"});
        let answer = json!({"type":"assistant_message","text":"answer"});
        let mut old = Timeline::new();
        old.append(user("first"), &first);
        old.append(user("steer"), &steer);
        old.append(user("next"), &next);
        old.append(answer.clone(), &next);
        let mut replay = Timeline::new();
        replay.append(user("first"), &first);
        replay.append(user("next"), &next);
        replay.append(user("steer"), &steer);
        replay.append(answer.clone(), &next);
        assert!(!replay.reconcile_history(&old, HistoryCoverage::Complete, false)?);

        let mut replay = Timeline::new();
        replay.append(user("first"), &first);
        replay.append(user("steer"), &steer);
        replay.append(answer, &next);
        replay.append(user("next"), &next);
        assert!(!replay.reconcile_history(&old, HistoryCoverage::Complete, false)?);
        Ok(())
    }

    #[test]
    fn matching_content_cannot_change_turn_or_impersonate_a_custom_call() -> Result<()> {
        let first = json!({"turnId":"A"});
        let second = json!({"turnId":"B"});
        let tool = |id: &str| json!({"type":"tool_call","callId":id,"name":"read"});
        let mut previous = Timeline::new();
        previous.append(tool("omp-custom-real"), &first);
        for (id, turn) in [("omp-custom-other", &first), ("omp-custom-real", &second)] {
            let mut replay = Timeline::new();
            replay.append(tool(id), turn);
            assert!(!replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        }
        let mut previous = Timeline::new();
        let mut replay = Timeline::new();
        for turn in [&first, &second] {
            previous.append(tool("reused"), turn);
            replay.append(tool("reused"), turn);
        }
        assert!(replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        assert_eq!(replay.len(), 2);
        Ok(())
    }

    #[test]
    fn native_identity_can_select_one_of_two_identical_thoughts() -> Result<()> {
        let thought = |id: &str| json!({"type":"reasoning","messageId":id,"text":"checking"});
        let mut previous = Timeline::new();
        previous.append(thought("two"), &json!({"turnId":"second"}));
        let mut replay = Timeline::new();
        replay.append(thought("one"), &json!({"turnId":"first"}));
        replay.append(thought("two"), &json!({"turnId":"second"}));
        assert!(replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        assert_eq!(replay.items(), [thought("one"), thought("two")]);
        Ok(())
    }

    #[test]
    fn every_repeated_thought_must_be_accounted_for_in_order() -> Result<()> {
        let mut previous = Timeline::new();
        let mut replay = Timeline::new();
        for id in ["one", "two"] {
            let turn = json!({"turnId":id});
            let call = json!({"type":"tool_call","callId":id,"name":"read"});
            let thought = json!({"type":"reasoning","text":"checking"});
            let mut live = thought.clone();
            live["metadata"] = json!({"ompStreamMessageId":id});
            previous.append(live, &turn);
            previous.append(call.clone(), &turn);
            replay.append(thought, &json!({}));
            replay.append(call, &json!({}));
        }
        assert!(replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        assert_eq!(replay.items(), previous.items());
        Ok(())
    }

    #[test]
    fn omp_restart_retains_checkpoint_for_ambiguous_or_conflicting_replay() -> Result<()> {
        let mut previous = Timeline::new();
        previous.append(
            json!({"type":"reasoning","text":"same","metadata":{"ompStreamMessageId":"live"}}),
            &json!({"turnId":"turn"}),
        );
        for candidate in [
            json!({"type":"reasoning","text":"same","metadata":{"ompStreamMessageId":"other"}}),
            json!({"type":"reasoning","text":"same","metadata":{"extra":"other"}}),
            json!({"type":"reasoning","text":"sam"}),
        ] {
            let mut replay = Timeline::new();
            replay.append(candidate, &json!({}));
            assert!(!replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        }
        let mut replay = Timeline::new();
        for turn in ["one", "two"] {
            replay.append(
                json!({"type":"reasoning","text":"same"}),
                &json!({"turnId":turn}),
            );
        }
        assert!(!replay.reconcile_history(&previous, HistoryCoverage::Complete, false)?);
        Ok(())
    }

    #[test]
    fn native_revision_requires_exact_match_and_is_invalidated_by_every_writer() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("timeline.sqlite3");
        let marker = json!({"native":{"path":"session.jsonl","length":42}});
        let mut timeline = Timeline::new();
        timeline.append(
            json!({"type":"user_message","text":"hello","messageId":"one"}),
            &json!({}),
        );
        timeline.set_replay_revision(Some(marker.clone()));
        timeline.persist(&path, "agent").unwrap();
        drop(timeline);
        let timeline = Timeline::load(&path, "agent").unwrap();
        assert!(timeline.matches_native_revision(Some(&marker)));
        assert!(!timeline.matches_native_revision(None));
        assert!(!timeline.matches_native_revision(Some(&json!({"native":{"length":43}}))));
        drop(timeline);
        // An older writer knows only timeline_rows, not certificate metadata.
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute(
                "UPDATE timeline_rows SET row_json = row_json WHERE position = 0",
                [],
            )
            .unwrap();
        drop(writer);
        let mut timeline = Timeline::load(&path, "agent").unwrap();
        assert!(!timeline.matches_native_revision(Some(&marker)));
        timeline
            .certify_native_revision(Some(marker.clone()))
            .unwrap();
        timeline
            .append_persisted(
                &path,
                "agent",
                json!({"type":"assistant_message","text":"reply","messageId":"two"}),
                &json!({}),
            )
            .unwrap();
        assert!(!timeline.matches_native_revision(Some(&marker)));
        drop(timeline);
        assert!(
            Timeline::load(&path, "agent")
                .unwrap()
                .native_revision()
                .is_none()
        );
    }

    #[test]
    fn streamed_history_stage_bounds_residency_and_rolls_back_failed_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("timeline.sqlite3");
        let mut current = Timeline::new();
        current.append(
            json!({"type":"user_message","text":"hello","messageId":"one"}),
            &json!({}),
        );
        current.append(
            json!({"type":"notification","text":"daemon notice"}),
            &json!({}),
        );
        let marker = json!({"native":{"length":42}});
        current.set_replay_revision(Some(marker.clone()));
        current.persist(&path, "agent").unwrap();
        let before = current.all_rows().unwrap();
        let epoch = current.epoch().to_owned();

        let mut staged = Timeline::history_stage().unwrap();
        staged
            .append_history_item(
                json!({"type":"user_message","text":"hello","messageId":"one"}),
                &json!({}),
            )
            .unwrap();
        for index in 1..600 {
            staged.append_history_item(
                json!({"type":"user_message","text":"x".repeat(16384),"messageId":format!("message-{index}")}),
                &json!({}),
            ).unwrap();
        }
        assert!(staged.base > 0);
        assert!(staged.rows.len() <= super::super::RESIDENT_ROWS);
        assert!(staged.sizes.iter().sum::<u64>() <= super::super::RESIDENT_BYTES);
        assert!(
            staged
                .reconcile_history(&current, HistoryCoverage::Complete, false)
                .unwrap()
        );
        staged.set_replay_revision(Some(json!({"native":{"length":999}})));

        let writer = Connection::open(&path).unwrap();
        writer.execute_batch(
            "CREATE TRIGGER reject_history BEFORE INSERT ON timeline_rows
             WHEN NEW.position = 200 BEGIN SELECT RAISE(ABORT, 'injected replacement failure'); END;",
        ).unwrap();
        assert!(staged.commit_history(&path, "agent").is_err());
        let saved = Timeline::load(&path, "agent").unwrap();
        assert_eq!(saved.all_rows().unwrap(), before);
        assert_eq!(saved.epoch(), epoch);
        assert!(saved.matches_native_revision(Some(&marker)));
        drop(saved);
        writer.execute_batch("DROP TRIGGER reject_history").unwrap();

        staged.commit_history(&path, "agent").unwrap();
        let saved = Timeline::load(&path, "agent").unwrap();
        assert_eq!(saved.len(), 601);
        assert_eq!(saved.next_seq(), 602);
        assert_eq!(saved.last_item().unwrap().unwrap()["text"], "daemon notice");
        assert!(saved.matches_native_revision(Some(&json!({"native":{"length":999}}))));
    }
}
