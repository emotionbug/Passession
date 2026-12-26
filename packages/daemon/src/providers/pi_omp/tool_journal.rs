//! Only the admitted native session may supply a journal. Index offsets, not
//! results: a live write inspects new records at most once and a detail read
//! seeks directly to the result. No path comes from a tool or timeline event.
use super::history::{self, OmpSnapshot};
use crate::providers::api::ProviderSpec;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MIN_STRING: usize = 1024;
const MAX_RECORD: usize = 64 << 20;

#[derive(Clone, Debug)]
pub struct ToolJournal {
    source: Source,
    index: Arc<Mutex<Index>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Source {
    path: PathBuf,
    session: String,
}

#[derive(Debug, Default)]
struct Index {
    end: u64,
    offsets: HashMap<String, (u64, usize)>,
    synced: u64,
}

impl ToolJournal {
    pub(super) async fn for_session(
        spec: &ProviderSpec,
        file: &str,
        session: &str,
        original: Option<&str>,
        snapshot: Option<&OmpSnapshot>,
    ) -> Option<Self> {
        let path = Path::new(file);
        if session.is_empty() || !path.is_absolute() || path.extension()? != "jsonl" {
            return None;
        }
        // Restores already verified the original handle. For a new session
        // the process may nominate a file only under the host's sessions root.
        let path = if let Some(original) = original {
            if original != file
                || snapshot.is_some_and(|s| !s.complete() || s.descriptor["sessionId"] != session)
            {
                return None;
            }
            tokio::fs::canonicalize(path).await.ok()?
        } else {
            let root = history::sessions_dir("omp", &spec.command, &spec.env, &Value::Null)
                .await
                .ok()?;
            if !path.starts_with(&root) || history::lexical_path(path) != path {
                return None;
            }
            path.to_owned()
        };
        let (end, offsets) = snapshot
            .map(OmpSnapshot::result_offsets)
            .unwrap_or_default();
        Some(Self {
            source: Source {
                path,
                session: session.to_owned(),
            },
            index: Arc::new(Mutex::new(Index {
                end,
                offsets,
                synced: 0,
            })),
        })
    }

