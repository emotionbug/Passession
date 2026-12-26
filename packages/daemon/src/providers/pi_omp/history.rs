use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::LazyLock,
    time::SystemTime,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json, value::RawValue};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader},
};

use super::eval_images::Images;
use super::events::{Mapper, omp_task_completions, omp_task_rows, omp_task_status};
use crate::providers::api::{
    EventSink, HistoryCoverage, LaunchContext, ProviderSpec, SubagentHistoryRequest, subagent_row,
};

static TITLE_PREFIX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}[-:]\d{2}[-:]\d{2}").unwrap());
static WINDOWS_PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[a-zA-Z]:[\\/]|^[/\\]{2}\?[/\\]|^\\{2}[^/\\]+[/\\][^/\\]+").unwrap()
});

#[derive(Default)]
pub struct History {
    pub descriptor: Value,
    pub events: Vec<Value>,
    /// False for a torn/invalid record, missing branch/ancestor, or missing file.
    pub complete: bool,
}

impl History {
    pub(super) fn subagent_events(&self) -> impl Iterator<Item = &Value> {
        self.events
            .iter()
            .filter(|event| event["type"] == "provider_subagent")
            .map(|event| &event["event"])
    }

    #[cfg(test)]
    fn timeline(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.events
            .iter()
            .filter(|event| event["type"] == "timeline")
            .map(|event| &event["item"])
    }
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn record(line: &str) -> Option<Value> {
    serde_json::from_str::<Value>(line.trim())
        .ok()
        .filter(Value::is_object)
}

fn iso(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn date_ms(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_f64().filter(|n| n.is_finite()) {
        return Some(n as i64);
    }
    let text = value.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .map(|d| d.timestamp_millis())
        .ok()
        .or_else(|| {
            DateTime::parse_from_rfc2822(text)
                .map(|d| d.timestamp_millis())
                .ok()
        })
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
                .map(|d| d.and_utc().timestamp_millis())
        })
}

pub fn replay_timestamp(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        let s = s.trim();
        return date_ms(&json!(s)).map(|_| s.to_owned());
    }
    let n = value.as_f64().filter(|n| n.is_finite())?;
    iso(if n > 1_000_000_000_000.0 {
        n
    } else {
        n * 1000.0
    } as i64)
}

pub fn message_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    content
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

fn descriptor_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        let text = text.trim();
        return (!text.is_empty()).then(|| text.to_owned());
    }
    let text = message_text(content);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == text.len() {
        Some(text)
    } else {
        Some(trimmed.to_owned())
    }
}

fn model_id(provider: &Value, model: &Value) -> Option<String> {
    Some(format!("{}/{}", nonempty(provider)?, nonempty(model)?))
}

fn entry_model(entry: &Value) -> Option<String> {
    match entry["type"].as_str() {
        Some("model_change") => model_id(&entry["provider"], &entry["modelId"]),
        Some("message") => model_id(&entry["message"]["provider"], &entry["message"]["model"]),
        _ => None,
    }
}

fn pi_title(entry: &Value) -> Option<String> {
    (entry["type"] == "session_info")
        .then(|| nonempty(&entry["name"]).map(str::to_owned))
        .flatten()
}

fn valid_header(entry: &Value) -> bool {
    entry["type"] == "session"
        && entry["id"].as_str().is_some_and(|s| !s.is_empty())
        && entry["cwd"].as_str().is_some_and(|s| !s.is_empty())
}

fn title_slot(entry: &Value) -> bool {
    entry["type"] == "title"
        && entry["v"] == 1
        && entry["title"].is_string()
        && entry["updatedAt"].is_string()
        && entry["pad"].is_string()
        && (entry.get("source").is_none()
            || matches!(entry["source"].as_str(), Some("auto" | "user")))
}

fn omp_header(mut entry: Value, slot: Option<Value>) -> Option<Value> {
    if !valid_header(&entry) {
        return None;
    }
    if let Some(mut slot) = slot {
        let fields = entry.as_object_mut().unwrap();
        for (from, to) in [("title", "title"), ("source", "titleSource")] {
            if nonempty(&slot[from]).is_some() {
                fields.insert(to.into(), slot[from].take());
            } else {
                fields.remove(to);
            }
        }
    }
    Some(entry)
}

pub(super) fn header(family: &str, chunk: &str) -> Option<Value> {
    let mut lines = chunk.lines();
    let first = record(lines.next()?);
    if family != "omp" {
        return first.filter(valid_header);
    }
    let (first, slot) = match first {
        Some(entry) if title_slot(&entry) => (None, Some(entry)),
        other => (other, None),
    };
    omp_header(first.or_else(|| lines.find_map(record))?, slot)
}

/// A worker must never resume the live file: OMP moves a second writer to a
/// continuation that future resumes will follow. Only publish verified native
/// forks from the worker's private session directory.
pub(super) struct ForkJournal {
    pub path: PathBuf,
    pub id: String,
}

impl ForkJournal {
    pub fn from_state(state: &Value, directory: &Path) -> Result<Self> {
        let path = state["sessionFile"]
            .as_str()
            .map(Path::new)
            .filter(|p| {
                p.parent() == Some(directory)
                    && p.extension().is_some_and(|e| e == "jsonl")
                    && p.file_stem().is_some_and(|s| s != "." && s != "..")
            })
            .context("OMP did not create its fork in the private session directory")?;
        let id = nonempty(&state["sessionId"]).context("OMP did not report a fork id")?;
        Ok(Self {
            path: path.into(),
            id: id.into(),
        })
    }

    async fn open(&self, parent: &str) -> Result<(BufReader<fs::File>, String, Value)> {
        ensure!(
            fs::symlink_metadata(&self.path).await?.is_file(),
            "Invalid OMP fork file"
        );
        let mut reader = BufReader::new(fs::File::open(&self.path).await?);
        let mut first = String::new();
        reader.read_line(&mut first).await?;
        let mut header = record(&first).context("Missing OMP fork header")?;
        if title_slot(&header) {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            header = record(&line).context("Missing OMP fork header after title")?;
        } else {
            first.clear();
        }
        ensure!(
            valid_header(&header)
                && header["id"] == self.id
                && header["parentSession"] == parent
                && header["forkTrigger"] == "fork"
                && header["continuationOf"].is_null(),
            "OMP did not persist a fork of the requested conversation"
        );
        Ok((reader, first, header))
    }

    pub async fn publish(
        &self,
        original: &Path,
        source_id: &str,
        cut: Option<&Self>,
    ) -> Result<PathBuf> {
        self.open(source_id).await?;
        let file = cut.unwrap_or(self);
        let destination = original.with_file_name(file.path.file_name().unwrap());
        let journal = if let Some(cut) = cut {
            // RPC fork(entryId) points at the private snapshot by path. Keep
            // OMP's title slot, tool batches and transcript bytes intact; only
            // the parent must refer to the durable original.
            let (mut reader, slot, mut header) = cut
                .open(self.path.to_str().context("Invalid OMP snapshot path")?)
                .await?;
            header["parentSession"] = json!(original);
            let path = cut.path.with_extension("publish");
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut output = options.open(&path).await?;
            output.write_all(slot.as_bytes()).await?;
            output.write_all(&serde_json::to_vec(&header)?).await?;
            output.write_all(b"\n").await?;
            tokio::io::copy(&mut reader, &mut output).await?;
            output.flush().await?;
            path
        } else {
            self.path.clone()
        };
        // Local spills live beside the journal. Publish the journal last,
        // without replacing an existing conversation even on an id collision.
        let artifacts = file.path.with_extension("");
        let target = destination.with_extension("");
        let has_artifacts = fs::try_exists(&artifacts).await?;
        ensure!(
            !fs::try_exists(&destination).await? && !fs::try_exists(&target).await?,
            "OMP fork destination already exists"
        );
        if has_artifacts {
            ensure!(
                fs::symlink_metadata(&artifacts).await?.is_dir(),
                "Invalid OMP fork artifacts"
            );
            fs::rename(&artifacts, &target).await?;
        }
        if let Err(error) = fs::hard_link(&journal, &destination).await {
            if has_artifacts {
                fs::rename(&target, &artifacts).await?;
            }
            return Err(error.into());
        }
        Ok(destination)
    }
}

const PREVIEW_HEAD: usize = 64 * 1024;
const PREVIEW_TAIL: usize = 256 * 1024;

async fn preview_bytes(path: &Path) -> Result<(Vec<u8>, SystemTime)> {
    let mut file = fs::File::open(path).await?;
    let meta = file.metadata().await?;
    // Read intersecting windows once. For long transcripts the gap is
    // omitted; the two slices are always decoded and parsed independently.
    let size = meta.len().min((PREVIEW_HEAD + PREVIEW_TAIL) as u64) as usize;
    let mut bytes = vec![0; size];
    if meta.len() == size as u64 {
        file.read_exact(&mut bytes).await?;
    } else {
        file.read_exact(&mut bytes[..PREVIEW_HEAD]).await?;
        file.seek(std::io::SeekFrom::Start(meta.len() - PREVIEW_TAIL as u64))
            .await?;
        file.read_exact(&mut bytes[PREVIEW_HEAD..]).await?;
    }
    Ok((bytes, meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
}

fn pi_thinking(entry: &Value) -> Option<Value> {
    (entry["type"] == "thinking_level_change")
        .then(|| nonempty(&entry["thinkingLevel"]).map(Value::from))
        .flatten()
}

fn omp_path_title(path: &Path) -> Option<&str> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|s| !TITLE_PREFIX.is_match(s))
        .filter(|s| !(s.len() >= 8 && s.bytes().all(|c| c.is_ascii_hexdigit())))
}

/// Preserve the pre-launch file handle, branch and record lengths. Startup can
/// append live events or replace the journal before the manager requests replay.
pub(super) struct OmpSnapshot {
    journal: OmpJournal,
    path: PathBuf,
    pub descriptor: Value,
    pub active_ids: Option<HashSet<String>>,
    pub bridged_tools: Value,
}

impl OmpSnapshot {
    pub async fn open(path: &Path) -> Result<Option<Box<Self>>> {
        let mut journal = match OmpJournal::open(path, None).await {
            Ok(journal) => journal,
            Err(error) if missing_file(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        // Resume needs settings, not user prompts or tool output. In old files
        // without a default model change the latest real assistant supplies it.
        let mut metadata = BranchMetadata::default();
        for i in 0..journal.chain.len() {
            match journal.locations[journal.chain[i]].kind {
                EntryKind::Setting | EntryKind::Preset => {
                    metadata.observe(&journal.entry(i).await?)
                }
                _ => metadata.previous_fallback = false,
            }
        }
        if !metadata.explicit_default && metadata.role_model.is_none() {
            for i in (0..journal.chain.len()).rev() {
                if journal.locations[journal.chain[i]].kind == EntryKind::ModelCandidate {
                    metadata.observe(&journal.entry(i).await?);
                    if metadata.default_model.is_some() {
                        break;
                    }
                }
            }
        }
        let descriptor = journal.descriptor(path, metadata).unwrap_or(Value::Null);
        // The largest tool response is not scratch space we need to keep
        // resident throughout native process startup.
        if journal.bytes.capacity() > 64 * 1024 {
            journal.bytes = Vec::new();
        }
        Ok(Some(Box::new(Self {
            journal,
            path: path.to_owned(),
            descriptor,
            active_ids: None,
            bridged_tools: Value::Null,
        })))
    }

    pub fn complete(&self) -> bool {
        self.journal.complete
    }

    pub(super) fn result_offsets(&self) -> (u64, HashMap<String, (u64, usize)>) {
        let mut offsets = HashMap::new();
        for &i in &self.journal.chain {
            let location = &self.journal.locations[i];
            if let Some(result) = &location.result {
                result.index(&mut offsets, location.offset, location.length);
            }
        }
        // Snapshot metadata probes may have sought backwards within the file.
        let end = self
            .journal
            .locations
            .last()
            .map_or(self.journal.position, |last| {
                last.offset + last.length as u64
            });
        (end, offsets)
    }

    pub async fn stream(
        self,
        provider: &str,
        images: Option<&Images>,
        sink: &EventSink,
    ) -> Result<(HistoryCoverage, bool)> {
        let replay = OmpReplay::new(provider, Some(&self.bridged_tools), true, false, images);
        self.journal
            .stream(provider, &self.path, replay, self.active_ids.as_ref(), sink)
            .await
    }
}

/// An imported handle can be a path even on a checkpoint hit. Only the
/// original header, not the process claiming to have opened it, proves its id.
pub(super) async fn omp_session_id(path: &Path) -> Result<String> {
    let mut reader = BufReader::new(fs::File::open(path).await?);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let Some(mut entry) = record(&line) else {
            continue;
        };
        if title_slot(&entry) {
            continue;
        }
        if valid_header(&entry)
            && let Value::String(id) = entry["id"].take()
        {
            return Ok(id);
        }
        break;
    }
    bail!("The original OMP session id is unavailable for resume")
}

/// Discovery keeps the same bounded preview windows as OMP's session picker.
/// A selected file is described from its actual branch when imported or reopened.
pub(super) async fn describe_listing(family: &str, path: &Path) -> Option<Value> {
    let (bytes, mtime) = preview_bytes(path).await.ok()?;
    listing_from_bytes(family, path, &bytes, mtime)
}

fn listing_from_bytes(family: &str, path: &Path, bytes: &[u8], mtime: SystemTime) -> Option<Value> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(PREVIEW_HEAD)]);
    let header = header(family, &head)?;
    let (mut head_title, mut first, mut head_model, mut head_thinking) = (None, None, None, None);
    for (index, line) in head.lines().enumerate() {
        let Some(entry) = record(line) else { continue };
        if family != "omp" {
            head_title = pi_title(&entry).or(head_title);
            head_model = entry_model(&entry).or(head_model);
            head_thinking = pi_thinking(&entry).or(head_thinking);
        }
        if first.is_none() && entry["type"] == "message" && entry["message"]["role"] == "user" {
            first = descriptor_text(&entry["message"]["content"]);
        }
        if first.is_some()
            && (family == "omp"
                || index + 1 >= 2000
                || (head_title.is_some() && head_model.is_some() && head_thinking.is_some()))
        {
            break;
        }
    }
    let (mut tail_title, mut last, mut tail_model, mut tail_thinking) = (None, None, None, None);
    let (mut activity, mut fallback) = (None, None);
    let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(PREVIEW_TAIL)..]);
    for entry in tail.lines().rev().filter_map(record) {
        if family != "omp" {
            if tail_title.is_none() {
                tail_title = pi_title(&entry);
            }
            if tail_model.is_none() {
                tail_model = entry_model(&entry);
            }
            if tail_thinking.is_none() {
                tail_thinking = pi_thinking(&entry);
            }
        }
        if activity.is_none() && (fallback.is_none() || entry["type"] == "message") {
            let timestamp = date_ms(&entry["timestamp"]);
            fallback = fallback.or(timestamp);
            if entry["type"] == "message" {
                activity = timestamp;
            }
        }
        if last.is_none() && entry["type"] == "message" && entry["message"]["role"] == "user" {
            last = descriptor_text(&entry["message"]["content"]);
        }
        if last.is_some()
            && activity.is_some()
            && (family == "omp"
                || (tail_title.is_some() && tail_model.is_some() && tail_thinking.is_some()))
        {
            break;
        }
    }
    let omp_title = (family == "omp")
        .then(|| nonempty(&header["title"]).or_else(|| omp_path_title(path)))
        .flatten()
        .map(str::to_owned);
    let model = tail_model.or(head_model);
    let thinking = tail_thinking.or(head_thinking).filter(Value::is_string);
    let mut config = json!({});
    if let Some(model) = &model {
        config["model"] = json!(model);
    }
    if let Some(thinking) = &thinking {
        config["thinkingOptionId"] = json!(thinking);
    }
    let mtime: DateTime<Utc> = mtime.into();
    Some(json!({
        "sessionId":header["id"], "sessionFile":path, "cwd":header["cwd"],
        "title":tail_title.or(head_title).or(omp_title).or_else(|| first.clone()),
        "firstUserMessage":first, "lastUserMessage":last,
        "lastActivityAt":iso(activity.or(fallback).unwrap_or(mtime.timestamp_millis())),
        "model":model, "thinkingOptionId":thinking, "importConfig":config,
        "header":header
    }))
}

fn resolve_path(value: &str, base: &Path, home: &Path) -> PathBuf {
    let path = if value == "~" {
        home.to_owned()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else if Path::new(value).is_absolute() {
        PathBuf::from(value)
    } else {
        base.join(value)
    };
    lexical_path(&path)
}

pub(crate) fn lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component),
        }
    }
    normalized
}

/// OMP resolves `--profile` before discovery and `--session-dir` overrides
/// `PI_CODING_AGENT_SESSION_DIR`. Read these from the configured launcher,
/// not from the daemon's own default profile.
#[derive(Default)]
struct StorageArgs<'a> {
    profile: Option<&'a str>,
    session_dir: Option<&'a str>,
}

impl<'a> StorageArgs<'a> {
    fn parse(command: &'a [String]) -> Self {
        let mut result = Self::default();
        let mut args = command.iter().skip(1).map(String::as_str);
        while let Some(arg) = args.next() {
            let (flag, value) = match arg.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (arg, None),
            };
            match flag {
                "--" => break,
                "--profile" => result.profile = value.or_else(|| args.next()),
                "--session-dir" => result.session_dir = value.or_else(|| args.next()),
                "--system-prompt" | "--append-system-prompt" | "--system-prompt-template"
                    if value.is_none() =>
                {
                    args.next();
                }
                _ => {}
            }
        }
        result
    }
}

fn profile(env: &BTreeMap<String, String>, explicit: Option<&str>) -> Result<Option<String>> {
    let value = explicit
        .or_else(|| {
            env.get("OMP_PROFILE")
                .or_else(|| env.get("PI_PROFILE"))
                .map(String::as_str)
        })
        .unwrap_or("")
        .trim();
    if value.is_empty() || value == "default" {
        return Ok(None);
    }
    let name = value.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (name.len() == 4
            && (name.starts_with("COM") || name.starts_with("LPT"))
            && name.as_bytes()[3].is_ascii_digit());
    if value.len() > 64
        || !value.as_bytes()[0].is_ascii_lowercase() && !value.as_bytes()[0].is_ascii_digit()
        || value.ends_with('.')
        || !value.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
        || reserved
    {
        bail!("Invalid OMP profile \"{value}\"");
    }
    Ok(Some(value.to_owned()))
}

