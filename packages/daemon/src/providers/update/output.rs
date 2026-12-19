//! Bounded, lossy updater stdout/stderr projection. Only this sanitized view
//! reaches the wire; the CLI's version and state markers are parsed separately.
use regex::Regex;
use semver::Version;
use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    sync::{LazyLock, Mutex},
};
use tokio::io::{AsyncRead, AsyncReadExt};

const RAW_LINE_LIMIT: usize = 4096;
const STREAM_LIMIT: usize = 4 * 1024 * 1024;
const LOG_LINES: usize = 40;
const LOG_CHARS: usize = 200;

static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"(?:\x1b\[|\u{009b})[0-?]*[ -/]*[@-~]|",
    r"(?:\x1b[\]PX^_]|[\u{0090}\u{0098}\u{009d}-\u{009f}])[^\x07\x1b\u{009c}]*(?:\x07|\x1b\\|\u{009c}|$)|",
    r"\x1b[ -/]*[0-~]",
)).expect("ANSI escape pattern")
});
static CONTROL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("control character pattern"));
static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"\bv?([0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?)",
).expect("provider release pattern")
});
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r#"(?i)(\b(?:Bearer|Basic)\s+|\b[\w-]*(?:token|secret|password|api[_-]?key|credential)[\w-]*["']?\s*[:=]\s*["']?|[?&][\w.%-]+=)[^\s,;"'&#]+"#,
    r"|\b(?:gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+|sk-[A-Za-z0-9_-]{8,}|eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)\b",
)).expect("credential pattern")
});
static USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(https?://)[^/\s@]+@").expect("URL userinfo pattern"));

pub(super) fn plain(text: &str) -> Cow<'_, str> {
    match ANSI.replace_all(text, "") {
        Cow::Borrowed(text) => CONTROL.replace_all(text, ""),
        Cow::Owned(text) => match CONTROL.replace_all(&text, "") {
            Cow::Borrowed(_) => Cow::Owned(text),
            Cow::Owned(clean) => Cow::Owned(clean),
        },
    }
}

pub(super) fn version(text: &str) -> Option<Version> {
    VERSION
        .captures_iter(text)
        .find_map(|found| found[1].parse().ok())
}

pub(super) struct Filter<'a> {
    env: Vec<&'a str>,
}

impl<'a> Filter<'a> {
    pub(super) fn new(env: &'a BTreeMap<String, String>) -> Self {
        let mut env: Vec<_> = env
            .iter()
            .filter_map(|(key, value)| {
                let sensitive = ["TOKEN", "KEY", "SECRET", "PASSWORD", "CREDENTIAL"]
                    .iter()
                    .any(|part| key.contains(part));
                (!value.is_empty() && (sensitive || value.len() >= 4)).then_some(value.as_str())
            })
            .collect();
        // When two variables overlap, redact the longer value first.
        env.sort_unstable_by_key(|value| (std::cmp::Reverse(value.len()), *value));
        env.dedup();
        Self { env }
    }

    fn line(&self, text: &str) -> String {
        let mut clean = Cow::Borrowed(text);
        for value in &self.env {
            if clean.contains(value) {
                clean = Cow::Owned(clean.replace(value, "[redacted]"));
            }
        }
        let clean = TOKEN.replace_all(&clean, "${1}[redacted]");
        let clean = USERINFO.replace_all(&clean, "${1}[redacted]@");
        clean.trim().chars().take(LOG_CHARS).collect()
    }
}

#[derive(Default)]
pub(super) struct Signals {
    pub installed: Option<Version>,
    pub latest: Option<Version>,
    pub updated: Option<Version>,
    pub current: bool,
    pub external: Option<String>,
}

#[derive(Default)]
pub(super) struct Output {
    pub signals: Signals,
    pub log: VecDeque<String>,
}

impl Output {
    fn record(&mut self, filter: &Filter<'_>, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        let line = plain(&text);
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let clean = filter.line(line);
        if let Some((_, value)) = line.split_once("Current version:") {
            self.signals.installed = version(value).or(self.signals.installed.take());
        } else if let Some((_, value)) = line.split_once("New version available:") {
            self.signals.latest = version(value).or(self.signals.latest.take());
        } else if let Some((_, value)) = line.split_once("Updated to ") {
            self.signals.updated = version(value).or(self.signals.updated.take());
        } else if line.contains("Already up to date") {
            self.signals.current = true;
        } else if (line.contains(" is installed and kept up to date by ")
            && line.contains("; update it from "))
            || line.ends_with("installation is managed by Nix and cannot update itself.")
        {
            self.signals.external = Some(clean.clone());
        }
        if !clean.is_empty() {
            if self.log.len() == LOG_LINES {
                self.log.pop_front();
            }
            self.log.push_back(clean);
        }
    }
}

pub(super) async fn read(
    mut stream: impl AsyncRead + Unpin,
    filter: &Filter<'_>,
    output: &Mutex<Output>,
) -> Result<(), &'static str> {
    let mut chunk = [0; 4096];
    let mut line = Vec::new();
    let mut overlong = false;
    let mut total = 0;
    loop {
        let count = stream
            .read(&mut chunk)
            .await
            .map_err(|_| "Could not read provider updater output")?;
        if count == 0 {
            if !line.is_empty() && !overlong {
                output.lock().unwrap().record(filter, &line);
            }
            return Ok(());
        }
        total += count;
        if total > STREAM_LIMIT {
            return Err("Provider updater exceeded its output limit");
        }
        let mut parts = chunk[..count].split_inclusive(|byte| matches!(*byte, b'\n' | b'\r'));
        for part in &mut parts {
            let (last, bytes) = part.split_last().expect("nonempty output fragment");
            let ends_line = matches!(*last, b'\n' | b'\r');
            let bytes = if ends_line { bytes } else { part };
            if !overlong {
                if line.len() + bytes.len() > RAW_LINE_LIMIT {
                    overlong = true;
                } else if ends_line && line.is_empty() {
                    if !bytes.is_empty() {
                        output.lock().unwrap().record(filter, bytes);
                    }
                } else {
                    line.extend_from_slice(bytes);
                    if ends_line {
                        output.lock().unwrap().record(filter, &line);
                    }
                }
            }
            if ends_line {
                overlong = false;
                line.clear();
            }
        }
    }
}