    pub(crate) fn record(&self, item: &Value) -> Option<ToolRecord> {
        if !matches!(
            item["status"].as_str(),
            Some("completed" | "failed" | "canceled")
        ) || !has_large_string(item)
        {
            return None;
        }
        let mut reader = self.source.open()?;
        let call_id = item["callId"].as_str()?;
        let (offset, length) = self.index.lock().ok()?.locate(&mut reader, call_id)?;
        let message = read_result(reader, offset, length, item)?;
        let record = ToolRecord {
            source: self.source.clone(),
            offset,
            length,
            digest: digest(item)?,
            item: Value::Null,
            fields: Vec::new(),
        };
        record.extract(item, &message)
    }
}

impl Source {
    fn open(&self) -> Option<BufReader<File>> {
        if std::fs::canonicalize(&self.path).ok()? != self.path {
            return None;
        }
        let file = crate::files::open_no_follow(&self.path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut reader = BufReader::new(file);
        let mut lines = String::new();
        let mut prefix = (&mut reader).take(128 * 1024);
        for _ in 0..2 {
            if prefix.read_line(&mut lines).ok()? == 0 || !lines.ends_with('\n') {
                return None;
            }
            if let Some(header) = history::header("omp", &lines) {
                return (header["id"] == self.session).then_some(reader);
            }
        }
        None
    }
}

impl Index {
    fn locate(&mut self, reader: &mut BufReader<File>, call: &str) -> Option<(u64, usize)> {
        let file = reader.get_ref();
        let length = file.metadata().ok()?.len();
        if length < self.end {
            return None;
        }
        if length > self.synced {
            // Never replace the only committed copy with an in-flight append.
            file.sync_data().ok()?;
            self.synced = length;
        }
        if length > self.end {
            reader.seek(SeekFrom::Start(self.end)).ok()?;
            let mut tail = reader.take(length - self.end);
            let mut bytes = Vec::new();
            loop {
                bytes.clear();
                let size = (&mut tail)
                    .take(MAX_RECORD as u64)
                    .read_until(b'\n', &mut bytes)
                    .ok()?;
                if size == MAX_RECORD && !bytes.ends_with(b"\n") {
                    self.end += (size + tail.skip_until(b'\n').ok()?) as u64;
                    continue;
                }
                if size == 0 || !bytes.ends_with(b"\n") {
                    break;
                }
                if let Ok(entry) = serde_json::from_slice::<history::JournalRecord>(&bytes)
                    && let Some(result) = entry.result_key()
                {
                    result.index(&mut self.offsets, self.end, size);
                }
                self.end += size as u64;
            }
        }
        self.offsets.get(call).copied()
    }
}

fn read_result(
    mut reader: BufReader<File>,
    offset: u64,
    length: usize,
    item: &Value,
) -> Option<Value> {
    if length > MAX_RECORD {
        return None;
    }
    reader.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).ok()?;
    if !bytes.ends_with(b"\n") {
        return None;
    }
    let mut entry: Value = serde_json::from_slice(&bytes).ok()?;
    if entry["id"].as_str().is_none_or(str::is_empty) {
        return None;
    }
    let job = entry["type"] == "custom" && entry["customType"] == "job_result";
    let frame = if job {
        entry.get_mut("data")?
    } else if entry["type"] == "message" && entry["message"]["role"] == "toolResult" {
        entry.get_mut("message")?
    } else {
        return None;
    };
    if frame["toolCallId"] != item["callId"] || frame["toolName"] != item["name"] {
        return None;
    }
    Some(if job {
        frame.get_mut("result")?.take()
    } else {
        frame.take()
    })
}

/// The adapter can reshape, truncate or augment a native tool result. Retain
/// everything except strings proven byte-for-byte reproducible, including
/// image URLs, progress merged from live events, and non-native metadata.
#[derive(Serialize, Deserialize)]
pub(crate) struct ToolRecord {
    source: Source,
    offset: u64,
    length: usize,
    digest: String,
    item: Value,
    fields: Vec<(String, usize)>,
}

fn digest(item: &Value) -> Option<String> {
    struct Writer(Sha256);
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer(Sha256::new());
    serde_json::to_writer(&mut writer, item).ok()?;
    Some(hex::encode(writer.0.finalize()))
}

fn has_large_string(value: &Value) -> bool {
    match value {
        Value::String(s) => s.len() >= MIN_STRING,
        Value::Object(fields) => fields.values().any(has_large_string),
        Value::Array(array) => array.iter().any(has_large_string),
        _ => false,
    }
}

fn collect<'a>(value: &'a Value, strings: &mut Vec<&'a str>) {
    match value {
        Value::String(s) if s.len() >= MIN_STRING => strings.push(s),
        Value::Object(fields) => fields.values().for_each(|v| collect(v, strings)),
        Value::Array(array) => array.iter().for_each(|v| collect(v, strings)),
        _ => {}
    }
}

fn with_strings<T>(message: &Value, use_strings: impl FnOnce(&[&str]) -> T) -> T {
    let mut strings = Vec::new();
    collect(&message["content"], &mut strings);
    collect(&message["details"], &mut strings);
    let mut parts = message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str());
    let first = parts.next().unwrap_or_default();
    let mut joined = String::new();
    for part in parts {
        if joined.is_empty() {
            joined.push_str(first);
        }
        joined.push('\n');
        joined.push_str(part);
    }
    let text = if joined.is_empty() { first } else { &joined };
    let capped;
    if text.len() >= MIN_STRING {
        strings.extend([text, text.trim()]);
        if text.len() > 65536 {
            capped = crate::activity::utf16_prefix(text, 65536);
            strings.push(&capped);
        }
    }
    use_strings(&strings)
}