pub(crate) fn config_root(env: &BTreeMap<String, String>, cwd: &Path, home: &Path) -> PathBuf {
    let home = env
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .unwrap_or(home);
    let config = env
        .get("PI_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(String::as_str)
        .unwrap_or(".omp");
    // Node path.join keeps an absolute-looking config suffix beneath home.
    lexical_path(&cwd.join(home).join(config.trim_start_matches('/')))
}

/// Only --session/--resume infer a profile from the journal. Carry it over to
/// native commands without a resume selector, such as `usage` and `--fork`.
pub(crate) fn session_profile_flag(
    file: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    home: &Path,
) -> Option<String> {
    session_profile(file, env, cwd, home).map(|name| format!("--profile={name}"))
}

fn session_profile(
    file: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    home: &Path,
) -> Option<String> {
    let root = config_root(env, cwd, home).join("profiles");
    let file = lexical_path(&cwd.join(file));
    let mut components = file.components();
    for part in root.components() {
        let next = components.next()?;
        if next != part
            && !(cfg!(windows)
                && next
                    .as_os_str()
                    .to_str()?
                    .eq_ignore_ascii_case(part.as_os_str().to_str()?))
        {
            return None;
        }
    }
    let name = components.next()?.as_os_str().to_str()?;
    components.next()?;
    profile(env, Some(name)).ok()?
}

pub(super) fn fork_profile_flag(
    command: &[String],
    file: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    home: &Path,
) -> Option<String> {
    if StorageArgs::parse(command).profile.is_some() {
        return None;
    }
    session_profile_flag(file, env, cwd, home)
}

async fn settings_dir(path: &Path) -> Option<String> {
    let value: Value = serde_json::from_slice(&fs::read(path).await.ok()?).ok()?;
    value["sessionDir"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn agent_dir(
    env: &BTreeMap<String, String>,
    profile: Option<&str>,
    base: &Path,
    home: &Path,
    omp: bool,
) -> PathBuf {
    if profile.is_none()
        && let Some(dir) = env
            .get("PI_CODING_AGENT_DIR")
            .filter(|s| !s.trim().is_empty())
    {
        return resolve_path(dir, base, home);
    }
    let config = if omp {
        env.get("PI_CONFIG_DIR")
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or(".omp")
    } else {
        ".pi"
    };
    // Node path.join keeps an absolute-looking config suffix beneath home.
    let mut root = home.join(config.trim_start_matches('/'));
    if let Some(profile) = profile {
        root = root.join("profiles").join(profile);
    }
    root.join("agent")
}

fn omp_data_dir(
    env: &BTreeMap<String, String>,
    cwd: &Path,
    home: &Path,
    agent: &Path,
    profile: Option<&str>,
) -> Option<PathBuf> {
    if !cfg!(any(target_os = "linux", target_os = "macos"))
        || (profile.is_none()
            && env.contains_key("PI_CODING_AGENT_DIR")
            && agent != config_root(env, cwd, home).join("agent"))
    {
        return None;
    }
    let data = env.get("XDG_DATA_HOME").filter(|s| !s.is_empty())?;
    let mut root = cwd.join(data).join("omp");
    if let Some(profile) = profile {
        root = root.join("profiles").join(profile);
    }
    Some(root)
}

pub(super) struct OmpCommandPaths {
    pub agent: PathBuf,
    pub data: Option<PathBuf>,
}

impl OmpCommandPaths {
    fn blobs(self) -> PathBuf {
        self.data
            .filter(|path| path.exists())
            .unwrap_or(self.agent)
            .join("blobs")
    }
}

pub(super) fn omp_command_paths(
    command: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
    home: &Path,
    session: Option<&str>,
) -> Result<OmpCommandPaths> {
    let profile = if let Some(name) = StorageArgs::parse(command).profile {
        profile(env, Some(name))?
    } else if let Some(name) = session.and_then(|file| session_profile(file, env, cwd, home)) {
        Some(name)
    } else {
        profile(env, None)?
    };
    let home = env
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .unwrap_or(home);
    let agent = agent_dir(env, profile.as_deref(), cwd, home, true);
    let data = omp_data_dir(env, cwd, home, &agent, profile.as_deref());
    Ok(OmpCommandPaths { agent, data })
}

/// OMP's blob store belongs to the launched profile, not the session
/// directory. An XDG root applies only after that profile has migrated.
pub(super) fn eval_images(
    spec: &ProviderSpec,
    context: &LaunchContext,
    config: &Value,
    session: Option<&str>,
) -> Option<Images> {
    if spec.family != "omp" {
        return None;
    }
    let env = super::launch::external_env(spec, context);
    let cwd = Path::new(config["cwd"].as_str()?);
    let paths = omp_command_paths(&spec.command, &env, cwd, &context.home, session).ok()?;
    Some(Images {
        blobs: paths.blobs(),
        cache: context.home.join("eval-images"),
    })
}

pub async fn sessions_dir(
    family: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
    options: &Value,
) -> Result<PathBuf> {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .chain(env.iter().map(|(k, v)| (k.clone(), v.clone())))
        .collect();
    if options["env"].is_object() {
        env.clear();
    }
    for source in [options.get("env"), options.pointer("/runtimeSettings/env")] {
        if let Some(source) = source.and_then(Value::as_object) {
            for (key, value) in source {
                if let Some(value) = value.as_str() {
                    env.insert(key.clone(), value.to_owned());
                }
            }
        }
    }
    let cwd = std::env::current_dir()?;
    let base = options["cwd"].as_str().map(Path::new).unwrap_or(&cwd);
    let home = options["homeDir"]
        .as_str()
        .or_else(|| {
            (family == "omp")
                .then(|| env.get(if cfg!(windows) { "USERPROFILE" } else { "HOME" }))
                .flatten()
                .map(String::as_str)
                .filter(|path| !path.is_empty())
        })
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .ok_or_else(|| anyhow!("Home directory is unavailable"))?;
    if let Some(dir) = options
        .get("sessionDir")
        .or_else(|| options.pointer("/providerOptions/sessionDir"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Ok(resolve_path(dir, base, &home));
    }
    let storage = if family == "omp" {
        StorageArgs::parse(command)
    } else {
        StorageArgs::default()
    };
    if let Some(dir) = storage.session_dir.filter(|dir| !dir.is_empty()) {
        // OMP resolves a relative CLI directory from the launch directory.
        return Ok(base.join(dir));
    }
    let profile = if family == "omp" {
        profile(&env, storage.profile)?
    } else {
        None
    };
    let agent = agent_dir(
        &env,
        profile.as_deref(),
        if family == "omp" { base } else { &cwd },
        &home,
        family == "omp",
    );
    if let Some(dir) = env
        .get("PI_CODING_AGENT_SESSION_DIR")
        .filter(|s| !s.trim().is_empty())
    {
        return Ok(resolve_path(dir, base, &home));
    }
    let (local, global) = tokio::join!(
        async {
            let cwd = options["cwd"].as_str()?;
            settings_dir(
                &Path::new(cwd)
                    .join(if family == "omp" { ".omp" } else { ".pi" })
                    .join("settings.json"),
            )
            .await
        },
        async { settings_dir(&agent.join("settings.json")).await },
    );
    if let Some(dir) = local.or(global) {
        return Ok(resolve_path(&dir, base, &home));
    }
    if family == "omp"
        && let Some(root) = omp_data_dir(&env, base, &home, &agent, profile.as_deref())
        && fs::try_exists(&root).await.unwrap_or(false)
    {
        return Ok(root.join("sessions"));
    }
    Ok(agent.join("sessions"))
}

// OMP reserves <session>/changes.jsonl for its file-change log. A user can
// still name an ordinary session changes.jsonl outside an artifacts folder.
pub(super) fn change_journal_owner(path: &Path) -> Option<PathBuf> {
    if path.file_name()? != "changes.jsonl" {
        return None;
    }
    Some(path.parent()?.with_added_extension("jsonl"))
}

async fn files(root: &Path, omp: bool) -> Vec<PathBuf> {
    let mut pending = vec![root.to_owned()];
    let mut out = Vec::new();
    while let Some(path) = pending.pop() {
        let Ok(mut dir) = fs::read_dir(&path).await else {
            continue;
        };
        while let Ok(Some(entry)) = dir.next_entry().await {
            let Ok(kind) = entry.file_type().await else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.file_name().to_string_lossy().ends_with(".jsonl") {
                let file = entry.path();
                if omp
                    && let Some(owner) = change_journal_owner(&file)
                    && fs::metadata(owner).await.is_ok_and(|m| m.is_file())
                {
                    continue;
                }
                out.push(file);
            }
        }
    }
    out
}

fn preview(value: &Value) -> Value {
    // Match JavaScript slicing even if the last unit splits a surrogate pair.
    let mut words = value.as_str().unwrap_or_default().split_whitespace();
    let Some(first) = words.next() else {
        return Value::Null;
    };
    let mut units = [0; 160];
    let rest = words.flat_map(|word| std::iter::once(b' ' as u16).chain(word.encode_utf16()));
    let mut count = 0;
    for (unit, slot) in first.encode_utf16().chain(rest).zip(&mut units) {
        *slot = unit;
        count += 1;
    }
    Value::String(String::from_utf16_lossy(&units[..count]))
}

pub async fn discover(
    family: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
    options: &Value,
) -> Result<Vec<Value>> {
    let limit = options["limit"].as_u64().unwrap_or(20) as usize;
    if limit == 0 || options["scanLimit"].as_u64() == Some(0) {
        return Ok(Vec::new());
    }
    let root = sessions_dir(family, command, env, options).await?;
    let mut ranked = Vec::new();
    for file in files(&root, family == "omp").await {
        if let Ok(meta) = fs::metadata(&file).await
            && let Ok(mtime) = meta.modified()
        {
            // File order breaks mtime ties, including at the scan boundary.
            ranked.push((std::cmp::Reverse(mtime), file));
        }
    }
    let scan = options["scanLimit"]
        .as_u64()
        .map(|n| n as usize)
        .unwrap_or_else(|| limit.saturating_mul(40).max(400))
        .min(500);
    let cwd = options["cwd"].as_str().filter(|s| !s.is_empty());
    let canonical_cwd = if let Some(cwd) = cwd {
        fs::canonicalize(cwd).await.ok()
    } else {
        None
    };
    if (options.get("scanLimit").is_some() || cwd.is_none()) && scan < ranked.len() {
        ranked.select_nth_unstable(scan);
        ranked.truncate(scan);
    }
    ranked.sort_unstable();
    let mut out = Vec::new();
    let mut cwd_matches = HashMap::new();
    for (_, file) in ranked {
        let Some(desc) = describe_listing(family, &file).await else {
            continue;
        };
        if let Some(cwd) = cwd {
            let candidate = desc["cwd"].as_str().unwrap_or("");
            let same = if let Some(&same) = cwd_matches.get(candidate) {
                same
            } else {
                let same = equivalent_paths(candidate, cwd)
                    || canonical_cwd
                        .as_ref()
                        .is_some_and(|p| equivalent_paths(candidate, &p.to_string_lossy()))
                    || fs::canonicalize(candidate).await.is_ok_and(|path| {
                        canonical_cwd.as_ref() == Some(&path)
                            || equivalent_paths(&path.to_string_lossy(), cwd)
                    });
                cwd_matches.insert(candidate.to_owned(), same);
                same
            };
            if !same {
                continue;
            }
        }
        out.push(json!({"providerHandleId":file,"cwd":desc["cwd"],"title":desc["title"],"firstPromptPreview":preview(&desc["firstUserMessage"]),"lastPromptPreview":preview(if desc["lastUserMessage"].is_null() { &desc["firstUserMessage"] } else { &desc["lastUserMessage"] }),"lastActivityAt":desc["lastActivityAt"]}));
        if out.len() >= limit {
            break;
        }
    }
    out.sort_by(|a, b| {
        b["lastActivityAt"]
            .as_str()
            .cmp(&a["lastActivityAt"].as_str())
    });
    Ok(out)
}

pub async fn resolve_session_file(
    family: &str,
    handle: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
    options: &Value,
) -> Result<Option<PathBuf>> {
    let handle = if family == "omp" {
        handle.trim()
    } else {
        handle
    };
    if handle.is_empty() {
        return Ok(None);
    }
    if fs::metadata(handle).await.is_ok_and(|m| m.is_file()) {
        return Ok(Some(PathBuf::from(handle)));
    }
    if family != "omp" {
        return Ok(None);
    }
    let root = sessions_dir(family, command, env, options).await?;
    let mut files = files(&root, true).await;
    files.sort_unstable();
    let suffix = format!("_{handle}.jsonl");
    files.sort_by_key(|p| {
        !p.file_name()
            .is_some_and(|s| s.to_string_lossy().ends_with(&suffix))
    });
    let mut head = Vec::new();
    for path in files {
        head.clear();
        if let Ok(file) = fs::File::open(&path).await
            && file.take(64 * 1024).read_to_end(&mut head).await.is_ok()
            && header(family, &String::from_utf8_lossy(&head)).is_some_and(|h| h["id"] == handle)
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

pub fn import_persistence(
    provider: &str,
    handle: &str,
    path: &Path,
    cwd: &str,
    stored_config: &Value,
) -> Value {
    let mut metadata = stored_config.as_object().cloned().unwrap_or_default();
    metadata.insert("provider".into(), json!(provider));
    metadata.insert("cwd".into(), json!(cwd));
    json!({"provider":provider,"sessionId":handle,"nativeHandle":path,"metadata":metadata})
}

/// OMP's last captured leaf selects the branch; Pi supplies no captured leaves.
fn active_chain<'a>(
    len: usize,
    entry: impl Fn(usize) -> (&'a str, Option<&'a str>, Option<Option<&'a str>>),
    active_entry_id: Option<&str>,
    mut complete: bool,
) -> (Vec<usize>, bool) {
    let by_id: HashMap<_, _> = (0..len).map(|i| (entry(i).0, i)).collect();
    complete &= by_id.len() == len;
    let mut current = if let Some(id) = active_entry_id.filter(|id| !id.is_empty()) {
        let Some(&index) = by_id.get(id) else {
            return (Vec::new(), false);
        };
        Some(index)
    } else {
        len.checked_sub(1).and_then(|last| match entry(last).2 {
            None => Some(last),
            Some(None) => None,
            Some(Some(leaf)) => by_id.get(leaf).copied().or_else(|| {
                // A rewrite can remove the leaf captured by a late append.
                (0..last).rev().find_map(|i| {
                    let (id, _, captured_leaf) = entry(i);
                    (captured_leaf.unwrap_or(Some(id)) == Some(id)).then(|| by_id[id])
                })
            }),
        })
    };
    let mut seen = HashSet::new();
    let mut chain = Vec::new();
    while let Some(index) = current {
        let (id, parent, _) = entry(index);
        if id.is_empty() || !seen.insert(id) {
            complete = false;
            break;
        }
        chain.push(index);
        current = match parent.filter(|id| !id.is_empty()) {
            Some(parent) => {
                let next = by_id.get(parent).copied();
                complete &= next.is_some();
                next
            }
            None => None,
        };
    }
    chain.reverse();
    (chain, complete)
}

/// Derive the picker windows and the active branch from the same open file.
fn read_pi(path: &Path, active_entry_id: Option<&str>) -> Result<(Value, Vec<Value>, bool)> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata().ok();
    let mut content = Vec::new();
    if let Some(meta) = &metadata {
        content.try_reserve_exact(usize::try_from(meta.len())?)?;
    }
    file.read_to_end(&mut content)?;
    let descriptor = metadata
        .and_then(|meta| {
            let bytes = content.get(..meta.len() as usize)?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            listing_from_bytes("pi", path, bytes, modified)
        })
        .unwrap_or(Value::Null);
    let text = String::from_utf8_lossy(&content);
    let mut complete = matches!(text, std::borrow::Cow::Borrowed(_));
    let mut entries = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        match record(line) {
            Some(entry) if entry["id"].is_string() => entries.push(entry),
            Some(_) => complete = false,
            None => complete = false,
        }
    }
    let (chain, complete) = active_chain(
        entries.len(),
        |i| {
            (
                entries[i]["id"].as_str().unwrap_or(""),
                entries[i]["parentId"].as_str(),
                None,
            )
        },
        active_entry_id,
        complete,
    );
    // active_chain stops at repeated IDs, so every selected entry moves only once.
    let selected = chain.into_iter().map(|i| entries[i].take()).collect();
    Ok((descriptor, selected, complete))
}

fn fallback_message(role: &str, value: &Value) -> Value {
    let text = if let Some(text) = value["content"].as_str() {
        text.to_owned()
    } else if let Some(parts) = value["content"].as_array() {
        let text = parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            "Unsupported history record".into()
        } else {
            text
        }
    } else {
        value["text"]
            .as_str()
            .unwrap_or("Unsupported history record")
            .to_owned()
    };
    json!({"role":"custom","content":format!("[{role}] {text}")})
}

fn entry_message<'a>(family: &str, entry: &'a Value) -> Option<Cow<'a, Value>> {
    if entry["type"] == "model_usage" {
        return None;
    }
    if family == "omp" && entry["type"] == "branch_summary" {
        let summary = nonempty(&entry["summary"])?;
        return Some(Cow::Owned(json!({
            "role":"custom","customType":"branch-summary","id":entry["id"],
            "display":true,"content":summary
        })));
    }
    if let Some(role) = entry["message"]["role"].as_str() {
        let message = &entry["message"];
        if matches!(
            role,
            "user" | "assistant" | "toolResult" | "custom" | "bashExecution"
        ) {
            return Some(Cow::Borrowed(message));
        }
        if family == "pi"
            || matches!(
                role,
                "system"
                    | "pythonExecution"
                    | "hookMessage"
                    | "branchSummary"
                    | "compactionSummary"
                    | "fileMention"
            )
        {
            return None;
        }
        if role == "developer"
            && let Some(content) = message["content"].as_array().filter(|c| c.len() == 1)
            && content[0]["type"] == "text"
            && let Some(text) = content[0]["text"].as_str()
        {
            let text = text.trim();
            if text.ends_with("</system-reminder>")
                && text.strip_prefix("<system-reminder").is_some_and(|s| {
                    s.starts_with('>') || s.chars().next().is_some_and(char::is_whitespace)
                })
            {
                return None;
            }
        }
        return Some(Cow::Owned(fallback_message(role, message)));
    }
    if entry["type"] == "custom_message" {
        if !entry["content"].is_string() && !entry["content"].is_array() {
            return None;
        }
        let mut message = json!({"role":"custom","content":entry["content"]});
        for key in ["id", "customType", "display", "details", "attribution"] {
            if let Some(value) = entry.get(key) {
                message[key] = value.clone();
            }
        }
        return Some(Cow::Owned(message));
    }
    let kind = entry["type"].as_str()?;
    // Records of session state that say nothing the conversation shows: a kind missing here
    // is shown as unsupported, so a record OMP adds later is noticed.
    if family == "pi"
        || matches!(
            kind,
            "session"
                | "session_init"
                | "system"
                | "title"
                | "title_change"
                | "custom"
                | "system_prompt"
                | "model_change"
                | "model_preset"
                | "thinking_level_change"
                | "service_tier_change"
                | "sampling_change"
                | "mode_change"
                | "credential_pin"
                | "label"
                | "ttsr_injection"
                | "tool_execution"
        )
        || kind.starts_with("tool_execution_")
    {
        return None;
    }
    Some(Cow::Owned(fallback_message(kind, entry)))
}

/// Parse only links on the first pass. serde skips message payloads instead of
/// constructing a Value for every record, including those on abandoned branches.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JournalRecord<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<&'a RawValue>,
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    #[serde(borrow)]
    parent_id: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present_raw")]
    active_leaf_id: Option<&'a RawValue>,
    #[serde(borrow)]
    message: Option<JournalMessage<'a>>,
    #[serde(borrow)]
    custom_type: Option<&'a RawValue>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

pub(super) struct ResultKey {
    call_id: String,
    job: bool,
}

impl ResultKey {
    pub(super) fn index(
        &self,
        offsets: &mut HashMap<String, (u64, usize)>,
        offset: u64,
        length: usize,
    ) {
        // A fast background job can finish before its queued handoff is
        // written. Only the settled job owns the final output in that case.
        if self.job || !offsets.contains_key(&self.call_id) {
            offsets.insert(self.call_id.clone(), (offset, length));
        }
    }
}

impl JournalRecord<'_> {
    pub(super) fn result_key(&self) -> Option<ResultKey> {
        match raw_string(self.kind?)?.as_ref() {
            "message" => {
                let message = self.message.as_ref()?;
                if raw_string(message.role?)? != "toolResult" {
                    return None;
                }
                Some(ResultKey {
                    call_id: raw_string(message.tool_call_id?)?.into_owned(),
                    job: false,
                })
            }
            "custom" if raw_string(self.custom_type?)? == "job_result" => {
                #[derive(Deserialize)]
                struct Job {
                    #[serde(rename = "toolCallId")]
                    call_id: String,
                }
                let job: Job = serde_json::from_str(self.data?.get()).ok()?;
                Some(ResultKey {
                    call_id: job.call_id,
                    job: true,
                })
            }
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct JournalMessage<'a> {
    #[serde(borrow)]
    role: Option<&'a RawValue>,
    #[serde(rename = "toolCallId", borrow)]
    tool_call_id: Option<&'a RawValue>,
    #[serde(borrow)]
    provider: Option<&'a RawValue>,
    #[serde(borrow)]
    model: Option<&'a RawValue>,
}

fn present_raw<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

fn raw_string(value: &RawValue) -> Option<Cow<'_, str>> {
    let raw = value.get();
    let unquoted = raw.strip_prefix('"')?.strip_suffix('"')?;
    if unquoted.contains('\\') {
        serde_json::from_str::<String>(raw).ok().map(Cow::Owned)
    } else {
        Some(Cow::Borrowed(unquoted))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    UserMessage,
    ModelCandidate,
    Message,
    Setting,
    Preset,
    Other,
}

struct EntryLocation {
    id: String,
    result: Option<ResultKey>,
    parent: Option<String>,
    // Absent selects the entry itself; null selects no leaf.
    captured_leaf: Option<Option<String>>,
    offset: u64,
    length: usize,
    kind: EntryKind,
}

struct OmpJournal {
    reader: BufReader<fs::File>,
    bytes: Vec<u8>,
    position: u64,
    header: Option<Value>,
    modified: SystemTime,
    locations: Vec<EntryLocation>,
    chain: Vec<usize>,
    complete: bool,
}

fn missing_file(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

impl OmpJournal {
    async fn open(path: &Path, active_entry_id: Option<&str>) -> Result<Self> {
        let file = fs::File::open(path).await?;
        let stat = file.metadata().await?;
        Self::index(file, stat, active_entry_id).await
    }

    async fn index(
        file: fs::File,
        stat: std::fs::Metadata,
        active_entry_id: Option<&str>,
    ) -> Result<Self> {
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        // Match the native loader's snapshot boundary; an appending writer does
        // not move the selected leaf while we index the original journal.
        let mut limited = (&mut reader).take(stat.len());
        let mut locations = Vec::new();
        let mut bytes = Vec::new();
        let mut offset = 0;
        let mut complete = true;
        let mut header = None;
        let mut slot = None;
        loop {
            bytes.clear();
            let length = limited.read_until(b'\n', &mut bytes).await?;
            if length == 0 {
                break;
            }
            let start = offset;
            offset += length as u64;
            let line = String::from_utf8_lossy(&bytes);
            complete &= matches!(line, Cow::Borrowed(_));
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<JournalRecord>(text) else {
                complete = false;
                continue;
            };
            if !text.starts_with('{') {
                complete = false;
                continue;
            }
            let kind = entry.kind.and_then(raw_string);
            if header.is_none() {
                let Some(value) = record(text) else {
                    complete = false;
                    continue;
                };
                if start == 0 && bytes.ends_with(b"\n") && title_slot(&value) {
                    slot = Some(value);
                    continue;
                }
                header = omp_header(value, slot.take());
                if header.is_none() {
                    // Native resume refuses a journal whose first logical
                    // record is not the session header.
                    break;
                }
                continue;
            }
            let Some(id) = entry.id.and_then(raw_string).filter(|id| !id.is_empty()) else {
                complete = false;
                continue;
            };
            if matches!(kind.as_deref(), None | Some("session")) {
                complete = false;
                continue;
            }
            let parent = entry.parent_id.and_then(raw_string);
            let captured_leaf = entry.active_leaf_id.and_then(|leaf| {
                if leaf.get() == "null" {
                    Some(None)
                } else {
                    raw_string(leaf).map(|id| Some(id.into_owned()))
                }
            });
            complete &= entry.parent_id.is_none() || parent.is_some();
            complete &= entry.active_leaf_id.is_none() || captured_leaf.is_some();
            let result = entry.result_key();
            let message = entry.message;
            let role = message.as_ref().and_then(|m| m.role).and_then(raw_string);
            locations.push(EntryLocation {
                id: id.into_owned(),
                result,
                parent: parent.map(Cow::into_owned),
                captured_leaf,
                offset: start,
                length,
                kind: match kind.as_deref() {
                    Some("message") if role.as_deref() == Some("user") => EntryKind::UserMessage,
                    Some("message")
                        if role.as_deref() == Some("assistant")
                            && message
                                .is_some_and(|m| m.provider.is_some() && m.model.is_some()) =>
                    {
                        EntryKind::ModelCandidate
                    }
                    Some("message") => EntryKind::Message,
                    Some("model_change" | "thinking_level_change") => EntryKind::Setting,
                    Some("model_preset") => EntryKind::Preset,
                    _ => EntryKind::Other,
                },
            });
        }
        let (chain, complete) = active_chain(
            locations.len(),
            |i| {
                let location = &locations[i];
                (
                    location.id.as_str(),
                    location.parent.as_deref(),
                    location.captured_leaf.as_ref().map(|leaf| leaf.as_deref()),
                )
            },
            active_entry_id,
            complete && header.is_some() && offset == stat.len(),
        );
        Ok(Self {
            reader,
            bytes,
            position: offset,
            header,
            modified: stat.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            locations,
            chain,
            complete,
        })
    }

    async fn entry(&mut self, i: usize) -> Result<Value> {
        let location = &self.locations[self.chain[i]];
        if self.position != location.offset {
            self.reader
                .seek(std::io::SeekFrom::Start(location.offset))
                .await?;
        }
        self.bytes.resize(location.length, 0);
        self.reader.read_exact(&mut self.bytes).await?;
        self.position = location.offset + location.length as u64;
        record(&String::from_utf8_lossy(&self.bytes))
            .filter(|entry| entry["id"].as_str() == Some(location.id.as_str()))
            .ok_or_else(|| anyhow!("OMP history entry changed during replay"))
    }

    fn has_metadata(&self, i: usize) -> bool {
        self.locations[self.chain[i]].kind != EntryKind::Other || i + 1 == self.chain.len()
    }

    fn descriptor(&self, path: &Path, branch: BranchMetadata) -> Option<Value> {
        let header = self.header.as_ref()?;
        let title = nonempty(&header["title"])
            .or_else(|| omp_path_title(path))
            .or(branch.first.as_deref());
        let model = branch.role_model.or(branch.default_model);
        let thinking = if branch.thinking_from_fallback {
            branch.pre_fallback_thinking.or(branch.thinking)
        } else {
            branch.thinking
        };
        let mut config = json!({});
        if let Some(model) = &model {
            config["model"] = json!(model);
        }
        if let Some(thinking) = &thinking {
            config["thinkingOptionId"] = json!(thinking);
        }
        let activity = branch
            .activity
            .or(branch.last_timestamp)
            .or_else(|| date_ms(&header["timestamp"]))
            .unwrap_or_else(|| DateTime::<Utc>::from(self.modified).timestamp_millis());
        let leaf = self.chain.last().map(|&i| self.locations[i].id.as_str());
        Some(json!({
            "sessionId":header["id"],"sessionFile":path,"cwd":header["cwd"],
            "title":title,"firstUserMessage":branch.first,"lastUserMessage":branch.last,
            "lastActivityAt":iso(activity),"activeBranchEntryId":leaf,
            "model":model,"thinkingOptionId":thinking,"modelPreset":branch.preset,"importConfig":config,"header":header
        }))
    }
}

/// Numeric usage only. Never treat an arbitrary path supplied by a tool as a
/// journal: only accept descendants in this native session's worker directory.
pub(crate) async fn omp_worker_usage(
    parent: &Path,
    worker: &Path,
    remaining: &mut u64,
) -> Result<Value> {
    ensure!(
        parent.is_absolute()
            && parent.extension().is_some_and(|s| s == "jsonl")
            && worker.starts_with(parent.with_extension(""))
            && !worker.components().any(|c| c == Component::ParentDir)
            && worker.extension().is_some_and(|s| s == "jsonl"),
        "Missing OMP journal locator"
    );
    let root = fs::canonicalize(parent).await?.with_extension("");
    let path = fs::canonicalize(worker).await?;
    ensure!(path.starts_with(&root), "Worker outside session");
    let meta = fs::metadata(&path).await?;
    ensure!(meta.is_file(), "Not a worker journal");
    let file = fs::File::open(path).await?;
    let stat = file.metadata().await?;
    ensure!(
        stat.is_file() && stat.len() <= (*remaining).min(4 * 1024 * 1024),
        "Worker journal too large"
    );
    *remaining -= stat.len();
    let mut journal = OmpJournal::index(file, stat, None).await?;
    ensure!(
        journal.complete && journal.chain.len() <= 4096,
        "Incomplete worker journal"
    );
    let header = journal
        .header
        .take()
        .context("Missing worker journal header")?;
    ensure!(
        header["parentSession"].is_null(),
        "Inherited worker history"
    );
    let started = date_ms(&header["timestamp"]);
    let mut ended = None;
    let mut models = BTreeMap::<String, u64>::new();
    let mut cost = Some(0.);
    let mut partial = false;
    for i in 0..journal.chain.len() {
        let entry = journal.entry(i).await?;
        let call = if entry["type"] == "message" && entry["message"]["role"] == "assistant" {
            ended = date_ms(&entry["timestamp"]);
            &entry["message"]
        } else if entry["type"] == "model_usage" {
            &entry
        } else {
            continue;
        };
        let Some(tokens) = call["usage"]["totalTokens"]
            .as_u64()
            .filter(|_| call["usage"]["tokensMissing"] != true)
        else {
            partial = true;
            continue;
        };
        if tokens == 0 {
            continue;
        }
        let Some(model) = model_id(
            &call["provider"],
            call.get("upstreamModel")
                .filter(|s| s.is_string())
                .unwrap_or(&call["model"]),
        )
        .filter(|model| model.len() <= 256) else {
            partial = true;
            continue;
        };
        cost = cost
            .zip(call["usage"]["cost"]["total"].as_f64())
            .filter(|(_, amount)| *amount >= 0.)
            .map(|(total, amount)| total + amount);
        let sum = models.entry(model).or_default();
        *sum = sum.saturating_add(tokens);
    }
    let elapsed = started
        .zip(ended)
        .and_then(|(a, b)| b.checked_sub(a))
        .filter(|ms| *ms > 0);
    Ok(
        json!({"id":header["id"], "models":models, "durationMs":elapsed, "partial":partial, "usd":cost}),
    )
}

/// Absence inherits the startup preset; an explicit null leaves the preset.
pub(crate) async fn recorded_model_preset(
    file: fs::File,
    session_id: &str,
) -> Result<Option<Value>> {
    let stat = file.metadata().await?;
    let mut journal = OmpJournal::index(file, stat, None).await?;
    ensure!(
        journal.complete
            && journal
                .header
                .as_ref()
                .is_some_and(|header| header["id"] == session_id),
        "Cannot resolve OMP preset for an incomplete or different session"
    );
    for i in (0..journal.chain.len()).rev() {
        if journal.locations[journal.chain[i]].kind != EntryKind::Preset {
            continue;
        }
        let mut value = journal.entry(i).await?;
        match value.get("preset") {
            Some(Value::Null) => return Ok(Some(json!({"preset":null}))),
            Some(Value::String(_)) => {
                value.as_object_mut().unwrap().retain(|key, _| {
                    matches!(key.as_str(), "preset" | "roles" | "defaultThinkingLevel")
                });
                return Ok(Some(value));
            }
            _ => continue,
        }
    }
    Ok(None)
}

/// Resolve a live prompt locator only against the verified active branch. A
/// prompt on an abandoned branch or a colliding locator cannot be rewound.
pub(super) async fn omp_rewind_entry(path: &Path, locator: &str) -> Result<String> {
    let mut journal = OmpJournal::open(path, None).await?;
    if !journal.complete {
        bail!("Cannot resolve OMP rewind in an incomplete session file");
    }
    let mut matched = None;
    for i in 0..journal.chain.len() {
        if journal.locations[journal.chain[i]].kind != EntryKind::UserMessage {
            continue;
        }
        let entry = journal.entry(i).await?;
        if super::events::omp_user_locator(&entry["message"]).as_deref() == Some(locator)
            && matched.replace(journal.chain[i]).is_some()
        {
            bail!("The OMP rewind prompt is ambiguous on the active branch");
        }
    }
    matched
        .map(|i| std::mem::take(&mut journal.locations[i].id))
        .ok_or_else(|| anyhow!("The OMP rewind prompt was not found on the active branch"))
}

#[derive(Default)]
struct BranchMetadata {
    first: Option<String>,
    last: Option<String>,
    activity: Option<i64>,
    last_timestamp: Option<i64>,
    default_model: Option<String>,
    role_model: Option<String>,
    preset: Option<String>,
    explicit_default: bool,
    thinking: Option<String>,
    pre_fallback_thinking: Option<String>,
    thinking_from_fallback: bool,
    previous_fallback: bool,
}

fn omp_model_change(entry: &Value) -> Option<String> {
    nonempty(&entry["model"])
        .map(str::to_owned)
        .or_else(|| entry_model(entry))
}

impl BranchMetadata {
    fn observe(&mut self, entry: &Value) {
        let timestamp = date_ms(&entry["timestamp"]);
        self.last_timestamp = timestamp.or(self.last_timestamp);
        let fallback = entry["type"] == "model_change" && entry["resolvedModelIsFallback"] == true;
        match entry["type"].as_str() {
            Some("model_preset") => match entry.get("preset") {
                Some(Value::Null) => self.preset = None,
                Some(Value::String(name)) => {
                    self.preset =
                        psess_protocol::providers::valid_omp_effort(name).then(|| name.clone());
                }
                _ => {}
            },
            Some("model_change") => {
                if fallback {
                    if self.pre_fallback_thinking.is_none() {
                        self.pre_fallback_thinking = self.thinking.clone();
                    }
                } else {
                    self.pre_fallback_thinking = None;
                }
                // A fallback hop is not the model OMP restores. Ordinary role
                // selections (including a temporary/prewalk pick) are.
                let role = entry["role"].as_str().unwrap_or("default");
                if role == "default" {
                    if let Some(model) = omp_model_change(entry) {
                        self.default_model = Some(model);
                        self.explicit_default = true;
                    }
                    self.role_model = None;
                } else if role == "fallback" {
                    self.role_model = None;
                } else {
                    self.role_model = omp_model_change(entry);
                }
            }
            Some("thinking_level_change") => {
                self.thinking = Some(
                    nonempty(&entry["configured"])
                        .or_else(|| nonempty(&entry["thinkingLevel"]))
                        // A recorded reset is different from no selector on this branch.
                        .unwrap_or("off")
                        .to_owned(),
                );
                self.thinking_from_fallback = self.previous_fallback;
            }
            Some("message") => {
                self.activity = timestamp.or(self.activity);
                let message = &entry["message"];
                if message["role"] == "user" {
                    if let Some(text) = descriptor_text(&message["content"]) {
                        if self.first.is_none() {
                            self.first = Some(text.clone());
                        }
                        self.last = Some(text);
                    }
                } else if message["role"] == "assistant"
                    && !self.explicit_default
                    && message["model"] != "<synthetic>"
                    && let Some(model) = entry_model(entry)
                {
                    self.default_model = Some(model);
                }
            }
            _ => {}
        }
        self.previous_fallback = fallback;
    }
}

struct OmpReplay {
    mapper: Mapper,
    children: TranscriptCollector,
    early_tasks: HashMap<String, HashMap<String, TaskOutcome>>,
    finished: HashMap<String, String>,
    todo_phases: Value,
    append_todo: bool,
}

impl OmpReplay {
    fn new(
        provider: &str,
        bridged_tools: Option<&Value>,
        append_todo: bool,
        child: bool,
        images: Option<&Images>,
    ) -> Self {
        let mut mapper = Mapper::new("omp", provider);
        mapper.eval_images = images.cloned();
        if child {
            mapper = mapper.native_ids();
        }
        if let Some(tools) = bridged_tools {
            mapper.set_bridged_tools(tools);
        }
        Self {
            mapper,
            children: TranscriptCollector::default(),
            early_tasks: HashMap::new(),
            finished: HashMap::new(),
            todo_phases: Value::Null,
            append_todo,
        }
    }

    fn entry(&mut self, provider: &str, path: &Path, mut entry: Value) -> Vec<Value> {
        if entry["type"] == "custom" && entry["customType"] == "job_result" {
            let frame = &entry["data"];
            let details = &frame["result"]["details"];
            if frame["toolName"] == "task"
                && details["async"]["type"] == "task"
                && matches!(
                    details["async"]["state"].as_str(),
                    Some("completed" | "failed" | "cancelled")
                )
                && let Some(owner) = frame["toolCallId"].as_str()
            {
                // OMP can journal a fast job at tool_execution_end, before the
                // queued toolResult. Retain only child facts until it arrives.
                if self.mapper.omp_task_calls().any(|id| id == owner) {
                    let outcomes = omp_task_rows(details)
                        .filter_map(|(row, _, label)| {
                            let id = row["id"].as_str()?;
                            Some((
                                id.to_owned(),
                                TaskOutcome {
                                    index: row["index"].as_u64(),
                                    status: omp_task_status(row, false),
                                    description: label.map(str::to_owned),
                                },
                            ))
                        })
                        .collect();
                    self.early_tasks.insert(owner.to_owned(), outcomes);
                    return Vec::new();
                }
                self.children.job_result(owner, details);
            }
        } else if entry["message"]["role"] == "toolResult"
            && entry["message"]["toolName"] == "task"
            && let Some(owner) = entry["message"]["toolCallId"].as_str()
            && let Some(mut outcomes) = self.early_tasks.remove(owner)
            && let Some(rows) = entry
                .pointer_mut("/message/details/progress")
                .and_then(Value::as_array_mut)
        {
            for row in rows {
                if let Some(outcome) = row["id"].as_str().and_then(|id| outcomes.remove(id))
                    && outcome
                        .index
                        .zip(row["index"].as_u64())
                        .is_none_or(|(a, b)| a == b)
                {
                    if omp_task_status(row, false) == "running" {
                        row["status"] = json!(outcome.status);
                    }
                    if let Some(description) = outcome.description {
                        row["description"] = Value::String(description);
                    }
                }
            }
        }
        let (events, message) = replay_entry(&mut self.mapper, "omp", provider, &entry);
        if let Some(message) = message {
            self.children.observe(&message, path);
        }
        if entry["message"]["role"] == "toolResult"
            && let Some(timestamp) = replay_timestamp(&entry["timestamp"])
            && let Some(id) = entry["message"].get_mut("toolCallId")
            && let Value::String(id) = id.take()
        {
            // A later result without a valid timestamp does not erase an earlier one.
            self.finished.insert(id, timestamp);
        }
        if self.append_todo
            && let Some(phases) = committed_todo_phases(&mut entry)
        {
            self.todo_phases = phases.take();
        }
        events
    }

    fn finish(self, provider: &str) -> impl Iterator<Item = Value> {
        let OmpReplay {
            children,
            finished,
            todo_phases,
            ..
        } = self;
        children
            .out
            .into_iter()
            .map(move |transcript| {
                let timestamp = finished.get(&transcript.tool_call).cloned();
                let title = subagent_title(&transcript.title, None);
                transcript.upsert(provider, transcript.status, &title, timestamp)
            })
            .chain(
                todo_snapshot(&todo_phases)
                    .map(|todo| json!({"type":"timeline","provider":provider,"item":todo})),
            )
    }
}

impl OmpJournal {
    /// Hold one native entry and its mapped envelopes at a time. A child
    /// observed running on disk may no longer belong to the resumed process.
    async fn stream(
        mut self,
        provider: &str,
        path: &Path,
        mut replay: OmpReplay,
        active_ids: Option<&HashSet<String>>,
        sink: &EventSink,
    ) -> Result<(HistoryCoverage, bool)> {
        let mut childless = true;
        let mut reconcile = |mut envelope: Value| {
            if envelope["type"] == "provider_subagent" {
                childless = false;
                let event = &mut envelope["event"];
                if let Some(active) = active_ids
                    && event["type"] == "upsert"
                    && event["status"] == "running"
                    && event["id"].as_str().is_some_and(|id| !active.contains(id))
                {
                    event["status"] = json!("canceled");
                    event["runUnobserved"] = json!(true);
                }
            }
            envelope
        };
        for i in 0..self.chain.len() {
            for event in replay.entry(provider, path, self.entry(i).await?) {
                sink.emit(reconcile(event)).await?;
            }
        }
        for event in replay.finish(provider) {
            sink.emit(reconcile(event)).await?;
        }
        Ok((
            if self.complete {
                HistoryCoverage::Complete
            } else {
                HistoryCoverage::Unverified
            },
            childless,
        ))
    }
}

pub(super) async fn stream_omp(
    provider: &str,
    path: &Path,
    active_entry_id: Option<&str>,
    metadata: &Value,
    images: Option<&Images>,
    append_todo: bool,
    sink: EventSink,
) -> Result<(HistoryCoverage, bool)> {
    let journal = match OmpJournal::open(path, active_entry_id).await {
        Ok(journal) => journal,
        Err(error) if missing_file(&error) => return Ok((HistoryCoverage::Unverified, true)),
        Err(error) => return Err(error),
    };
    let replay = OmpReplay::new(
        provider,
        metadata.get("bridgedTools"),
        append_todo,
        false,
        images,
    );
    journal.stream(provider, path, replay, None, &sink).await
}

pub async fn load_with_metadata(
    family: &str,
    provider: &str,
    path: &Path,
    active_entry_id: Option<&str>,
    metadata: &Value,
    images: Option<&Images>,
) -> Result<History> {
    load_inner(
        family,
        provider,
        path,
        active_entry_id,
        true,
        metadata.get("bridgedTools"),
        images,
    )
    .await
}

pub async fn load_live(
    family: &str,
    provider: &str,
    path: &Path,
    active_entry_id: Option<&str>,
    metadata: &Value,
    images: Option<&Images>,
) -> Result<History> {
    load_inner(
        family,
        provider,
        path,
        active_entry_id,
        false,
        metadata.get("bridgedTools"),
        images,
    )
    .await
}

/// Pi appends every entry to an existing session file synchronously and resumes
/// it with the file's last entry as the leaf. A complete file ending at the live
/// runtime's leaf is therefore an authoritative replay of the live conversation,
/// including after a tree rewind. Stale, newer, torn or missing files are not.
pub async fn verified_pi_live(
    provider: &str,
    path: &Path,
    live_leaf: &Value,
) -> Result<Option<History>> {
    if !live_leaf.is_string() {
        return Ok(None);
    }
    let history = load_live("pi", provider, path, None, &Value::Null, None).await?;
    Ok(
        (history.complete && history.descriptor["activeBranchEntryId"] == *live_leaf)
            .then_some(history),
    )
}

/// Reads only `path`. The children it spawned are announced by descriptor with a
/// `source` locator; a child transcript is read only when that child is opened.
async fn load_inner(
    family: &str,
    provider: &str,
    path: &Path,
    active_entry_id: Option<&str>,
    append_todo: bool,
    bridged_tools: Option<&Value>,
    images: Option<&Images>,
) -> Result<History> {
    if family == "omp" {
        let mut journal = match OmpJournal::open(path, active_entry_id).await {
            Ok(journal) => journal,
            Err(error) if missing_file(&error) => return Ok(History::default()),
            Err(error) => return Err(error),
        };
        let mut history = History::default();
        let mut metadata = BranchMetadata::default();
        let mut replay = OmpReplay::new(provider, bridged_tools, append_todo, false, images);
        for i in 0..journal.chain.len() {
            let entry = journal.entry(i).await?;
            if journal.has_metadata(i) {
                metadata.observe(&entry);
            } else {
                metadata.previous_fallback = false;
            }
            history.events.extend(replay.entry(provider, path, entry));
        }
        history.events.extend(replay.finish(provider));
        history.complete = journal.complete;
        history.descriptor = journal.descriptor(path, metadata).unwrap_or(Value::Null);
        return Ok(history);
    }

    let path = path.to_owned();
    let active_entry_id = active_entry_id.map(str::to_owned);
    let read = tokio::task::spawn_blocking(move || read_pi(&path, active_entry_id.as_deref()));
    let (mut descriptor, entries, complete) = match read.await? {
        Ok(result) => result,
        Err(error) if missing_file(&error) => return Ok(History::default()),
        Err(error) => return Err(error),
    };
    if descriptor.is_object() {
        descriptor["activeBranchEntryId"] = entries
            .last()
            .map(|entry| entry["id"].clone())
            .unwrap_or(Value::Null);
    }
    let mut mapper = Mapper::new(family, provider);
    if let Some(tools) = bridged_tools {
        mapper.set_bridged_tools(tools);
    }
    let mut events = Vec::new();
    for entry in entries {
        events.extend(replay_entry(&mut mapper, family, provider, &entry).0);
    }
    Ok(History {
        complete: complete && descriptor.is_object(),
        descriptor,
        events,
    })
}

/// The context reduction a display-only OMP record stands for: the marker message of an idle
/// pass, or the marker a shake stores with its edits. OMP 19.5 keeps shaken messages in the
/// transcript, so that marker is the only record of the pass.
fn compaction_marker(entry: &Value) -> Option<&Value> {
    match (entry["type"].as_str()?, entry["customType"].as_str()?) {
        ("custom_message", "idle-compaction-marker") => Some(&entry["details"]),
        ("custom", "shake-delta-v1") => entry["data"]
            .get("marker")
            .filter(|marker| marker.is_object()),
        _ => None,
    }
}

fn replay_entry<'a>(
    mapper: &mut Mapper,
    family: &str,
    provider: &str,
    entry: &'a Value,
) -> (Vec<Value>, Option<Cow<'a, Value>>) {
    let timestamp = if family == "omp" {
        replay_timestamp(&entry["timestamp"])
    } else {
        None
    };
    if family == "omp"
        && matches!(
            entry["type"].as_str(),
            Some("compaction" | "reset_boundary")
        )
    {
        let mut item = json!({"type":"compaction","status":"completed"});
        if entry["type"] == "reset_boundary" {
            // `/clear`: the model's context starts empty here; the transcript keeps the rest.
            item["trigger"] = json!("clear");
        } else if entry["tokensBefore"].is_number() {
            item["preTokens"] = entry["tokensBefore"].clone();
        }
        let mut event = json!({"type":"timeline","provider":provider,"item":item});
        if let Some(timestamp) = timestamp {
            event["timestamp"] = json!(timestamp);
        }
        mapper.compaction_replayed = entry["type"] == "compaction";
        return (vec![event], None);
    }
    if family == "omp"
        && let Some(marker) = compaction_marker(entry)
    {
        // An idle pass that wrote a compaction entry marks it right after: one divider.
        if entry["type"] == "custom_message" && mapper.compaction_replayed {
            return (Vec::new(), None);
        }
        let mut item = json!({"type":"compaction","status":"completed"});
        // A `shake` marker does not say whether the user or OMP asked for it.
        if matches!(
            marker["trigger"].as_str(),
            Some("idle-timer" | "cold-resume" | "model-switch")
        ) {
            item["trigger"] = json!("auto");
        }
        if marker["tokensBefore"]
            .as_u64()
            .is_some_and(|tokens| tokens > 0)
        {
            item["preTokens"] = marker["tokensBefore"].clone();
        }
        let mut event = json!({"type":"timeline","provider":provider,"item":item});
        if let Some(timestamp) = timestamp {
            event["timestamp"] = json!(timestamp);
        }
        return (vec![event], None);
    }
    if family == "omp" && entry["type"] == "custom" && entry["customType"] == "job_result" {
        let frame = &entry["data"];
        let mut event = mapper.job_result(frame, &frame["result"]);
        if let (Some(event), Some(timestamp)) = (&mut event, timestamp) {
            event["timestamp"] = Value::String(timestamp);
        }
        return (event.into_iter().collect(), None);
    }
    let Some(message) = entry_message(family, entry) else {
        return (Vec::new(), None);
    };
    mapper.compaction_replayed = false;
    let user_id = (message["role"] == "user")
        .then(|| entry["id"].as_str())
        .flatten();
    let mut events = mapper.replay_message(&message, user_id);
    for event in &mut events {
        if event["type"] == "timeline" {
            if let Some(timestamp) = &timestamp {
                event["timestamp"] = json!(timestamp);
            } else if let Some(object) = event.as_object_mut() {
                object.remove("timestamp");
            }
        }
    }
    (events, Some(message))
}

/// The opened child's rows, a title refreshed with its model, and descriptors for
/// the children it spawned. Only that child's transcript is read. A descriptor
/// stored before `source` existed is located again from the parent file alone.
pub async fn child_history(
    family: &str,
    provider: &str,
    request: &SubagentHistoryRequest,
    images: Option<&Images>,
) -> Result<Vec<Value>> {
    let source = if request.source.is_object() {
        request.source.clone()
    } else {
        let parent = request.persistence["nativeHandle"]
            .as_str()
            .or(request.persistence["sessionId"].as_str())
            .ok_or_else(|| anyhow!("Subagent parent has no native session file"))?;
        let parent = load_inner(
            family,
            provider,
            Path::new(parent),
            None,
            false,
            None,
            images,
        )
        .await?;
        parent
            .subagent_events()
            .find(|event| event["id"] == request.child_id.as_str() && event["source"].is_object())
            .map(|event| event["source"].clone())
            .ok_or_else(|| {
                anyhow!(
                    "Subagent '{}' has no transcript in its parent session",
                    request.child_id
                )
            })?
    };
    if family == "omp" {
        omp_child_history(provider, request, &source, images).await
    } else {
        pi_child_history(provider, request, &source).await
    }
}

async fn omp_child_history(
    provider: &str,
    request: &SubagentHistoryRequest,
    source: &Value,
    images: Option<&Images>,
) -> Result<Vec<Value>> {
    let path =
        Path::new(source["path"].as_str().ok_or_else(|| {
            anyhow!("OMP subagent '{}' has no transcript path", request.child_id)
        })?);
    let mut journal = OmpJournal::open(path, None).await.map_err(|error| {
        anyhow!(
            "OMP subagent transcript {} is unavailable: {error:#}",
            path.display()
        )
    })?;
    let coverage = if journal.complete {
        HistoryCoverage::Complete
    } else {
        HistoryCoverage::Unverified
    };
    let mut replay = OmpReplay::new(provider, None, false, true, images);
    let mut model = None;
    let mut shared_context = None;
    let mut rows = Vec::new();
    for i in 0..journal.chain.len() {
        let entry = journal.entry(i).await?;
        if let Some(recorded) = child_model(&entry) {
            model = Some(recorded);
        }
        // Only the spawn's first populated context belongs outside the messages.
        if shared_context.is_none()
            && entry["type"] == "session_init"
            && let Some(context) = entry["context"].as_str().filter(|s| !s.trim().is_empty())
        {
            let timestamp = replay_timestamp(&entry["timestamp"]).map(Value::String);
            shared_context = Some(subagent_row(
                provider,
                &request.child_id,
                json!({
                    "type":"tool_call",
                    "callId":format!("omp-shared-context:{}", request.child_id),
                    "name":"shared_context",
                    "status":"completed",
                    "detail":{"type":"plain_text","text":context},
                    "metadata":{"synthetic":true},
                    "error":null
                }),
                timestamp.as_ref(),
                coverage,
            ));
        }
        for mut event in replay.entry(provider, path, entry) {
            if event["type"] == "timeline" {
                rows.push(subagent_row(
                    provider,
                    &request.child_id,
                    event["item"].take(),
                    event.get("timestamp"),
                    coverage,
                ));
            }
        }
    }
    let title = subagent_title(source["title"].as_str().unwrap_or(""), model.as_deref());
    let mut events = vec![json!({"type":"provider_subagent","provider":provider,
        "event":{"type":"upsert","id":request.child_id,"title":title}})];
    events.extend(shared_context);
    events.append(&mut rows);
    events.extend(replay.finish(provider).map(|mut event| {
        if event["event"]["parentSubagentId"].is_null() {
            event["event"]["parentSubagentId"] = json!(request.child_id);
        }
        event
    }));
    Ok(events)
}

fn child_model(entry: &Value) -> Option<String> {
    if entry["type"] == "model_change" {
        omp_model_change(entry)
    } else if entry["type"] == "message"
        && entry["message"]["role"] == "assistant"
        && entry["message"]["model"] != "<synthetic>"
    {
        let message = &entry["message"];
        model_id(
            &message["provider"],
            message
                .get("responseModel")
                .filter(|v| !v.is_null())
                .unwrap_or(&message["model"]),
        )
    } else {
        None
    }
}

/// Complete only when every line of the file parsed and none was torn.
async fn pi_child_history(
    provider: &str,
    request: &SubagentHistoryRequest,
    source: &Value,
) -> Result<Vec<Value>> {
    let file = source["file"]
        .as_str()
        .ok_or_else(|| anyhow!("Pi subagent '{}' has no transcript file", request.child_id))?;
    let data = fs::read(file)
        .await
        .map_err(|error| anyhow!("Pi subagent transcript {file} is unavailable: {error}"))?;
    let end = data
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |last| last + 1);
    let text = String::from_utf8_lossy(&data[..end]);
    let mut complete = end == data.len() && matches!(text, std::borrow::Cow::Borrowed(_));
    let mut mapper = Mapper::new("pi", provider).native_ids();
    let mut rows = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Some(entry) = record(line) else {
            complete = false;
            continue;
        };
        if !entry["message"]["role"].is_string() {
            continue;
        }
        for event in mapper.replay_message(&entry["message"], None) {
            if event["type"] == "timeline" {
                let timestamp = Some(&entry["timestamp"]).filter(|t| truthy(t)).cloned();
                rows.push((limit_child_item(event["item"].clone()), timestamp));
            }
        }
    }
    let coverage = if complete {
        HistoryCoverage::Complete
    } else {
        HistoryCoverage::Unverified
    };
    Ok(rows
        .into_iter()
        .map(|(item, timestamp)| {
            subagent_row(
                provider,
                &request.child_id,
                item,
                timestamp.as_ref(),
                coverage,
            )
        })
        .collect())
}

struct TaskOutcome {
    index: Option<u64>,
    status: &'static str,
    description: Option<String>,
}

struct Transcript {
    id: String,
    title: String,
    description: Option<String>,
    index: Option<u64>,
    tool_call: String,
    path: PathBuf,
    status: &'static str,
}
impl Transcript {
    fn upsert(
        &self,
        provider: &str,
        status: &str,
        title: &str,
        timestamp: Option<String>,
    ) -> Value {
        let mut event = json!({"type":"upsert","id":self.id,"title":title,"status":status,
            "toolCallId":self.tool_call,
            "source":{"path":self.path.to_string_lossy(),"title":self.title}});
        if let Some(description) = &self.description {
            event["description"] = json!(description);
        }
        if let Some(timestamp) = timestamp {
            event["timestamp"] = json!(timestamp);
        }
        json!({"type":"provider_subagent","provider":provider,"event":event})
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

#[cfg(test)]
fn subagent_transcripts(messages: &[Value], parent: &Path) -> Vec<Transcript> {
    let mut collector = TranscriptCollector::default();
    for message in messages {
        collector.observe(message, parent);
    }
    collector.out
}

#[derive(Default)]
struct TranscriptCollector {
    calls: HashMap<String, String>,
    out: Vec<Transcript>,
    children: HashMap<String, usize>,
}

impl TranscriptCollector {
    // A settled snapshot may be the only record of the label and outcome.
    // It cannot introduce a new child or settle a different spawn.
    fn job_result(&mut self, owner: &str, details: &Value) {
        for (row, _, label) in omp_task_rows(details) {
            let Some(index) = row["id"].as_str().and_then(|id| self.children.get(id)) else {
                continue;
            };
            let child = &mut self.out[*index];
            if owner != child.tool_call
                || child
                    .index
                    .zip(row["index"].as_u64())
                    .is_some_and(|(a, b)| a != b)
            {
                continue;
            }
            if let Some(description) = label {
                child.description = Some(description.to_owned());
            }
            if child.status == "running" {
                child.status = omp_task_status(row, false);
            }
        }
    }

    fn observe(&mut self, message: &Value, parent: &Path) {
        let Self {
            calls,
            out,
            children,
        } = self;
        if message["role"] == "assistant" {
            for block in message["content"].as_array().into_iter().flatten() {
                if block["type"] == "toolCall"
                    && block["name"] == "task"
                    && let Some(id) = block["id"].as_str()
                {
                    calls.insert(
                        id.to_owned(),
                        block["arguments"]["agent"]
                            .as_str()
                            .unwrap_or("OMP subagent")
                            .to_owned(),
                    );
                }
            }
        }
        for (id, status) in omp_task_completions(message) {
            if let Some(index) = children.get(id)
                && out[*index].status == "running"
            {
                out[*index].status = status;
            }
        }
        if message["role"] != "toolResult" || message["toolName"] != "task" {
            return;
        }
        let id = message["toolCallId"].as_str().unwrap_or("");
        let Some(title) = calls.get(id) else { return };
        let details = message
            .get("details")
            .filter(|v| !v.is_null())
            .unwrap_or(&message["content"]["details"]);
        for (result, terminal, description) in omp_task_rows(details) {
            let Some(child_id) = result["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let existing = children.get(child_id).copied();
            if existing.is_some_and(|index| out[index].tool_call == id) {
                continue;
            }
            // An interrupted task can report both an abort and an error.
            // Keep its live cancellation outcome when replaying the file.
            let status = omp_task_status(result, terminal);
            let status = if terminal
                && status != "canceled"
                && (message["isError"] == true || truthy(&result["error"]))
            {
                "failed"
            } else {
                status
            };
            let basename = Path::new(child_id)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            let path = result["sessionFile"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| parent.with_extension("").join(format!("{basename}.jsonl")));
            let transcript = Transcript {
                id: child_id.to_owned(),
                title: result["agent"].as_str().unwrap_or(title).to_owned(),
                description: description.map(str::to_owned),
                index: result["index"].as_u64(),
                tool_call: id.to_owned(),
                path,
                status,
            };
            if let Some(index) = existing {
                out[index] = transcript;
            } else {
                children.insert(child_id.to_owned(), out.len());
                out.push(transcript);
            }
        }
    }
}

fn subagent_title(title: &str, model: Option<&str>) -> String {
    let title = if title.trim().is_empty() {
        "OMP subagent"
    } else {
        title.trim()
    };
    match model.map(str::trim).filter(|m| !m.is_empty()) {
        None => title.to_owned(),
        Some(model) => match model
            .split_once('/')
            .filter(|(a, b)| !a.is_empty() && !b.is_empty())
        {
            Some((provider, name)) => format!("{title} · {name} ({provider})"),
            None => format!("{title} · {model}"),
        },
    }
}

fn committed_todo_phases(entry: &mut Value) -> Option<&mut Value> {
    let message = &entry["message"];
    let phases = if entry["type"] == "custom" && entry["customType"] == "user_todo_edit" {
        entry.pointer_mut("/data/phases")?
    } else if entry["type"] == "message"
        && message["role"] == "toolResult"
        && message["toolName"] == "todo"
        && message["isError"] != true
        && message["details"]["op"] != "view"
    {
        entry.pointer_mut("/message/details/phases")?
    } else {
        return None;
    };
    // Only committed snapshots replace the list; a successful empty snapshot
    // clears it, while reads, failures and malformed snapshots leave it alone.
    visit_todo_items(phases, |_, _| {})?;
    Some(phases)
}

fn visit_todo_items(phases: &Value, mut visit: impl FnMut(&str, &str)) -> Option<()> {
    for phase in phases.as_array()? {
        phase["name"].as_str()?;
        for task in phase["tasks"].as_array()? {
            let text = task["content"].as_str()?;
            let status = match task["status"].as_str()? {
                "abandoned" => continue,
                // OMP 19.5 restores the retired blocked status as pending.
                "pending" | "blocked" => "pending",
                status @ ("in_progress" | "completed") => status,
                _ => return None,
            };
            visit(text, status);
        }
    }
    Some(())
}

/// An empty initial runtime state is not evidence that a list was cleared.
pub(super) fn todo_from_phases(phases: &Value) -> Option<Value> {
    todo_snapshot(phases).filter(|item| item["items"].as_array().is_some_and(|v| !v.is_empty()))
}

/// A committed empty list must supersede any retained progress from the checkpoint.
pub(super) fn todo_snapshot(phases: &Value) -> Option<Value> {
    let mut items = Vec::new();
    visit_todo_items(phases, |text, status| {
        items.push(json!({"text":text,"status":status,"completed":status == "completed"}));
    })?;
    Some(json!({"type":"todo","items":items}))
}

pub(super) fn limit_child_item(mut item: Value) -> Value {
    if item["type"] != "tool_call" {
        return item;
    }
    let shell = item["detail"]["type"] == "shell";
    let plain = item["detail"]["type"] == "plain_text";
    let failed = item["status"] == "failed";
    for (pointer, enabled, notice) in [
        ("/error/content", shell && failed, ""),
        ("/detail/output", shell, ""),
        ("/detail/text", plain, "\n\n[Content truncated]"),
    ] {
        if !enabled {
            continue;
        }
        let Some(value) = item.pointer_mut(pointer) else {
            continue;
        };
        let Some(text) = value.as_str() else { continue };
        if text.encode_utf16().count() <= 64 * 1024 {
            continue;
        }
        let prefix: Vec<_> = text.encode_utf16().take(64 * 1024 - notice.len()).collect();
        *value = json!(format!("{}{notice}", String::from_utf16_lossy(&prefix)));
    }
    item
}

fn equivalent_paths(left: &str, right: &str) -> bool {
    let windows = WINDOWS_PATH.is_match(left) || WINDOWS_PATH.is_match(right);
    normalize_comparison_path(left, windows) == normalize_comparison_path(right, windows)
}

fn normalize_comparison_path(value: &str, windows: bool) -> String {
    let mut value = if windows {
        value.replace('\\', "/").to_lowercase()
    } else {
        value.to_owned()
    };
    if windows && value.starts_with("//?/unc/") {
        value = format!("//{}", &value[8..]);
    } else if windows && value.starts_with("//?/") {
        value.drain(..4);
    }
    let (root, rest) = if windows && value.as_bytes().get(1) == Some(&b':') {
        if value.as_bytes().get(2) == Some(&b'/') {
            (value[..3].to_owned(), &value[3..])
        } else {
            (value[..2].to_owned(), &value[2..])
        }
    } else if windows && value.starts_with("//") {
        let mut split = value[2..].splitn(3, '/');
        let server = split.next().unwrap_or("");
        let share = split.next().unwrap_or("");
        (format!("//{server}/{share}/"), split.next().unwrap_or(""))
    } else if let Some(rest) = value.strip_prefix('/') {
        ("/".to_owned(), rest)
    } else {
        (String::new(), value.as_str())
    };
    let absolute = root.ends_with('/');
    let mut parts = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        if root.is_empty() { ".".into() } else { root }
    } else {
        format!("{root}{}", parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_collapse_whitespace_and_preserve_the_javascript_unit_boundary() {
        assert_eq!(preview(&json!(" \t\n ")), Value::Null);
        assert_eq!(preview(&json!("  a \t b\nc ")), "a b c");
        let prefix = "x".repeat(159);
        assert_eq!(
            preview(&json!(format!("{prefix}𝄞later"))),
            format!("{prefix}�")
        );
    }

    #[tokio::test]
    async fn listing_windows_keep_first_prompt_and_latest_message_and_settings() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("journal.jsonl");
        let header = json!({"type":"session","id":"one","cwd":temp.path()});
        let first = json!({"type":"message","message":{"role":"user","content":" first "}});
        let last = json!({"type":"message","message":{"role":"user","content":"last"}});
        let reply = json!({"type":"message","timestamp":2000,"message":{"role":"assistant"}});
        let model = json!({"type":"model_change","provider":"p","modelId":"m"});
        let thinking = json!({"type":"thinking_level_change","thinkingLevel":"high"});
        let title = json!({"type":"session_info","name":"latest title","timestamp":4000});
        for padding in [0, PREVIEW_TAIL + 1, PREVIEW_HEAD + PREVIEW_TAIL + 1] {
            let filler = "가".repeat(padding / 3);
            fs::write(&path, format!(
                "{header}\n{first}\n\"{filler}\"\n{model}\n{thinking}\n{title}\n{last}\n{reply}\n"
            )).await?;
            for family in ["omp", "pi"] {
                let desc = describe_listing(family, &path).await.unwrap();
                assert_eq!(desc["firstUserMessage"], "first");
                assert_eq!(desc["lastUserMessage"], "last");
                assert_eq!(desc["lastActivityAt"], "1970-01-01T00:00:02.000Z");
                if family == "pi" {
                    assert_eq!(desc["model"], "p/m");
                    assert_eq!(desc["thinkingOptionId"], "high");
                    assert_eq!(desc["title"], "latest title");
                }
            }
        }
        let options = json!({"limit":0,"providerOptions":{"sessionDir":temp.path()}});
        assert!(
            discover("omp", &[], &BTreeMap::new(), &options)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn pi_resume_keeps_picker_windows_separate_from_the_selected_branch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("session.jsonl");
        let entries = [
            json!({"type":"session","id":"s","cwd":temp.path()}),
            json!({"type":"message","id":"first","message":{"role":"user","content":text("first")}}),
            json!({"type":"custom","id":"head","data":"감".repeat(PREVIEW_HEAD / 3)}),
            json!({"type":"model_change","id":"middle","provider":"p","modelId":"in-gap"}),
            json!({"type":"custom","id":"tail","data":"감".repeat(PREVIEW_TAIL / 3)}),
            json!({"type":"message","id":"reply","parentId":"first","message":{"role":"assistant","content":text("reply")}}),
            json!({"type":"message","id":"other","parentId":"first","message":{"role":"user","content":text("other")}}),
        ];
        fs::write(&path, lines(&entries)).await?;
        let history = load_live("pi", "pi", &path, Some("reply"), &Value::Null, None).await?;
        assert!(history.complete);
        assert_eq!(history.descriptor["firstUserMessage"], "first");
        assert_eq!(history.descriptor["lastUserMessage"], "other");
        assert!(history.descriptor["model"].is_null());
        assert_eq!(history.descriptor["activeBranchEntryId"], "reply");
        let texts: Vec<_> = history
            .timeline()
            .filter_map(|row| row["text"].as_str())
            .collect();
        assert_eq!(texts, ["first", "reply"]);
        Ok(())
    }

    #[tokio::test]
    async fn omp_change_journal_does_not_consume_the_session_scan_limit() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path();
        let path = root.join("changes.jsonl");
        let header = json!({"type":"session","id":"saved","cwd":root});
        fs::write(&path, format!("{header}\n")).await?;
        let folder = root.join("changes");
        fs::create_dir(&folder).await?;
        let log = folder.join("changes.jsonl");
        fs::write(&log, "{\"kind\":\"change\"}\n").await?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))?;
        let options = json!({"providerOptions":{"sessionDir":root},"scanLimit":1});
        let found = discover("omp", &[], &BTreeMap::new(), &options).await?;
        assert_eq!(found[0]["providerHandleId"], json!(path));
        let child = folder.join("worker.jsonl");
        fs::write(&child, format!("{header}\n")).await?;
        let sessions = files(root, true).await;
        assert!(sessions.contains(&child));
        assert!(!sessions.contains(&log));
        assert!(files(root, false).await.contains(&log));
        Ok(())
    }

    #[tokio::test]
    async fn omp_scan_breaks_mtime_ties_by_path_but_uuid_import_prefers_verified_suffixes()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let id = uuid::Uuid::new_v4().to_string();
        let suffix = root.join(format!("y_{id}.jsonl"));
        let first = root.join("a.jsonl");
        let second = root.join("b.jsonl");
        for (path, session_id) in [
            (root.join(format!("z_{id}.jsonl")), id.as_str()),
            (suffix.clone(), id.as_str()),
            (root.join(format!("x_{id}.jsonl")), "different"),
            (second.clone(), "second"),
            (first.clone(), id.as_str()),
        ] {
            let header = json!({"type":"session","id":session_id,"cwd":root});
            fs::write(&path, format!("{header}\n")).await?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_modified(
                    SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000),
                )?;
        }
        let options = json!({"providerOptions":{"sessionDir":root},"scanLimit":2});
        let env = BTreeMap::new();
        let found = discover("omp", &[], &env, &options).await?;
        let handles: Vec<_> = found.iter().map(|item| &item["providerHandleId"]).collect();
        assert_eq!(handles, [&json!(first), &json!(second)]);
        assert_eq!(
            resolve_session_file("omp", &id, &[], &env, &options).await?,
            Some(suffix)
        );
        Ok(())
    }

    #[tokio::test]
    async fn omp_discovery_follows_launchers_profile_and_session_dir() {
        let home = tempfile::tempdir().unwrap();
        let options = json!({"cwd":home.path(),"env":{
            "HOME":home.path(),"USERPROFILE":home.path(),"OMP_PROFILE":"personal",
            "PI_CODING_AGENT_DIR":"other-agent","XDG_STATE_HOME":"state","XDG_DATA_HOME":"data"
        }});
        let profile = ["omp".to_owned(), "--profile=work".to_owned()];
        let profile_root = home.path().join(".omp/profiles/work/agent/sessions");
        assert_eq!(
            sessions_dir("omp", &profile, &BTreeMap::new(), &options)
                .await
                .unwrap(),
            profile_root
        );
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let xdg = home.path().join("data/omp/profiles/work");
            fs::create_dir_all(&xdg).await.unwrap();
            assert_eq!(
                sessions_dir("omp", &profile, &BTreeMap::new(), &options)
                    .await
                    .unwrap(),
                xdg.join("sessions")
            );
        }
        let cli = ["omp", "--profile", "work", "--session-dir", "work sessions"].map(str::to_owned);
        let options = json!({"cwd":home.path(),"env":{
            "HOME":home.path(),"USERPROFILE":home.path(),"PI_CODING_AGENT_SESSION_DIR":"env-sessions"
        }});
        let session_file = home.path().join("work sessions/saved.jsonl");
        fs::create_dir_all(session_file.parent().unwrap())
            .await
            .unwrap();
        let fixture = [
            json!({"type":"session","version":3,"id":"01938cfb-6153-7000-a6bd-6f07a3c7bc14","cwd":home.path()}),
            json!({"type":"message","id":"hi","message":{"role":"user","content":"hello"}}),
        ];
        fs::write(
            &session_file,
            fixture.map(|line| line.to_string()).join("\n") + "\n",
        )
        .await
        .unwrap();
        let found = discover("omp", &cli, &BTreeMap::new(), &options)
            .await
            .unwrap();
        assert_eq!(found[0]["providerHandleId"], json!(session_file));
        assert_eq!(
            resolve_session_file(
                "omp",
                "01938cfb-6153-7000-a6bd-6f07a3c7bc14",
                &cli,
                &BTreeMap::new(),
                &options
            )
            .await
            .unwrap(),
            Some(session_file)
        );
        let explicit = json!({"cwd":home.path(),"homeDir":home.path(),
            "providerOptions":{"sessionDir":"import override"}});
        assert_eq!(
            sessions_dir("omp", &cli, &BTreeMap::new(), &explicit)
                .await
                .unwrap(),
            home.path().join("import override")
        );
    }

    fn text(value: &str) -> Value {
        json!([{"type":"text","text":value}])
    }

    /// A Pi file after `psess_tree` rewound to u2: navigateTree moved the leaf
    /// to a1, then the extension appended the psess_rewind marker there.
    fn rewound_session() -> String {
        [
            json!({"type":"session","id":"session","cwd":"/work","timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"message","id":"u1","parentId":null,"message":{"role":"user","content":text("first")}}),
            json!({"type":"message","id":"a1","parentId":"u1","message":{"role":"assistant","content":text("one")}}),
            json!({"type":"message","id":"u2","parentId":"a1","message":{"role":"user","content":text("second")}}),
            json!({"type":"message","id":"a2","parentId":"u2","message":{"role":"assistant","content":text("two")}}),
            json!({"type":"custom","id":"r1","parentId":"a1","customType":"psess_rewind","data":{"targetId":"u2"}}),
        ]
        .iter()
        .map(|entry| format!("{entry}\n"))
        .collect()
    }

    #[tokio::test]
    async fn pi_file_ending_at_live_leaf_replays_rewound_branch_completely() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        fs::write(&path, rewound_session()).await.unwrap();
        let history = verified_pi_live("pi", &path, &json!("r1"))
            .await
            .unwrap()
            .expect("a complete file ending at the live leaf is authoritative");
        let texts: Vec<_> = history
            .timeline()
            .filter_map(|item| item["text"].as_str())
            .collect();
        assert_eq!(texts, ["first", "one"]);
        assert_eq!(history.timeline().next().unwrap()["messageId"], "u1");
    }

    #[tokio::test]
    async fn omp_preset_follows_the_active_branch_and_retains_an_explicit_clear() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("preset.jsonl");
        let mut log = format!("{}\n", json!({"type":"session","id":"s","cwd":root.path()}));
        fs::write(&path, &log).await?;
        assert!(
            recorded_model_preset(fs::File::open(&path).await?, "s")
                .await?
                .is_none()
        );
        for row in [
            json!({"id":"a","parentId":null,"type":"model_preset","preset":"Work","roles":{"task":null}}),
            json!({"id":"b","parentId":"a","type":"model_preset","preset":"Other"}),
            json!({"id":"c","parentId":"a","type":"thinking_level_change","thinkingLevel":"persistent"}),
        ] {
            log.push_str(&format!("{row}\n"));
        }
        fs::write(&path, &log).await?;
        let record = recorded_model_preset(fs::File::open(&path).await?, "s").await?;
        assert_eq!(record, Some(json!({"preset":"Work","roles":{"task":null}})));
        assert!(
            recorded_model_preset(fs::File::open(&path).await?, "wrong")
                .await
                .is_err()
        );
        let descriptor = OmpSnapshot::open(&path).await?.unwrap().descriptor;
        assert_eq!(descriptor["modelPreset"], "Work");
        assert_eq!(descriptor["thinkingOptionId"], "persistent");
        log.push_str(&format!(
            "{}\n",
            json!({"type":"model_preset","id":"d","parentId":"c","preset":null})
        ));
        fs::write(&path, &log).await?;
        assert_eq!(
            recorded_model_preset(fs::File::open(&path).await?, "s").await?,
            Some(json!({"preset":null}))
        );
        Ok(())
    }

    #[tokio::test]
    async fn omp_import_restores_the_selector_instead_of_the_last_resolved_effort() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut log = format!(
            "{}\n",
            json!({"type":"session","id":"s","cwd":directory.path()})
        );
        for (index, (change, selected)) in [
            (json!({"thinkingLevel":"low"}), "low"),
            (
                json!({"thinkingLevel":"medium","configured":"auto"}),
                "auto",
            ),
            (json!({"thinkingLevel":"high","configured":"auto"}), "auto"),
            (json!({"thinkingLevel":"high","configured":"high"}), "high"),
            (json!({"thinkingLevel":null,"configured":null}), "off"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut entry = change;
            entry["type"] = json!("thinking_level_change");
            entry["id"] = json!(index.to_string());
            entry["parentId"] = json!(index.checked_sub(1).map(|parent| parent.to_string()));
            log.push_str(&format!("{entry}\n"));
            fs::write(&path, &log).await.unwrap();
            let descriptor = OmpSnapshot::open(&path).await.unwrap().unwrap().descriptor;
            assert_eq!(descriptor["thinkingOptionId"], selected);
            assert_eq!(descriptor["importConfig"]["thinkingOptionId"], selected);
        }
    }

    #[tokio::test]
    async fn omp_descriptor_restores_branch_settings_not_abandoned_or_fallback_models() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("2026-04-01T00-00-00_snowflake.jsonl");
        let entries = [
            json!({"type":"title","v":1,"title":"Actual name","source":"user","updatedAt":"2026-04-02","pad":""}),
            json!({"type":"session","version":3,"id":"fork","cwd":"/work","title":"Old header title",
                "titleSource":"auto","parentSession":"parent","forkTrigger":"fork","timestamp":"2026-04-01"}),
            json!({"type":"model_change","id":"default","parentId":null,"model":"p/chosen"}),
            json!({"type":"thinking_level_change","id":"auto","parentId":"default","thinkingLevel":"medium","configured":"auto"}),
            json!({"type":"message","id":"u1","parentId":"auto","message":{"role":"user","content":"first"}}),
            json!({"type":"model_change","id":"old-model","parentId":"u1","model":"p/abandoned"}),
            json!({"type":"thinking_level_change","id":"old-level","parentId":"old-model","thinkingLevel":"high"}),
            json!({"type":"message","id":"u2","parentId":"old-level","message":{"role":"user","content":"old branch"}}),
            json!({"type":"message","id":"huge","parentId":"u2","message":{"role":"toolResult","content":"x".repeat(270 * 1024)}}),
            json!({"type":"model_change","id":"role","parentId":"u1","role":"slow","model":"p/slow"}),
            json!({"type":"message","id":"u3","parentId":"role","message":{"role":"user","content":"active branch"}}),
            json!({"type":"model_change","id":"fallback","parentId":"u3","role":"fallback","model":"q/transient","resolvedModelIsFallback":true}),
            json!({"type":"thinking_level_change","id":"fallback-level","parentId":"fallback","thinkingLevel":"low"}),
            json!({"type":"message","id":"a3","parentId":"fallback-level","timestamp":"2026-04-03",
                "message":{"role":"assistant","model":"transient","provider":"q","content":text("current response")}}),
            json!({"type":"title_change","id":"rename","parentId":"u2","activeLeafId":"a3","title":"Audit only"}),
            json!({"type":"message","id":"off-branch","parentId":"missing","activeLeafId":"a3","timestamp":"2026-04-09",
                "message":{"role":"user","content":"unreachable late record"}}),
        ];
        fs::write(&path, lines(&entries)).await.unwrap();
        let reopened = load_with_metadata("omp", "omp", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert!(reopened.complete);
        let descriptor = reopened.descriptor;
        let selection = OmpSnapshot::open(&path).await.unwrap().unwrap().descriptor;
        assert_eq!(selection["importConfig"], descriptor["importConfig"]);
        assert_eq!(
            selection["activeBranchEntryId"],
            descriptor["activeBranchEntryId"]
        );
        assert_eq!(descriptor["title"], "Actual name");
        assert_eq!(descriptor["header"]["titleSource"], "user");
        assert_eq!(descriptor["header"]["parentSession"], "parent");
        assert_eq!(descriptor["activeBranchEntryId"], "a3");
        assert_eq!(
            descriptor["importConfig"],
            json!({"model":"p/chosen","thinkingOptionId":"auto"})
        );
        assert_eq!(descriptor["firstUserMessage"], "first");
        assert_eq!(descriptor["lastUserMessage"], "active branch");
        assert_eq!(descriptor["lastActivityAt"], "2026-04-03T00:00:00.000Z");

        let selected = load_live("omp", "omp", &path, Some("u3"), &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(selected.descriptor["model"], "p/slow");
        assert_eq!(selected.descriptor["lastUserMessage"], "active branch");
    }

    #[tokio::test]
    async fn omp_header_only_fork_keeps_the_new_identity_without_inheriting_selectors() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        fs::write(&parent, lines(&branched_session()))
            .await
            .unwrap();
        let path = directory.path().join("2026-04-01T00-00-00_fork.jsonl");
        fs::write(&path, lines(&[
            json!({"type":"title","v":1,"title":"","updatedAt":"2026-04-02","pad":""}),
            json!({"type":"session","version":3,"id":"fork","cwd":"/work","parentSession":parent,
                "forkTrigger":"rewind","title":"superseded","titleSource":"user"}),
        ])).await.unwrap();

        let history = load_with_metadata("omp", "omp", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert!(history.complete);
        assert!(history.events.is_empty());
        assert_eq!(history.descriptor["sessionId"], "fork");
        for key in [
            "activeBranchEntryId",
            "model",
            "thinkingOptionId",
            "title",
            "lastUserMessage",
        ] {
            assert_eq!(history.descriptor.get(key), Some(&Value::Null), "{key}");
        }
        assert_eq!(history.descriptor["importConfig"], json!({}));
        assert!(history.descriptor["header"].get("title").is_none());
    }

    #[tokio::test]
    async fn omp_rewind_locator_matches_only_one_user_entry_on_the_active_branch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let message = |id: &str, parent: Value, timestamp: i64| {
            json!({
                "type":"message","id":id,"parentId":parent,
                "message":{"role":"user","timestamp":timestamp,"content":text("same prompt")}
            })
        };
        let first = message("first", Value::Null, 1_774_000_000_000);
        let second = message("second", json!("first"), 1_774_000_000_001);
        let side = message("side", json!("first"), 1_774_000_000_002);
        let mut entries = vec![
            json!({"type":"session","version":3,"id":"s","cwd":"/work"}),
            first.clone(),
            second.clone(),
            side.clone(),
            usage_entry("late", "side", Some(json!("second"))),
        ];
        let locate =
            |entry: &Value| super::super::events::omp_user_locator(&entry["message"]).unwrap();
        fs::write(&path, lines(&entries)).await.unwrap();
        for entry in [&first, &second] {
            assert_eq!(
                omp_rewind_entry(&path, &locate(entry)).await.unwrap(),
                entry["id"].as_str().unwrap()
            );
        }
        assert!(
            omp_rewind_entry(&path, &locate(&side))
                .await
                .unwrap_err()
                .to_string()
                .contains("not found")
        );

        fs::write(
            &path,
            lines(&entries) + "{\"type\":\"message\",\"parentId\":\"second\"",
        )
        .await
        .unwrap();
        assert!(
            omp_rewind_entry(&path, &locate(&second))
                .await
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );

        let mut duplicate = second.clone();
        duplicate["id"] = json!("duplicate");
        duplicate["parentId"] = json!("second");
        entries.push(duplicate);
        fs::write(&path, lines(&entries)).await.unwrap();
        assert!(
            omp_rewind_entry(&path, &locate(&second))
                .await
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
    }

    #[tokio::test]
    async fn pi_file_not_proven_at_live_leaf_is_not_authoritative() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        // Unflushed or older Pi: no file, or no live leaf evidence.
        assert!(
            verified_pi_live("pi", &path, &json!("r1"))
                .await
                .unwrap()
                .is_none()
        );
        fs::write(&path, rewound_session()).await.unwrap();
        // The live runtime is behind or ahead of the file, or reported no leaf.
        for leaf in [json!("a2"), json!("a1"), json!("later"), Value::Null] {
            assert!(
                verified_pi_live("pi", &path, &leaf)
                    .await
                    .unwrap()
                    .is_none(),
                "{leaf}"
            );
        }
        // A torn append can hide entries even when the last valid entry matches.
        fs::write(
            &path,
            rewound_session() + "{\"type\":\"message\",\"id\":\"u3\"",
        )
        .await
        .unwrap();
        assert!(
            verified_pi_live("pi", &path, &json!("r1"))
                .await
                .unwrap()
                .is_none()
        );
    }

    fn lines(entries: &[Value]) -> String {
        entries.iter().map(|entry| format!("{entry}\n")).collect()
    }

    fn branched_session() -> [Value; 4] {
        [
            json!({"type":"session","id":"session","cwd":"/work","timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"message","id":"root","parentId":null,"message":{"role":"user","content":text("prompt")}}),
            json!({"type":"message","id":"old","parentId":"root","message":{"role":"assistant","content":text("old answer")}}),
            json!({"type":"message","id":"new","parentId":"root","message":{"role":"assistant","content":text("new answer")}}),
        ]
    }

    fn usage_entry(id: &str, parent: &str, captured_leaf: Option<Value>) -> Value {
        let mut entry = json!({"type":"model_usage","id":id,"parentId":parent,
            "timestamp":"2026-01-01T00:00:01.000Z","runtime":{"version":"19.0.1"},
            "purpose":"recap","api":"anthropic-messages","provider":"anthropic","model":"claude",
            "usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":15,
                "cost":{"input":0.01,"output":0.01,"cacheRead":0,"cacheWrite":0,"total":0.02}}});
        if let Some(leaf) = captured_leaf {
            entry["activeLeafId"] = leaf;
        }
        entry
    }

    async fn assert_replayed_branch(
        family: &str,
        entries: &[Value],
        explicit_leaf: Option<&str>,
        expected_leaf: Option<&str>,
        expected_texts: &[&str],
    ) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        fs::write(&path, lines(entries)).await.unwrap();
        let history = load_with_metadata(family, family, &path, explicit_leaf, &Value::Null, None)
            .await
            .unwrap();
        assert!(history.complete);
        assert_eq!(
            history.descriptor["activeBranchEntryId"],
            json!(expected_leaf)
        );
        let texts: Vec<_> = history
            .timeline()
            .map(|item| item["text"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(texts, expected_texts);

        if family == "omp" {
            let (sink, mut receiver) =
                EventSink::channel(1, tokio_util::sync::CancellationToken::new());
            let collect = async move {
                let mut events = Vec::new();
                while let Some(event) = receiver.recv().await {
                    events.push(event);
                }
                events
            };
            let (result, events) = tokio::join!(
                stream_omp(family, &path, explicit_leaf, &Value::Null, None, true, sink),
                collect,
            );
            assert_eq!(result.unwrap(), (HistoryCoverage::Complete, true));
            assert_eq!(events, history.events);
        }
    }

    #[tokio::test]
    async fn omp_replay_preserves_captured_branch_after_late_model_usage() {
        let [header, root, old, new] = branched_session();
        let entries = [
            header,
            root,
            old,
            new,
            usage_entry("late", "old", Some(json!("new"))),
        ];
        assert_replayed_branch(
            "omp",
            &entries,
            None,
            Some("new"),
            &["prompt", "new answer"],
        )
        .await;
        assert_replayed_branch(
            "omp",
            &entries,
            Some("old"),
            Some("old"),
            &["prompt", "old answer"],
        )
        .await;
    }

    #[tokio::test]
    async fn omp_replay_falls_back_to_last_self_selected_entry() {
        let [header, root, old, mut new] = branched_session();
        new["activeLeafId"] = json!("new");
        let entries = [
            header,
            root,
            old,
            new,
            usage_entry("late", "old", Some(json!("new"))),
            usage_entry("latest", "old", Some(json!("missing"))),
        ];
        assert_replayed_branch(
            "omp",
            &entries,
            None,
            Some("new"),
            &["prompt", "new answer"],
        )
        .await;
    }

    #[tokio::test]
    async fn omp_replay_respects_cleared_leaf() {
        let [header, root, old, new] = branched_session();
        let entries = [
            header,
            root,
            old,
            new,
            usage_entry("late", "old", Some(Value::Null)),
        ];
        assert_replayed_branch("omp", &entries, None, None, &[]).await;
    }

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";

    #[tokio::test]
    async fn omp_eval_images_preserve_order_and_replay_profile_blobs() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use sha2::{Digest, Sha256};

        let home = tempfile::tempdir()?;
        let root = home.path();
        let path = root.join(".custom/profiles/work/agent/sessions/test.jsonl");
        let mut env = BTreeMap::from([
            ("PI_CONFIG_DIR".into(), ".custom".into()),
            ("PI_CODING_AGENT_DIR".into(), "other".into()),
            ("OMP_PROFILE".into(), "personal".into()),
            ("XDG_DATA_HOME".into(), "data".into()),
        ]);
        let xdg = root.join("data/omp/profiles/work");
        fs::create_dir_all(xdg.parent().unwrap()).await?;
        let resolve = |command: &[String], env: &BTreeMap<String, String>| {
            omp_command_paths(command, env, root, root, path.to_str())
                .unwrap()
                .blobs()
        };
        let standard = root.join(".custom/profiles/work/agent/blobs");
        assert_eq!(resolve(&[], &env), standard);
        fs::create_dir_all(&xdg).await?;
        let blobs = resolve(&[], &env);
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert_eq!(blobs, xdg.join("blobs"));
        } else {
            assert_eq!(blobs, standard);
        }
        assert_eq!(
            resolve(&["omp".into(), "--profile=default".into()], &env),
            root.join("other/blobs")
        );
        env.insert("OMP_PROFILE".into(), "".into());
        env.insert("PI_PROFILE".into(), "work".into());
        assert_eq!(
            omp_command_paths(&[], &env, root, root, None)?.blobs(),
            root.join("other/blobs")
        );

        let images = Images {
            blobs,
            cache: root.join("preview files"),
        };
        fs::create_dir_all(&images.blobs).await?;
        let bytes = STANDARD.decode(PNG)?;
        let hash = hex::encode(Sha256::digest(&bytes));
        fs::write(images.blobs.join(&hash), &bytes).await?;
        let inline = json!({"type":"image","data":PNG,"mimeType":"image/png"});
        let mut live = Mapper::new("omp", "work");
        live.eval_images = Some(images.clone());
        let args = json!({"code":"print(plot)"});
        live.map(
            &json!({"type":"tool_execution_start","toolCallId":"c","toolName":"eval","args":args}),
        );
        let partial = live.map(&json!({"type":"tool_execution_update","toolCallId":"c",
            "partialResult":{"content":[{"type":"text","text":"drawing"}],
            "details":{"images":[inline],"language":"py"}}}));
        let partial = &partial[0]["item"]["detail"]["output"];
        assert_eq!(partial["details"], json!({"language":"py"}));
        let png = &partial["content"][1];
        let preview = url::Url::parse(png["url"].as_str().unwrap())?
            .to_file_path()
            .unwrap();
        assert_eq!(fs::read(&preview).await?, bytes);
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&preview)?
            .set_modified(old)?;

        let mut content = json!([
            {"type":"text","text":"first"},inline,{"type":"text","text":"between"},
            {"type":"image","data":GIF,"mimeType":"image/gif"},inline,
            {"type":"image","data":format!("blob:sha256:{}", "a".repeat(64))},
            {"type":"text","text":"last"}
        ]);
        let details = json!({"images":[inline],"cells":[{"status":"error","output":"last"}],
            "changes":[{"tool":"write","args":{"path":"chart","content":"plot"}}]});
        let result = live.map(
            &json!({"type":"tool_execution_end","toolCallId":"c","toolName":"eval",
            "result":{"content":content,"details":details},"isError":true}),
        );
        let item = &result[0]["item"];
        let output = &item["detail"]["output"];
        assert_eq!(item["status"], "failed");
        assert_eq!(item["error"], "first");
        assert_eq!(
            item["metadata"]["ompFileChanges"][0]["detail"]["filePath"],
            "chart"
        );
        assert_eq!(output["details"], json!({"cells":details["cells"]}));
        let gif = &output["content"][3];
        assert_eq!(gif["mimeType"], "image/gif");
        assert_ne!(png["url"], gif["url"]);
        assert_eq!(
            output["content"],
            json!([content[0],png,content[2],gif,png,{"type":"image"},content[6]])
        );
        assert!(!item.to_string().contains(PNG));
        assert!(!item.to_string().contains(GIF));
        for i in [1, 4] {
            content[i]["data"] = json!(format!("blob:sha256:{hash}"));
        }
        fs::create_dir_all(path.parent().unwrap()).await?;
        let message = json!({"role":"toolResult","toolName":"eval","toolCallId":"c",
            "content":content,"details":details,"isError":true});
        fs::write(
            &path,
            lines(&[
                json!({"type":"session","id":"s","cwd":root}),
                json!({"type":"message","id":"a","parentId":null,"message":{"role":"assistant",
                "content":[{"type":"toolCall","id":"c","name":"eval","arguments":args}]}}),
                json!({"type":"message","id":"b","parentId":"a","message":message}),
            ]),
        )
        .await?;
        let restored =
            load_with_metadata("omp", "work", &path, None, &Value::Null, Some(&images)).await?;
        assert_eq!(restored.timeline().next_back(), Some(item));
        let (sink, mut receiver) =
            EventSink::channel(8, tokio_util::sync::CancellationToken::new());
        stream_omp("work", &path, None, &Value::Null, Some(&images), true, sink).await?;
        for event in &restored.events {
            assert_eq!(receiver.recv().await.as_ref(), Some(event));
        }
        let child = child_history(
            "omp",
            "work",
            &request("child", &path, json!({"path":path})),
            Some(&images),
        )
        .await?;
        assert_eq!(
            child_rows(&child).last().unwrap()["item"]["detail"],
            item["detail"]
        );
        let live_child = live.map(&json!({"type":"subagent_event","payload":{"id":"child",
            "event":{"type":"message_end","message":message}}}));
        assert_eq!(
            child_rows(&live_child).next().unwrap()["item"]["detail"]["output"],
            *output
        );
        assert_eq!(fs::metadata(&preview).await?.modified()?, old);
        Ok(())
    }

    #[test]
    fn omp_eval_images_follow_background_completion_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let partial = json!({"content":[],"details":{"async":{"state":"running","jobId":"j"}}});
        let done = json!({"content":[{"type":"image","data":PNG}],
            "details":{"async":{"state":"completed","jobId":"j"}}});
        let update = json!({"type":"tool_execution_update","toolName":"eval","toolCallId":"c","partialResult":done});
        let end = json!({"type":"tool_execution_end","toolName":"eval","toolCallId":"c","result":partial});
        for early in [false, true] {
            let mut mapper = Mapper::new("omp", "omp");
            mapper.eval_images = Some(Images {
                blobs: dir.path().join("blobs"),
                cache: dir.path().join("cache"),
            });
            mapper.map(&json!({"type":"tool_execution_start","toolName":"eval","toolCallId":"c","args":{"code":"plot()"}}));
            let (first, second) = if early {
                (&update, &end)
            } else {
                (&end, &update)
            };
            mapper.map(first);
            let result = mapper.map(second);
            let item = &result[0]["item"];
            assert_eq!(item["status"], "completed");
            let content = &item["detail"]["output"]["content"];
            assert!(content[0]["url"].as_str().unwrap().starts_with("file:///"));
            assert!(content[0].get("data").is_none());
        }
    }

    #[test]
    fn omp_job_changes_follow_the_originating_call_live_and_on_replay() {
        let args = json!({"command":"mv old new"});
        let start = json!({"content":[],"details":{"async":{"jobId":"job","state":"running"}}});
        let result = json!({"content":[{"type":"text","text":"later step failed"}],"details":{
        "async":{"jobId":"job","state":"failed"},"exitCode":3,"changes":[
            {"tool":"edit","mode":"execute","args":{"path":"old","rename":"new"},
             "inner":{"path":"new","sourcePath":"old","move":"new","diff":""}}
        ]}});
        let update = json!({"type":"tool_execution_update","toolCallId":"c","toolName":"bash",
            "partialResult":result});
        let end = json!({"type":"tool_execution_end","toolCallId":"c","toolName":"bash",
            "result":start,"isError":false});
        let mut live = Mapper::new("omp", "omp");
        live.map(
            &json!({"type":"tool_execution_start","toolCallId":"c","toolName":"bash","args":args}),
        );
        live.map(&end);
        live.end_turn();
        let mut wrong = update.clone();
        wrong["partialResult"]["details"]["async"]["jobId"] = json!("other");
        assert!(live.map(&wrong).is_empty());
        let settled = live.map(&update);
        let item = &settled[0]["item"];
        assert_eq!(item["callId"], "c");
        assert_eq!(item["status"], "failed");
        assert_eq!(item["detail"]["command"], "mv old new");
        assert_eq!(
            item["metadata"]["ompFileChanges"][0]["metadata"]["ompSourcePath"],
            "old"
        );
        assert!(live.map(&update).is_empty());

        let mut fast = Mapper::new("omp", "omp");
        fast.map(
            &json!({"type":"tool_execution_start","toolCallId":"c","toolName":"bash","args":args}),
        );
        fast.map(&update);
        assert_eq!(&fast.map(&end)[0]["item"], item);

        let mut replay = Mapper::new("omp", "omp");
        replay.replay_message(
            &json!({"role":"assistant","content":[
                {"type":"toolCall","id":"c","name":"bash","arguments":args}
            ]}),
            None,
        );
        replay.replay_message(
            &json!({"role":"toolResult","toolCallId":"c","toolName":"bash",
            "content":[],"details":start["details"]}),
            None,
        );
        let custom = json!({"type":"custom","customType":"job_result",
            "data":{"toolCallId":"c","toolName":"bash","result":result}});
        assert_eq!(
            &replay_entry(&mut replay, "omp", "omp", &custom).0[0]["item"],
            item
        );
    }

    /// OMP 19.5 compacts idle conversations by default and marks each pass, and a shake keeps
    /// the transcript and stores its marker with the edits. Each pass is one divider: the
    /// marker of a compaction entry repeats it, and a marker alone stands for the pass.
    #[test]
    fn omp_idle_and_shake_markers_replay_as_one_compaction_divider_each() {
        let mut mapper = Mapper::new("omp", "omp");
        let mut items = Vec::new();
        for entry in [
            json!({"type":"compaction","id":"c","summary":"s","tokensBefore":120000,
                "timestamp":"2026-01-01T00:00:01.000Z"}),
            json!({"type":"custom","customType":"system-prompt-digest","data":"digest","id":"d"}),
            json!({"type":"custom_message","customType":"idle-compaction-marker","id":"m",
                "content":"idle compact (snapcompact) · 120000 → 20000 tokens","display":true,
                "details":{"method":"snapcompact","trigger":"idle-timer","tokensBefore":120000,
                    "tokensAfter":20000}}),
            json!({"type":"message","id":"u","message":{"role":"user","content":"next",
                "timestamp":1}}),
            // Before OMP 19.5 an idle shake left only its marker message.
            json!({"type":"custom_message","customType":"idle-compaction-marker","id":"old",
                "content":"idle compact (shake)","display":true,
                "details":{"method":"shake","trigger":"cold-resume","tokensBefore":90000,
                    "tokensFreed":30000}}),
            json!({"type":"custom","customType":"shake-delta-v1","id":"s","data":{"at":1,
                "ops":[],"marker":{"method":"shake","trigger":"shake","tokensBefore":0,
                    "tokensFreed":4000}}}),
            json!({"type":"custom","customType":"shake-delta-v1","id":"t","data":{"at":2,
                "ops":[],"marker":{"method":"spotlight","trigger":"model-switch",
                    "tokensBefore":50000,"tokensFreed":9000}}}),
            json!({"type":"custom","customType":"shake-delta-v1","id":"bare",
                "data":{"at":3,"ops":[]}}),
        ] {
            for event in replay_entry(&mut mapper, "omp", "omp", &entry).0 {
                if event["item"]["type"] != "user_message" {
                    items.push(event["item"].clone());
                }
            }
        }
        assert_eq!(
            items,
            [
                json!({"type":"compaction","status":"completed","preTokens":120000}),
                json!({"type":"compaction","status":"completed","trigger":"auto","preTokens":90000}),
                json!({"type":"compaction","status":"completed"}),
                json!({"type":"compaction","status":"completed","trigger":"auto","preTokens":50000}),
            ]
        );
    }

    /// `/clear` leaves a `reset_boundary` record: the conversation keeps its rows above a
    /// marker. Records of session settings show nothing, and a record this build does not
    /// know is still shown, so that it is noticed.
    #[test]
    fn omp_reset_boundary_marks_the_cleared_context_and_setting_records_stay_hidden() {
        let mut mapper = Mapper::new("omp", "omp");
        let replay =
            |mapper: &mut Mapper, entry: Value| replay_entry(mapper, "omp", "omp", &entry).0;
        let cleared = replay(
            &mut mapper,
            json!({"type":"reset_boundary","id":"b","parentId":"a",
                "timestamp":"2026-01-01T00:00:02.000Z"}),
        );
        assert_eq!(cleared.len(), 1);
        assert_eq!(
            cleared[0]["item"],
            json!({"type":"compaction","status":"completed","trigger":"clear"})
        );
        for kind in [
            "service_tier_change",
            "sampling_change",
            "mode_change",
            "credential_pin",
            "label",
        ] {
            let entry = json!({"type":kind,"id":"x","parentId":"a","provider":"anthropic",
                "hash":"digest","mode":"plan","summary":"left behind","serviceTier":null});
            assert!(replay(&mut mapper, entry).is_empty(), "{kind}");
        }
        let report = replay(
            &mut mapper,
            json!({"type":"branch_summary","id":"summary",
            "parentId":"a","summary":"Work retained before the rewind"}),
        );
        assert_eq!(
            report[0]["item"]["detail"]["text"],
            "Work retained before the rewind"
        );
        let unknown = replay(&mut mapper, json!({"type":"later_record","id":"y"}));
        assert!(
            json!(unknown)
                .to_string()
                .contains("[later_record] Unsupported history record")
        );
    }

    #[tokio::test]
    async fn omp_request_live_and_journal_keep_one_host_per_request() {
        use crate::agent::timeline::Timeline;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let [header, root, _, mut answer] = branched_session();
        let calls = json!({"role":"assistant","stopReason":"toolUse",
            "content":[{"type":"toolCall","name":"read","id":"one","arguments":{"path":"a"}},
                       {"type":"toolCall","name":"read","id":"two","arguments":{"path":"b"}}],
            "usage":{"totalTokens":32,"cost":{"total":0.03}}});
        answer["parentId"] = json!("recap");
        answer["message"]["usage"] = json!({"totalTokens":99});
        answer["message"]["duration"] = json!(1500);
        fs::write(
            &path,
            lines(&[
                header,
                root,
                json!({"type":"message","id":"tools","parentId":"root","message":calls}),
                usage_entry("recap", "tools", None),
                answer.clone(),
            ]),
        )
        .await
        .unwrap();
        let history = load_with_metadata("omp", "custom", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(history.timeline().count(), 4);
        let mut live = Mapper::new("omp", "custom");
        live.begin_turn("turn");
        let mut timeline = Timeline::new();
        for frame in [
            json!({"type":"message_end","message":calls}),
            json!({"type":"tool_execution_start","toolName":"read","toolCallId":"one","args":{"path":"a"}}),
            json!({"type":"tool_execution_start","toolName":"read","toolCallId":"two","args":{"path":"b"}}),
            json!({"type":"tool_execution_end","toolName":"read","toolCallId":"one","result":{"content":text("a")}}),
            json!({"type":"message_update","messageId":"rpc","assistantMessageEvent":{
                "type":"text_delta","contentIndex":0,"delta":"new answer"}}),
            json!({"type":"message_end","messageId":"rpc","message":answer["message"]}),
        ] {
            for event in live.map(&frame) {
                if event["type"] == "timeline" {
                    timeline.append(event["item"].clone(), &event);
                }
            }
        }
        let items = timeline.items();
        assert_eq!(items.len(), 3);
        assert_eq!(
            items[0]["ompRequest"],
            json!({"totalTokens":32,"totalCostUsd":0.03})
        );
        assert!(items[1].get("ompRequest").is_none());
        assert_eq!(items[2]["text"], "new answer");
        assert_eq!(
            items[2]["ompRequest"],
            json!({"totalTokens":99,"durationMs":1500.0})
        );
        for (item, replayed) in items.iter().zip(history.timeline().skip(1)) {
            assert_eq!(item.get("ompRequest"), replayed.get("ompRequest"));
        }
    }

    #[tokio::test]
    async fn omp_replay_skips_in_line_model_usage_rows_without_breaking_the_chain() {
        let [header, root, _, mut new] = branched_session();
        new["parentId"] = json!("inline");
        let entries = [
            header,
            root,
            usage_entry("inline", "root", None),
            new,
            usage_entry("leaf", "new", None),
        ];
        assert_replayed_branch(
            "omp",
            &entries,
            None,
            Some("leaf"),
            &["prompt", "new answer"],
        )
        .await;
    }

    #[tokio::test]
    async fn legacy_history_without_active_leaf_uses_last_entry() {
        let [header, root, old, new] = branched_session();
        // Even if the file is out of parent order, the last entry selects itself.
        let entries = [header, old, new, root];
        for family in ["pi", "omp"] {
            assert_replayed_branch(family, &entries, None, Some("root"), &["prompt"]).await;
        }
    }

    /// An OMP session whose `task` tool spawned `children`, each with an agent name.
    fn omp_session(id: &str, children: &[(&str, &str)], reply: &str) -> String {
        let results: Vec<_> = children
            .iter()
            .map(|(child, agent)| json!({"id":child,"agent":agent}))
            .collect();
        lines(&[
            json!({"type":"session","id":id,"cwd":"/work","timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"model_change","id":"m0","parentId":null,"provider":"anthropic","modelId":"claude"}),
            json!({"type":"message","id":"u1","parentId":"m0","timestamp":"2026-01-01T00:00:01.000Z",
                "message":{"role":"user","content":text("delegate")}}),
            json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02.000Z",
                "message":{"role":"assistant","content":[{"type":"text","text":reply},
                    {"type":"toolCall","id":"task-1","name":"task","arguments":{"agent":"worker"}}]}}),
            json!({"type":"message","id":"r1","parentId":"a1","timestamp":"2026-01-01T00:00:03.000Z",
                "message":{"role":"toolResult","toolCallId":"task-1","toolName":"task",
                    "content":text("done"),"details":{"results":results}}}),
        ])
    }

    fn omp_background_session(id: &str, progress: Value, jobs: Value) -> String {
        omp_background_session_with_delivery(
            id,
            progress,
            json!({"type":"custom_message","id":"c1","parentId":"r1","customType":"async-result",
                "timestamp":"2026-01-01T00:00:04.000Z","content":"<system-notice>Background delivery</system-notice>",
                "details":{"jobs":jobs}}),
        )
    }

    fn omp_wait_session(id: &str, progress: Value, jobs: Value) -> String {
        omp_background_session_with_delivery(
            id,
            progress,
            json!({"type":"message","id":"w1","parentId":"r1",
                "timestamp":"2026-01-01T00:00:04.000Z","message":{
                    "role":"toolResult","toolName":"wait","toolCallId":"wait-1",
                    "content":text("completed"),"details":{"jobs":jobs}}}),
        )
    }

    fn omp_background_session_with_delivery(id: &str, progress: Value, delivery: Value) -> String {
        lines(&[
            json!({"type":"session","id":id,"cwd":"/work","timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"message","id":"a1","parentId":null,"message":{"role":"assistant",
                "content":[{"type":"text","text":"child body"},{"type":"toolCall","id":"task-1","name":"task",
                    "arguments":{"tasks":[{"name":"worker","agent":"scout"}]}}]}}),
            json!({"type":"message","id":"r1","parentId":"a1","timestamp":"2026-01-01T00:00:03.000Z",
                "message":{"role":"toolResult","toolCallId":"task-1","toolName":"task",
                    "content":text("queued"),"details":{"async":true,"results":[],"progress":progress}}}),
            delivery,
        ])
    }

    #[tokio::test]
    async fn omp_replay_uses_committed_todos_and_visible_summary_on_selected_branch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let phases = |content: &str| json!([{"name":"Work","tasks":[{"content":content,"status":"in_progress"}]}]);
        let mut entries = vec![
            json!({"type":"session","version":3,"id":"s","cwd":"/work","timestamp":"2026-04-01T00:00:00.000Z"}),
            json!({"type":"message","id":"u1","parentId":null,"message":{"role":"user","content":"root"}}),
            json!({"type":"custom","id":"todo","parentId":"u1","customType":"user_todo_edit","data":{"phases":phases("keep")}}),
            json!({"type":"custom","id":"off","parentId":"u1","customType":"user_todo_edit","data":{"phases":phases("abandoned branch")}}),
            json!({"type":"message","id":"error","parentId":"todo","message":{"role":"toolResult","toolName":"todo","toolCallId":"error","isError":true,"details":{"phases":[]}}}),
            json!({"type":"message","id":"view","parentId":"error","message":{"role":"toolResult","toolName":"todo","toolCallId":"view","details":{"op":"view","phases":phases("stale view")}}}),
            json!({"type":"message","id":"missing","parentId":"view","message":{"role":"toolResult","toolName":"todo","toolCallId":"missing","details":{}}}),
            json!({"type":"branch_summary","id":"summary","parentId":"missing","summary":"Rewind report"}),
            json!({"type":"custom_message","id":"hidden","parentId":"summary","customType":"rewind-report","display":false,"content":"Hidden recap"}),
        ];
        // Native accepts a complete final JSON object even without its newline.
        fs::write(&path, lines(&entries).trim_end()).await.unwrap();
        let restored = load_with_metadata("omp", "omp", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert!(restored.complete);
        assert_eq!(restored.descriptor["activeBranchEntryId"], "hidden");
        assert_eq!(
            restored.timeline().next_back().unwrap()["items"][0]["text"],
            "keep"
        );
        assert!(
            restored
                .timeline()
                .any(|item| item["detail"]["text"] == "Rewind report")
        );
        assert!(
            !restored
                .timeline()
                .any(|item| item["detail"]["text"] == "Hidden recap")
        );

        // An attached runtime supplies the current HUD separately; journal rows are identical.
        let live = load_live("omp", "omp", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(live.events, restored.events[..restored.events.len() - 1]);

        fs::write(
            &path,
            lines(&entries) + "{\"type\":\"message\",\"id\":\"torn\"",
        )
        .await
        .unwrap();
        let recovered = load_with_metadata("omp", "omp", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert!(!recovered.complete);
        assert_eq!(recovered.events, restored.events);
        assert_eq!(recovered.descriptor, restored.descriptor);

        let (sink, mut receiver) =
            EventSink::channel(1, tokio_util::sync::CancellationToken::new());
        let collect = async move {
            let mut events = Vec::new();
            while let Some(event) = receiver.recv().await {
                events.push(event);
            }
            events
        };
        let (coverage, events) = tokio::join!(
            stream_omp("omp", &path, None, &Value::Null, None, true, sink),
            collect
        );
        assert_eq!(coverage.unwrap(), (HistoryCoverage::Unverified, true));
        assert_eq!(events, restored.events);

        entries.push(json!({"type":"custom","id":"clear","parentId":"hidden","customType":"user_todo_edit","data":{"phases":[]}}));
        fs::write(&path, lines(&entries)).await.unwrap();
        let cleared = load_with_metadata("omp", "omp", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(
            cleared.timeline().next_back().unwrap(),
            &json!({"type":"todo","items":[]})
        );
    }

    #[tokio::test]
    async fn omp_snapshot_replays_only_the_prelaunch_branch_after_append_or_replacement()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("session.jsonl");
        let mut entries = branched_session();
        entries[3]["message"]["provider"] = json!("work");
        entries[3]["message"]["model"] = json!("saved");
        let title = json!({"type":"title","v":1,"title":"Test","updatedAt":"2026-04-02","pad":""});
        for replace in [false, true] {
            fs::write(&path, format!("{title}\n{}", lines(&entries))).await?;
            assert_eq!(omp_session_id(&path).await?, "session");
            let snapshot = OmpSnapshot::open(&path).await?.unwrap();
            assert_eq!(snapshot.descriptor["model"], "work/saved");
            let live = json!({"type":"message","id":"live","parentId":"new","message":{"role":"user","content":"already staged"}});
            if replace {
                fs::rename(&path, root.path().join("prior.jsonl")).await?;
                fs::write(&path, lines(&[entries[0].clone(), live])).await?;
            } else {
                let mut file = fs::OpenOptions::new().append(true).open(&path).await?;
                file.write_all(lines(&[live]).as_bytes()).await?;
                file.flush().await?;
            }
            let (sink, mut events) =
                EventSink::channel(1, tokio_util::sync::CancellationToken::new());
            let stream = async move { snapshot.stream("omp", None, &sink).await };
            let drain = async {
                let mut texts = Vec::new();
                while let Some(event) = events.recv().await {
                    if let Some(text) = event["item"]["text"].as_str() {
                        texts.push(text.to_owned());
                    }
                }
                texts
            };
            let (result, texts) = tokio::join!(stream, drain);
            assert_eq!(result?, (HistoryCoverage::Complete, true));
            assert_eq!(texts, ["prompt", "new answer"]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn omp_snapshot_reconciles_only_unobserved_running_children() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("session.jsonl");
        fs::write(&path, omp_background_session("parent", json!([
            {"id":"gone","agent":"worker","status":"pending","index":0},
            {"id":"active","agent":"worker","status":"running","index":1},
            {"id":"finished","agent":"worker","status":"pending","index":2}
        ]), json!([{"type":"task","jobId":"finished","agentId":"finished","status":"completed"}]))).await?;
        let mut snapshot = OmpSnapshot::open(&path).await?.unwrap();
        snapshot.active_ids = Some(HashSet::from(["active".into()]));
        let (sink, mut events) = EventSink::channel(1, tokio_util::sync::CancellationToken::new());
        let stream = async move { snapshot.stream("omp", None, &sink).await };
        let drain = async {
            let mut children = json!({});
            while let Some(event) = events.recv().await {
                if event["type"] == "provider_subagent" {
                    let child = &event["event"];
                    children[child["id"].as_str().unwrap()] = child.clone();
                }
            }
            children
        };
        let (result, children) = tokio::join!(stream, drain);
        assert_eq!(result?, (HistoryCoverage::Complete, false));
        assert_eq!(children["gone"]["status"], "canceled");
        assert_eq!(children["gone"]["runUnobserved"], true);
        assert_eq!(children["active"]["status"], "running");
        assert_eq!(children["finished"]["status"], "completed");
        Ok(())
    }

    #[tokio::test]
    async fn omp_stream_matches_materialized_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("parent.jsonl");
        // Every child locator is unreadable as a file: neither replay may open it.
        for child in ["child-a", "child-b", "reused"] {
            fs::create_dir_all(path.with_extension("").join(format!("{child}.jsonl")))
                .await
                .unwrap();
        }
        let header = json!({"type":"session","id":"parent","cwd":"/work",
            "timestamp":"2026-01-01T00:00:00.000Z"});
        let message = |id: &str, parent: &str, message: Value| {
            json!({"type":"message","id":id,"parentId":parent,
                "timestamp":"2026-01-01T00:00:01.000Z","message":message})
        };
        let valid_todo = json!({"role":"toolResult","toolName":"todo","toolCallId":"todo",
            "details":{"phases":[{"name":"work","tasks":[
                {"content":"first","status":"completed"},
                {"content":"next","status":"in_progress"},
                {"content":"blocked","status":"blocked","blocker":"dependency"},
                {"content":"gone","status":"abandoned"}]}]}});
        let todo_prefix = lines(&[header.clone(), message("todo", "", valid_todo.clone())]);
        let rich = lines(&[
            header.clone(),
            message("u", "", json!({"role":"user","content":text("prompt")})),
            message(
                "a",
                "u",
                json!({"role":"assistant","responseId":"response",
                "content":[{"type":"thinking","thinking":"reason"},
                    {"type":"text","text":"answer"},
                    {"type":"toolCall","id":"shell","name":"bash","arguments":{"command":"pwd"}}]}),
            ),
            message(
                "r",
                "a",
                json!({"role":"toolResult","toolName":"bash","toolCallId":"shell",
                "content":text("/work")}),
            ),
            json!({"type":"compaction","id":"compact","parentId":"r","tokensBefore":123,
                "timestamp":1767225602000i64}),
            message(
                "developer",
                "compact",
                json!({"role":"developer",
                "content":text("<system-reminder>hidden</system-reminder>")}),
            ),
            message(
                "unknown",
                "developer",
                json!({"role":"unknown","content":"visible fallback"}),
            ),
            json!({"type":"custom_message","id":"custom","parentId":"unknown","content":"custom text"}),
        ]);
        let children = omp_session(
            "parent",
            &[("child-a", "reviewer"), ("child-b", "scout")],
            "parent text",
        );
        let progress = json!([{"id":"child-a","agent":"scout","status":"pending"},
            {"id":"child-b","agent":"worker","status":"running"}]);
        let jobs = json!([{"type":"task","id":"child-a","agentId":"child-a","status":"completed"},
            {"type":"task","id":"child-b","agentId":"child-b","status":"failed"}]);
        let mut cases: Vec<(Vec<u8>, Option<&str>)> = vec![
            (Vec::new(), None),
            (b"{}\n".to_vec(), None),
            (rewound_session().into_bytes(), None),
            (rewound_session().into_bytes(), Some("a2")),
            (rewound_session().into_bytes(), Some("missing")),
            (rich.clone().into_bytes(), None),
            (rich.trim_end().as_bytes().to_vec(), Some("")),
            (rich.replace('\n', "\r\n").into_bytes(), None),
            (("{\"type\":\"title\",\"v\":1,\"title\":\"preamble\",\"updatedAt\":\"2026-01-01\",\"pad\":\"\"}\n \t\n".to_owned() + &rich).into_bytes(), None),
            (children.clone().into_bytes(), None),
            ((children.clone() + &lines(&[
                message("todo", "r1", valid_todo),
            ])).into_bytes(), None),
            ((children.clone() + &lines(&[
                json!({"type":"message","id":"r2","parentId":"r1","timestamp":1767225609000i64,
                    "message":{"role":"toolResult","toolName":"other","toolCallId":"task-1","content":[]}}),
                json!({"type":"message","id":"r3","parentId":"r2","timestamp":"not a date",
                    "message":{"role":"toolResult","toolName":"task","toolCallId":"task-1","content":[]}}),
            ])).into_bytes(), None),
            (omp_background_session("parent", progress.clone(), jobs.clone()).into_bytes(), None),
            (omp_wait_session("parent", progress, jobs).into_bytes(), None),
            (todo_prefix.clone().into_bytes(), None),
            ((todo_prefix.clone() + &lines(&[
                message("invalid", "todo", json!({"role":"toolResult","toolName":"todo",
                    "details":{"phases":[{"name":"bad","tasks":[{"content":"bad","status":"unknown"}]}]}})),
            ])).into_bytes(), None),
            ((todo_prefix + &lines(&[
                message("empty", "todo", json!({"role":"toolResult","toolName":"todo",
                    "details":{"phases":[]}})),
            ])).into_bytes(), None),
        ];
        for entries in [
            vec![
                header.clone(),
                message(
                    "x",
                    "absent",
                    json!({"role":"user","content":"missing ancestor"}),
                ),
            ],
            vec![
                header.clone(),
                message("x", "y", json!({"role":"user","content":"cycle x"})),
                message(
                    "y",
                    "x",
                    json!({"role":"assistant","content":text("cycle y")}),
                ),
            ],
            vec![
                header.clone(),
                message("x", "", json!({"role":"user","content":"old duplicate"})),
                message("x", "", json!({"role":"user","content":"last duplicate"})),
            ],
            vec![
                header.clone(),
                message("", "", json!({"role":"user","content":"empty id"})),
            ],
            vec![message(
                "x",
                "",
                json!({"role":"user","content":"missing descriptor"}),
            )],
        ] {
            cases.push((lines(&entries).into_bytes(), None));
        }
        for suffix in [
            b"{\"type\":\"message\"".as_slice(),
            b"\xff\n".as_slice(),
            b"{\"id\":\"invalid-utf8\",\"parentId\":\"custom\",\"message\":{\"role\":\"user\",\"content\":\"\xff\"}}\n".as_slice(),
            b"{\"type\":\"message\",\"message\":{}}\n".as_slice(),
        ] {
            let mut bytes = rich.as_bytes().to_vec();
            bytes.extend_from_slice(suffix);
            cases.push((bytes, None));
        }
        // Reused IDs, terminal-before-spawn ordering and results/progress
        // precedence all use the same incremental collector.
        cases.push((lines(&[
            header,
            message("first", "", json!({"role":"assistant","content":[
                {"type":"toolCall","id":"first","name":"task","arguments":{"agent":"worker"}}]})),
            message("spawn", "first", json!({"role":"toolResult","toolName":"task","toolCallId":"first",
                "details":{"progress":[{"id":"reused","status":"pending"}]}})),
            json!({"type":"custom_message","id":"delivery","parentId":"spawn","customType":"async-result",
                "details":{"jobs":[{"type":"task","agentId":"reused","status":"completed"}]}}),
            message("second", "delivery", json!({"role":"assistant","content":[
                {"type":"toolCall","id":"second","name":"task","arguments":{"agent":"reviewer"}}]})),
            message("respawn", "second", json!({"role":"toolResult","toolName":"task","toolCallId":"second",
                "details":{"results":[{"id":"reused","status":"failed"}],
                    "progress":[{"id":"reused","status":"pending"}]}})),
        ]).into_bytes(), None));
        let metadata = json!({"bridgedTools":[]});
        for (index, (bytes, branch)) in cases.into_iter().enumerate() {
            fs::write(&path, bytes).await.unwrap();
            let expected = load_with_metadata("omp", "custom-omp", &path, branch, &metadata, None)
                .await
                .unwrap();
            // Capacity one exercises backpressure without retaining replay in the producer.
            let (sink, mut receiver) =
                EventSink::channel(1, tokio_util::sync::CancellationToken::new());
            let collect = async move {
                let mut events = Vec::new();
                while let Some(event) = receiver.recv().await {
                    events.push(event);
                }
                events
            };
            let (result, events) = tokio::join!(
                stream_omp("custom-omp", &path, branch, &metadata, None, true, sink),
                collect,
            );
            let (coverage, childless) = result.unwrap();
            assert_eq!(events, expected.events, "case {index}, branch {branch:?}");
            assert_eq!(
                coverage == HistoryCoverage::Complete,
                expected.complete,
                "case {index}"
            );
            assert_eq!(
                childless,
                expected.subagent_events().next().is_none(),
                "case {index}"
            );
        }
        let missing = directory.path().join("missing.jsonl");
        let (sink, mut receiver) =
            EventSink::channel(1, tokio_util::sync::CancellationToken::new());
        assert_eq!(
            stream_omp("omp", &missing, None, &Value::Null, None, true, sink)
                .await
                .unwrap(),
            (HistoryCoverage::Unverified, true),
        );
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test]
    async fn worker_usage_excludes_unrelated_files_and_abandoned_calls() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent.jsonl");
        fs::write(&parent, "").await.unwrap();
        let root = parent.with_extension("");
        fs::create_dir(&root).await.unwrap();
        let worker = root.join("review.jsonl");
        let mut records = branched_session();
        for (index, tokens) in [(2, 900), (3, 30)] {
            records[index]["timestamp"] = json!("2026-01-01T00:00:04.000Z");
            records[index]["message"] = json!({"role":"assistant","provider":"p","model":"m",
                "usage":{"totalTokens":tokens}});
        }
        fs::write(&worker, lines(&records)).await.unwrap();
        let mut bytes = 8192;
        let result = omp_worker_usage(&parent, &worker, &mut bytes)
            .await
            .unwrap();
        assert_eq!(result["models"]["p/m"], 30);
        assert_eq!(result["durationMs"], 4000);
        let outside = dir.path().join("other.jsonl");
        fs::copy(&worker, &outside).await.unwrap();
        assert!(
            omp_worker_usage(&parent, &outside, &mut bytes)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn omp_progress_history_preserves_children_and_async_outcomes() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        let explicit = directory.path().join("explicit.jsonl");
        fs::write(&parent, omp_background_session("parent", json!([
            {"id":"Exact.Child","agent":"scout","status":"pending","index":0,"description":"Trace retries"},
            {"id":"failed-child","agent":"reviewer","status":"running","index":1,"sessionFile":explicit,"description":"Check backoff"},
            {"id":"still-running","agent":"worker","status":"queued","index":2},
            {"id":"aborted-child","agent":"worker","status":"pending","index":3}
        ]), json!([
            {"type":"task","jobId":"Exact.Child","agentId":"Exact.Child","status":"completed"},
            {"type":"task","jobId":"failed-child","agentId":"failed-child","status":"failed"},
            {"type":"task","jobId":"aborted-child","agentId":"aborted-child","status":"canceled"},
            {"type":"bash","jobId":"still-running","status":"completed"},
            {"type":"task","jobId":"unknown","status":"completed"}
        ]))).await.unwrap();
        // Directories at every locator prove descriptor recovery reads no child body.
        for path in [
            parent.with_extension("").join("Exact.Child.jsonl"),
            explicit.clone(),
            parent.with_extension("").join("still-running.jsonl"),
            parent.with_extension("").join("aborted-child.jsonl"),
        ] {
            fs::create_dir_all(path).await.unwrap();
        }
        let history = load_live("omp", "custom-omp", &parent, None, &Value::Null, None)
            .await
            .unwrap();
        let children: Vec<_> = history.subagent_events().collect();
        assert_eq!(children.len(), 4);
        for (child, (id, title, status)) in children.iter().zip([
            ("Exact.Child", "scout", "completed"),
            ("failed-child", "reviewer", "failed"),
            ("still-running", "worker", "running"),
            ("aborted-child", "worker", "canceled"),
        ]) {
            assert_eq!(child["id"], id);
            assert_eq!(child["title"], title);
            assert_eq!(child["status"], status);
            assert_eq!(child["toolCallId"], "task-1");
            assert_eq!(child["type"], "upsert");
        }
        assert_eq!(
            children[0]["source"]["path"],
            json!(parent.with_extension("").join("Exact.Child.jsonl"))
        );
        assert_eq!(children[1]["source"]["path"], json!(explicit));
        assert_eq!(children[0]["description"], "Trace retries");
        assert_eq!(children[1]["description"], "Check backoff");
        let card = history
            .timeline()
            .rev()
            .find(|item| item["callId"] == "task-1")
            .unwrap();
        assert_eq!(card["detail"]["description"], "Trace retries");
    }

    #[tokio::test]
    async fn omp_task_wait_history_restores_terminal_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        fs::write(
            &parent,
            omp_wait_session(
                "parent",
                json!([
                    {"id":"done","status":"pending"},{"id":"bad","status":"pending"},
                    {"id":"stopped","status":"pending"},{"id":"active","status":"pending"}
                ]),
                json!([
                    {"type":"task","id":"done","status":"completed"},
                    {"type":"task","id":"bad","status":"failed"},
                    {"type":"task","id":"stopped","status":"canceled"},
                    {"type":"task","id":"unknown","status":"completed"},
                    {"type":"bash","id":"active","status":"completed"},
                    {"type":"task","id":"active","status":"pending"},
                    {"type":"task","id":"active","status":"running"},
                    {"type":"task","id":"active","status":"unknown"}
                ]),
            ),
        )
        .await
        .unwrap();
        let history = load_live("omp", "omp", &parent, None, &Value::Null, None)
            .await
            .unwrap();
        let children: Vec<_> = history
            .subagent_events()
            .map(|e| (e["id"].as_str().unwrap(), e["status"].as_str().unwrap()))
            .collect();
        assert_eq!(
            children,
            [
                ("done", "completed"),
                ("bad", "failed"),
                ("stopped", "canceled"),
                ("active", "running")
            ]
        );
    }

    #[tokio::test]
    async fn omp_progress_child_without_source_replays_nested_outcomes() {
        for wait in [false, true] {
            let session = if wait {
                omp_wait_session
            } else {
                omp_background_session
            };
            let directory = tempfile::tempdir().unwrap();
            let parent = directory.path().join("parent.jsonl");
            let child = parent.with_extension("").join("child.jsonl");
            fs::create_dir_all(child.parent().unwrap()).await.unwrap();
            fs::write(
                &parent,
                omp_background_session(
                    "parent",
                    json!([
                        {"id":"child","agent":"scout","status":"pending"},
                        {"id":"sibling","agent":"worker","status":"pending"}
                    ]),
                    json!([]),
                ),
            )
            .await
            .unwrap();
            fs::create_dir_all(parent.with_extension("").join("sibling.jsonl"))
                .await
                .unwrap();
            fs::write(
                &child,
                session(
                    "child",
                    json!([
                        {"id":"nested-ok","agent":"scout","status":"pending"},
                        {"id":"nested-failed","agent":"worker","status":"pending"}
                    ]),
                    json!([
                        {"type":"task","id":"nested-ok","status":"completed"},
                        {"type":"task","id":"nested-failed","status":"failed"}
                    ]),
                ),
            )
            .await
            .unwrap();
            let events = child_history("omp", "omp", &request("child", &parent, Value::Null), None)
                .await
                .unwrap();
            assert_eq!(events[0]["event"]["title"], "scout");
            let rows: Vec<_> = events
                .iter()
                .filter(|e| e["event"]["type"] == "timeline")
                .collect();
            assert!(
                rows.iter()
                    .any(|e| e["event"]["item"]["text"] == "child body")
            );
            assert!(
                rows.iter()
                    .all(|e| e["event"]["id"] == "child" && e["event"]["historyComplete"] == true)
            );
            let nested: Vec<_> = events
                .iter()
                .filter(|e| e["event"]["parentSubagentId"] == "child")
                .collect();
            assert_eq!(nested.len(), 2);
            assert_eq!(nested[0]["event"]["id"], "nested-ok");
            assert_eq!(nested[0]["event"]["status"], "completed");
            assert_eq!(nested[1]["event"]["id"], "nested-failed");
            assert_eq!(nested[1]["event"]["status"], "failed");
            assert_eq!(
                nested[1]["event"]["source"]["path"],
                json!(child.with_extension("").join("nested-failed.jsonl"))
            );
        }
    }

    #[test]
    fn omp_task_history_rejects_text_claims_and_unrelated_identities() {
        let call = |id: &str| {
            json!({"role":"assistant","content":[
            {"type":"toolCall","name":"task","id":id,"arguments":{"agent":"worker"}}]})
        };
        let result = |call: &str, child: &str, agent: &str| {
            json!({"role":"toolResult","toolName":"task",
            "toolCallId":call,"details":{"results":[],"progress":[{"id":child,"agent":agent,"status":"pending"}]}})
        };
        let messages = [
            call("task-1"),
            result("task-1", "known", "scout"),
            json!({"role":"user","customType":"async-result",
                "content":"<task-result id=\"known\" status=\"failed\">",
                "details":{"jobs":[{"type":"task","agentId":"known","status":"failed"}],
                    "progress":[{"id":"invented","status":"completed"}]}}),
            json!({"role":"custom","customType":"async-result",
                "content":"<task-result id=\"known\" status=\"failed\">",
                "details":{"jobs":[{"type":"task","agentId":"unrelated","status":"completed"}]}}),
            json!({"role":"toolResult","toolName":"bash",
                "details":{"jobs":[{"type":"task","id":"known","status":"completed"}]}}),
            json!({"role":"toolResult","toolName":"wait",
                "content":text("<task-result id=\"known\" status=\"completed\">"),
                "details":{"jobs":[{"type":"task","id":"unrelated","status":"completed"}]}}),
            result("unknown-call", "invented", "wrong"),
        ];
        let children = subagent_transcripts(&messages, Path::new("/tmp/parent.jsonl"));
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, "known");
        assert_eq!(children[0].title, "scout");
        assert_eq!(children[0].tool_call, "task-1");
        assert_eq!(children[0].status, "running");
    }

    #[test]
    fn omp_task_history_does_not_apply_earlier_completion_to_later_spawn() {
        let call = |id: &str| {
            json!({"role":"assistant","content":[
            {"type":"toolCall","name":"task","id":id,"arguments":{"agent":"worker"}}]})
        };
        let result = |id: &str| {
            json!({"role":"toolResult","toolName":"task","toolCallId":id,
            "details":{"results":[],"progress":[{"id":"reused","status":"pending"}]}})
        };
        for delivery in [
            json!({"role":"custom","customType":"async-result",
                "details":{"jobs":[{"type":"task","agentId":"reused","status":"completed"}]}}),
            json!({"role":"toolResult","toolName":"wait",
                "details":{"jobs":[{"type":"task","id":"reused","status":"completed"}]}}),
        ] {
            let messages = [
                delivery.clone(),
                call("first"),
                result("first"),
                delivery,
                call("second"),
                result("second"),
            ];
            let children = subagent_transcripts(&messages, Path::new("/tmp/parent.jsonl"));
            assert_eq!(children.len(), 1);
            assert_eq!(children[0].status, "running");
            assert_eq!(children[0].tool_call, "second");
        }
    }

    #[test]
    fn omp_task_history_restores_generated_labels_without_reassigning_children() {
        let mut replay = OmpReplay::new("omp", None, false, false, None);
        let path = Path::new("/tmp/parent.jsonl");
        let mut message =
            |message| replay.entry("omp", path, json!({"type":"message","message":message}));
        message(json!({"role":"assistant","content":[
            {"type":"toolCall","id":"spawn","name":"task","arguments":{"task":"Review the patch carefully"}}]}));
        let queued = message(
            json!({"role":"toolResult","toolCallId":"spawn","toolName":"task",
            "content":text("queued"),"details":{"async":{"type":"task","jobId":"a","state":"running"},
            "results":[{"id":"b","index":1,"description":"Run tests"}],
            "progress":[{"id":"a","index":0,"status":"running"},{"id":"b","index":1,"description":"stale"}]}}),
        );
        assert_eq!(
            queued[0]["item"]["detail"]["description"],
            "Review the patch carefully"
        );
        let job = |owner: &str, index: u64| {
            json!({"type":"custom","customType":"job_result",
            "data":{"toolCallId":owner,"toolName":"task","result":{"details":{
                "async":{"type":"task","jobId":"a","state":"completed"},
                "progress":[{"id":"a","index":index,"status":"completed","description":"Review patch"}]}}}})
        };
        assert!(replay.entry("omp", path, job("old", 0)).is_empty());
        assert!(replay.entry("omp", path, job("spawn", 1)).is_empty());
        let updated = replay.entry("omp", path, job("spawn", 0));
        let detail = &updated[0]["item"]["detail"];
        assert_eq!(detail["description"], "Review patch");
        assert_eq!(detail["log"], "Review the patch carefully\nqueued");
        let children = replay.finish("omp").collect::<Vec<_>>();
        assert_eq!(children[0]["event"]["id"], "b");
        assert_eq!(children[0]["event"]["description"], "Run tests");
        assert_eq!(children[1]["event"]["id"], "a");
        assert_eq!(children[1]["event"]["description"], "Review patch");
    }

    #[test]
    fn omp_task_history_recovers_settled_children_in_either_journal_order() {
        let path = Path::new("/tmp/parent.jsonl");
        let result = json!({"type":"message","message":{"role":"toolResult","toolCallId":"spawn",
            "toolName":"task","content":text("queued"),"details":{
                "async":{"type":"task","state":"running","jobId":"a"},
                "progress":[{"id":"a","index":0,"status":"pending"},
                    {"id":"b","index":1,"status":"pending"},
                    {"id":"c","index":2,"status":"aborted"}]}}});
        let job = json!({"type":"custom","customType":"job_result","data":{
            "toolCallId":"spawn","toolName":"task","result":{"details":{
                "async":{"type":"task","state":"failed","jobId":"a"},
                "progress":[{"id":"a","index":0,"status":"completed","description":"Review patch"},
                    {"id":"b","index":1,"status":"failed"},
                    {"id":"c","index":2,"status":"completed"},
                    {"id":"unknown","index":3,"status":"completed"}]}}}});
        for (first, second) in [(&job, &result), (&result, &job)] {
            let mut replay = OmpReplay::new("omp", None, false, false, None);
            replay.entry("omp", path, json!({"type":"message","message":{"role":"assistant","content":[
                {"type":"toolCall","id":"spawn","name":"task","arguments":{"task":"Review changes"}}]}}));
            replay.entry("omp", path, first.clone());
            let card = replay.entry("omp", path, second.clone()).pop().unwrap();
            assert_eq!(card["item"]["detail"]["description"], "Review patch");
            let children = replay.finish("omp").collect::<Vec<_>>();
            assert_eq!(children.len(), 3);
            assert_eq!(children[0]["event"]["description"], "Review patch");
            assert_eq!(children[0]["event"]["status"], "completed");
            assert_eq!(children[1]["event"]["status"], "failed");
            assert_eq!(children[2]["event"]["status"], "canceled");
        }
    }

    #[test]
    fn omp_terminal_results_remain_supported() {
        let messages = [
            json!({"role":"assistant","content":[
                {"type":"toolCall","name":"task","id":"modern","arguments":{"agent":"worker"}}]}),
            json!({"role":"toolResult","toolName":"task","toolCallId":"modern","details":{"results":[
                {"id":"done"},{"id":"bad","exitCode":1},{"id":"stopped","aborted":true}],
                "progress":[{"id":"done","status":"pending"}]}}),
        ];
        let mut interrupted = messages.clone();
        interrupted[1]["isError"] = json!(true);
        interrupted[1]["details"]["results"][2]["error"] = json!("Interrupted by user");
        let restored = subagent_transcripts(&interrupted, Path::new("/tmp/parent.jsonl"));
        assert_eq!(restored[2].status, "canceled");
        let children = subagent_transcripts(&messages, Path::new("/tmp/parent.jsonl"));
        assert_eq!(children.len(), 3);
        assert_eq!(children[0].path, Path::new("/tmp/parent/done.jsonl"));
        assert_eq!(children[0].title, "worker");
        assert_eq!(
            children.iter().map(|c| c.status).collect::<Vec<_>>(),
            ["completed", "failed", "canceled"]
        );
    }

    fn omp_child_init(id: &str, parent: Option<&str>, context: Option<&str>) -> Value {
        let mut init = json!({
            "type":"session_init","id":id,"parentId":parent,
            "timestamp":"2026-01-01T00:00:00.500Z","runtime":{"version":"19.5.1"},
            "task":"delegate","systemPrompt":["private base prompt"],"tools":["private tool"]
        });
        if let Some(context) = context {
            init["context"] = json!(context);
        }
        init
    }

    fn child_rows(events: &[Value]) -> impl Iterator<Item = &Value> {
        events
            .iter()
            .map(|e| &e["event"])
            .filter(|e| e["type"] == "timeline")
    }

    fn request(child: &str, parent: &Path, source: Value) -> SubagentHistoryRequest {
        SubagentHistoryRequest {
            persistence: json!({"sessionId":"parent","nativeHandle":parent}),
            config: json!({"cwd":"/work"}),
            child_id: child.into(),
            source,
            status: json!("completed"),
            replay: crate::providers::api::SubagentReplay::new(
                "replay".into(),
                tokio::sync::watch::channel(None).1,
            ),
        }
    }

    #[tokio::test]
    async fn omp_parent_history_announces_children_without_reading_their_transcripts() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        fs::write(
            &parent,
            omp_session(
                "parent",
                &[("child-a", "reviewer"), ("child-b", "scout")],
                "parent text",
            ),
        )
        .await
        .unwrap();
        let children = directory.path().join("parent");
        // An unreadable sibling fails any read of it: parent recovery must not touch it.
        fs::create_dir_all(children.join("child-a.jsonl"))
            .await
            .unwrap();
        fs::create_dir_all(children.join("child-b.jsonl"))
            .await
            .unwrap();
        let history = load_live("omp", "omp", &parent, None, &Value::Null, None)
            .await
            .unwrap();
        assert!(history.complete);
        assert!(history.timeline().any(|item| item["text"] == "parent text"));
        let descriptors: Vec<_> = history.subagent_events().collect();
        assert!(
            descriptors.iter().all(|e| e["type"] == "upsert"),
            "{descriptors:?}"
        );
        let ids: Vec<_> = descriptors
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["child-a", "child-b"]);
        assert_eq!(descriptors[0]["title"], "reviewer");
        assert_eq!(descriptors[0]["status"], "completed");
        assert_eq!(descriptors[0]["toolCallId"], "task-1");
        assert_eq!(descriptors[0]["timestamp"], "2026-01-01T00:00:03.000Z");
        assert_eq!(
            descriptors[0]["source"]["path"],
            json!(children.join("child-a.jsonl"))
        );
    }

    #[tokio::test]
    async fn opened_omp_child_replays_only_its_transcript_and_announces_grandchildren() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        fs::write(
            &parent,
            omp_session(
                "parent",
                &[("child-a", "reviewer"), ("child-b", "scout")],
                "parent text",
            ),
        )
        .await
        .unwrap();
        let children = directory.path().join("parent");
        fs::create_dir_all(children.join("child-b.jsonl"))
            .await
            .unwrap();
        let path = children.join("child-a.jsonl");
        let grand = children.join("child-a").join("grand.jsonl");
        // The child can open before its grandchild's body is readable.
        fs::create_dir_all(&grand).await.unwrap();
        let context = "Use **these inputs**.\n\n  Preserve indentation.";
        fs::write(
            &path,
            lines(&[
                json!({"type":"session","version":3,"id":"child-a","cwd":"/work","parentSession":parent}),
                json!({"type":"model_change","id":"m0","parentId":null,"model":"anthropic/claude"}),
                omp_child_init("init", Some("m0"), Some(context)),
                json!({"type":"message","id":"u1","parentId":"init",
                    "message":{"role":"user","content":text("delegate")}}),
                json!({"type":"message","id":"a1","parentId":"u1",
                    "message":{"role":"assistant","content":[{"type":"text","text":"child text"},
                    {"type":"toolCall","id":"task-1","name":"task","arguments":{"agent":"digger"}}]}}),
                json!({"type":"message","id":"r1","parentId":"a1",
                    "message":{"role":"toolResult","toolCallId":"task-1","toolName":"task",
                    "content":text("done"),"details":{"results":[{"id":"grand","agent":"digger"}]}}}),
                omp_child_init("other-init", Some("m0"), Some("abandoned branch context")),
                usage_entry("usage", "other-init", Some(json!("r1"))),
            ]),
        )
        .await
        .unwrap();
        let history = load_live("omp", "omp", &parent, None, &Value::Null, None)
            .await
            .unwrap();
        assert!(history.subagent_events().all(|e| e["type"] != "timeline"));
        let standalone = load_live("omp", "omp", &path, None, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(
            standalone.timeline().next().unwrap()["type"],
            "user_message"
        );
        let source = history.subagent_events().next().unwrap()["source"].clone();
        let mut grand_source = Value::Null;
        for source in [source, Value::Null] {
            let events = child_history("omp", "omp", &request("child-a", &parent, source), None)
                .await
                .unwrap();
            assert_eq!(
                events[0]["event"],
                json!({"type":"upsert","id":"child-a","title":"reviewer · claude (anthropic)"})
            );
            let rows: Vec<_> = child_rows(&events).collect();
            assert_eq!(rows[0]["item"]["name"], "shared_context");
            assert_eq!(
                rows[0]["item"]["detail"],
                json!({"type":"plain_text","text":context})
            );
            assert_eq!(rows[0]["timestamp"], "2026-01-01T00:00:00.500Z");
            assert_eq!(
                rows.iter()
                    .filter(|row| row["item"]["type"] == "user_message")
                    .map(|row| row["item"]["text"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["delegate"],
                "session_init.task is already a native message"
            );
            assert_eq!(rows[2]["item"]["text"], "child text");
            assert!(
                rows.iter()
                    .all(|row| row["id"] == "child-a" && row["historyComplete"] == true)
            );
            let replay = serde_json::to_string(&events).unwrap();
            for hidden in [
                "parent text",
                "private base prompt",
                "private tool",
                "abandoned branch context",
            ] {
                assert!(!replay.contains(hidden));
            }
            let nested: Vec<_> = events
                .iter()
                .filter(|e| e["event"]["type"] == "upsert")
                .skip(1)
                .collect();
            assert_eq!(nested.len(), 1);
            assert_eq!(nested[0]["event"]["id"], "grand");
            assert_eq!(nested[0]["event"]["parentSubagentId"], "child-a");
            assert_eq!(nested[0]["event"]["source"]["path"], json!(grand));
            grand_source = nested[0]["event"]["source"].clone();
        }
        fs::remove_dir(&grand).await.unwrap();
        fs::write(
            &grand,
            lines(&[
                json!({"type":"session","version":3,"id":"grand","cwd":"/work","parentSession":path}),
                omp_child_init("init", None, Some("grandchild context")),
                json!({"type":"message","id":"u1","parentId":"init",
                    "message":{"role":"user","content":text("delegate")}}),
            ]),
        )
        .await
        .unwrap();
        let events = child_history("omp", "omp", &request("grand", &parent, grand_source), None)
            .await
            .unwrap();
        let rows: Vec<_> = child_rows(&events).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["item"]["detail"]["text"], "grandchild context");
        assert_eq!(rows[1]["item"]["text"], "delegate");
        assert!(rows.iter().all(|row| row["id"] == "grand"));
        let sibling = child_history(
            "omp",
            "omp",
            &request("child-b", &parent, Value::Null),
            None,
        )
        .await;
        assert!(sibling.unwrap_err().to_string().contains("unavailable"));
        fs::remove_file(children.join("child-a.jsonl"))
            .await
            .unwrap();
        let missing = child_history(
            "omp",
            "omp",
            &request("child-a", &parent, Value::Null),
            None,
        )
        .await;
        assert!(
            missing.unwrap_err().to_string().contains("unavailable"),
            "a missing body is never an empty replay"
        );
        let unknown = child_history(
            "omp",
            "omp",
            &request("stranger", &parent, Value::Null),
            None,
        )
        .await;
        assert!(unknown.is_err());
    }

    #[tokio::test]
    async fn omp_child_shared_context_ignores_repeated_empty_and_missing_inits() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        let path = directory.path().join("child.jsonl");
        let request = request("child", &parent, json!({"path":path}));
        let mut entries = vec![
            json!({"type":"session","version":3,"id":"child","cwd":"/work"}),
            omp_child_init("missing", None, None),
            omp_child_init("blank", Some("missing"), Some(" \t\n")),
            omp_child_init("empty", Some("blank"), Some("")),
            json!({"type":"message","id":"u1","parentId":"empty",
                "message":{"role":"user","content":text("delegate")}}),
        ];
        fs::write(&path, lines(&entries)).await.unwrap();
        let events = child_history("omp", "omp", &request, None).await.unwrap();
        let rows: Vec<_> = child_rows(&events).collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["item"]["text"], "delegate");

        entries.insert(4, omp_child_init("init", Some("empty"), Some("one brief")));
        entries[5]["parentId"] = json!("init");
        fs::write(&path, lines(&entries)).await.unwrap();
        let events = child_history("omp", "omp", &request, None).await.unwrap();
        let init = child_rows(&events).next().unwrap();
        assert_eq!(init["item"]["detail"]["text"], "one brief");

        let mut updated = omp_child_init("update", Some("u1"), Some("one brief"));
        updated["timestamp"] = json!("2026-01-01T00:00:05.000Z");
        entries.extend([
            updated,
            omp_child_init("later-blank", Some("update"), Some("\n")),
            omp_child_init("later-missing", Some("later-blank"), None),
        ]);
        fs::write(&path, lines(&entries)).await.unwrap();
        let events = child_history("omp", "omp", &request, None).await.unwrap();
        let rows: Vec<_> = child_rows(&events).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0], init,
            "a prompt refresh keeps the original context row"
        );
        assert_eq!(rows[1]["item"]["text"], "delegate");

        entries.push(usage_entry("cleared", "later-missing", Some(Value::Null)));
        fs::write(&path, lines(&entries)).await.unwrap();
        let events = child_history("omp", "omp", &request, None).await.unwrap();
        assert!(child_rows(&events).next().is_none());
    }

    #[tokio::test]
    async fn pi_parent_attaches_child_file_and_opened_child_reads_it() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        let child = directory.path().join("reviewer.jsonl");
        let output = format!("Output file: {}", child.display());
        fs::write(&parent, lines(&[
            json!({"type":"session","id":"parent","cwd":"/work","timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"message","id":"u1","parentId":null,"message":{"role":"user","content":text("delegate")}}),
            json!({"type":"message","id":"a1","parentId":"u1","message":{"role":"assistant","content":[
                {"type":"toolCall","id":"spawn","name":"subagent","arguments":{"subagent_type":"reviewer","prompt":"Review"}}]}}),
            json!({"type":"message","id":"r1","parentId":"a1","message":{"role":"toolResult","toolCallId":"spawn",
                "toolName":"subagent","content":text(&output),"details":{"agentId":"native-child","status":"completed"}}}),
        ])).await.unwrap();
        let body = lines(&[
            json!({"type":"message","timestamp":"2026-01-01T00:00:05.000Z","message":{"role":"assistant","content":text("child text")}}),
        ]);
        fs::write(&child, &body).await.unwrap();
        let history = load_live("pi", "pi", &parent, None, &Value::Null, None)
            .await
            .unwrap();
        assert!(
            history.subagent_events().all(|e| e["type"] != "timeline"),
            "parent recovery never replays the child file"
        );
        let source = history
            .subagent_events()
            .find(|e| e["id"] == "spawn" && e["source"].is_object())
            .expect("child file attached")["source"]
            .clone();
        assert_eq!(source, json!({"file":child}));
        for source in [source, Value::Null] {
            let events = child_history("pi", "pi", &request("spawn", &parent, source), None)
                .await
                .unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["event"]["item"]["text"], "child text");
            assert_eq!(events[0]["event"]["historyComplete"], true);
            assert_eq!(events[0]["event"]["timestamp"], "2026-01-01T00:00:05.000Z");
        }
        fs::write(&child, body + "{\"type\":\"message\"")
            .await
            .unwrap();
        let torn = child_history(
            "pi",
            "pi",
            &request("spawn", &parent, json!({"file":child})),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            torn[0]["event"]["historyComplete"], false,
            "a torn tail is not complete"
        );
        fs::remove_file(&child).await.unwrap();
        let missing = child_history(
            "pi",
            "pi",
            &request("spawn", &parent, json!({"file":child})),
            None,
        )
        .await;
        assert!(missing.unwrap_err().to_string().contains("unavailable"));
    }

    #[test]
    fn omp_request_empty_child_messages_match_replay_by_native_id() {
        use crate::agent::timeline::{SubagentReplay, SubagentStore};

        let mut live = Mapper::new("omp", "omp");
        let mut replay = Mapper::new("omp", "omp").native_ids();
        let mut store = SubagentStore::default();
        let mut history = Vec::new();
        for stamp in [1000, 2000] {
            let message = json!({"role":"assistant","timestamp":stamp,"content":[],
                "stopReason":"aborted","usage":{"output":0}});
            if stamp == 2000 {
                let events = live.map(&json!({"type":"subagent_event","payload":{"id":"child",
                    "event":{"type":"message_end","message":message}}}));
                store.apply("parent", "omp", &events[0]["event"]).unwrap();
            }
            let mut events = replay.replay_message(&message, None);
            history.push(subagent_row(
                "omp",
                "child",
                events[0]["item"].take(),
                None,
                HistoryCoverage::Complete,
            ));
        }
        store
            .replay_history(
                None,
                "parent",
                history.into_iter().map(Ok),
                SubagentReplay::Child {
                    id: "child",
                    authoritative: false,
                },
            )
            .unwrap();
        let page = store.fetch_timeline("parent", "child", &json!({})).unwrap();
        let rows = page["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0]["item"]["messageId"], rows[1]["item"]["messageId"]);
        assert!(
            rows.iter()
                .all(|row| row["item"]["ompRequest"]["outputTokens"] == 0)
        );
    }

    #[tokio::test]
    async fn omp_live_child_rows_and_file_replay_share_native_ids() {
        use crate::agent::timeline::{SubagentReplay, SubagentStore};

        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent.jsonl");
        let path = directory.path().join("parent").join("child-a.jsonl");
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        let message = |text_value: &str, stamp: u64| json!({"role":"assistant","content":text(text_value),"timestamp":stamp});
        fs::write(&path, lines(&[
            json!({"type":"session","id":"child-a","cwd":"/work","timestamp":"2026-01-01T00:00:00.000Z"}),
            omp_child_init("init", None, Some("shared brief")),
            json!({"type":"message","id":"m1","parentId":"init","message":message("earlier", 1_000)}),
            json!({"type":"message","id":"m2","parentId":"m1","message":message("latest", 2_000)}),
        ])).await.unwrap();
        // The live stream began after the child's first message: its mapper never saw it.
        let mut live = Mapper::new("omp", "omp");
        let live_rows = live.map(&json!({"type":"subagent_event","payload":{"id":"child-a",
            "event":{"type":"message_end","message":message("latest", 2_000)}}}));
        let live_row = live_rows
            .iter()
            .find(|e| e["type"] == "provider_subagent" && e["event"]["type"] == "timeline")
            .expect("live child row");
        let replay = child_history(
            "omp",
            "omp",
            &request("child-a", &parent, json!({"path":path,"title":"reviewer"})),
            None,
        )
        .await
        .unwrap();
        let mut store = SubagentStore::default();
        store.apply("parent", "omp", &live_row["event"]).unwrap();
        store
            .replay_history(
                None,
                "parent",
                replay.into_iter().map(Ok),
                SubagentReplay::Child {
                    id: "child-a",
                    authoritative: false,
                },
            )
            .unwrap();
        let page = store
            .fetch_timeline("parent", "child-a", &json!({}))
            .unwrap();
        let rows = page["rows"].as_array().unwrap();
        assert_eq!(
            rows.len(),
            3,
            "the held live row is reconciled, not duplicated"
        );
        assert_eq!(rows[0]["item"]["detail"]["text"], "shared brief");
        assert_eq!(rows[1]["item"]["text"], "earlier");
        assert_ne!(rows[1]["item"]["messageId"], rows[2]["item"]["messageId"]);
        assert_eq!(rows[2]["item"], live_row["event"]["item"]);
    }
}