impl ToolRecord {
    fn extract(mut self, item: &Value, message: &Value) -> Option<Self> {
        with_strings(message, |strings| {
            if !strings.is_empty() {
                let index: HashMap<_, _> =
                    strings.iter().enumerate().map(|(i, s)| (*s, i)).collect();
                self.item = strip(item, &index, &mut String::new(), &mut self.fields);
            }
        });
        (!self.fields.is_empty()).then_some(self)
    }

    pub(crate) fn restore(mut self, preview: &Value) -> Option<Value> {
        if self.item["callId"] != preview["callId"] || self.item["name"] != preview["name"] {
            return None;
        }
        let message = read_result(self.source.open()?, self.offset, self.length, preview)?;
        with_strings(&message, |strings| {
            for (path, index) in self.fields {
                *self.item.pointer_mut(&path)? = Value::from(*strings.get(index)?);
            }
            Some(())
        })?;
        (digest(&self.item)? == self.digest).then_some(self.item)
    }
}

fn strip(
    value: &Value,
    index: &HashMap<&str, usize>,
    path: &mut String,
    fields: &mut Vec<(String, usize)>,
) -> Value {
    let end = path.len();
    match value {
        Value::String(s) if s.len() >= MIN_STRING => {
            if !matches!(path.as_str(), "/name" | "/callId")
                && let Some(&source) = index.get(s.as_str())
            {
                fields.push((path.clone(), source));
                Value::Null
            } else {
                value.clone()
            }
        }
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| {
                    path.push('/');
                    for ch in key.chars() {
                        match ch {
                            '/' => path.push_str("~1"),
                            '~' => path.push_str("~0"),
                            _ => path.push(ch),
                        }
                    }
                    let stored = strip(value, index, path, fields);
                    path.truncate(end);
                    (key.clone(), stored)
                })
                .collect(),
        ),
        Value::Array(array) => Value::Array(
            array
                .iter()
                .enumerate()
                .map(|(i, value)| {
                    use std::fmt::Write;
                    write!(path, "/{i}").unwrap();
                    let stored = strip(value, index, path, fields);
                    path.truncate(end);
                    stored
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn journal_results_require_complete_matching_records_and_reject_rewrites() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?.join("session.jsonl");
        let journal = ToolJournal {
            source: Source {
                path: path.clone(),
                session: "native".into(),
            },
            index: Default::default(),
        };
        let output = "output".repeat(2048);
        let diff = "added".repeat(2048);
        let text = json!({"type":"text","text":output});
        let item = json!({"type":"tool_call","callId":"eval-1","name":"eval","status":"completed",
            "detail":{"type":"unknown","input":{"title":"Chart"},"output":{"content":[text,
                {"type":"image","url":"file:///cached.png"}],"details":{"a/b~":diff}}}});
        assert!(journal.record(&item).is_none());
        let header = json!({"type":"session","id":"native","cwd":root.path()});
        let entry = json!({"type":"message","id":"result","message":{"role":"toolResult",
            "toolCallId":"eval-1","toolName":"eval","content":[text],"details":{"a/b~":diff}}});
        let bytes = format!("{header}\n{entry}");
        std::fs::write(&path, &bytes)?;
        assert!(journal.record(&item).is_none());
        File::options().append(true).open(&path)?.write_all(b"\n")?;
        let record = serde_json::to_string(&journal.record(&item).unwrap())?;
        assert!(!record.contains(&output) && !record.contains(&diff));
        let preview = crate::agent::tool_details::preview(&item).unwrap();
        let restore = || {
            serde_json::from_str::<ToolRecord>(&record)
                .unwrap()
                .restore(&preview)
        };
        assert_eq!(restore().as_ref(), Some(&item));
        let mut different = item.clone();
        different["callId"] = json!("eval-2");
        assert!(journal.record(&different).is_none());
        let altered = format!("{bytes}\n").replace("output", "edited");
        std::fs::write(&path, &altered)?;
        assert!(restore().is_none());
        std::fs::write(&path, format!("{bytes}\n").replace("native", "forged"))?;
        assert!(restore().is_none() && journal.record(&item).is_none());
        Ok(())
    }
}
