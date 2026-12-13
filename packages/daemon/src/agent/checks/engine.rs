use super::discovery::{Filter, Focus, Suite, Test};
use anyhow::Result;
use psess_client::process::{CommandSpec, ManagedProcess};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, VecDeque},
    path::Path,
    sync::LazyLock,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

pub(super) const LIMIT: Duration = Duration::from_secs(600);
const TRACE: usize = 6144;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Report {
    pub command: String,
    pub exit_code: Option<i32>,
    pub status: String,
    pub duration_ms: u64,
    pub output: String,
    pub truncated: bool,
    // A list operation captures discovered cases; a run captures failed ones.
    pub names: Vec<String>,
    pub partial: bool,
}

#[derive(Default)]
struct Trace {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    truncated: bool,
}

impl Trace {
    fn append(&mut self, bytes: &[u8]) {
        let count = (TRACE / 4 - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..count]);
        let bytes = &bytes[count..];
        let room = TRACE * 3 / 4;
        let discard = (bytes.len() + self.tail.len()).saturating_sub(room);
        self.truncated |= discard > 0;
        self.tail.drain(..discard.min(self.tail.len()));
        self.tail.extend(&bytes[bytes.len().saturating_sub(room)..]);
    }

    fn render(mut self) -> String {
        if self.truncated {
            self.head.extend_from_slice(b"\n...\n");
        }
        self.head.extend(self.tail);
        let mut text = clean(&String::from_utf8_lossy(&self.head));
        // Invalid UTF-8 can expand on decoding. Keep the diagnostic tail of
        // each stream even when the other stream also reached its limit.
        if text.len() > TRACE - 1 {
            let start = text.floor_char_boundary(TRACE / 4);
            let end = text.ceil_char_boundary(text.len() - (TRACE * 3 / 4 - 6));
            text.replace_range(start..end, "\n...\n");
        }
        text
    }
}

fn clean(text: &str) -> String {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\|$))").unwrap()
    });
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:\b(?:bearer|basic)\s+\S+|[\w-]*(?:password|passwd|secret|token|api[_-]?key|authorization)[\w-]*["']?\s*[:=]\s*(?:"[^"\n]*"|'[^'\n]*'|(?:bearer\s+|basic\s+)?\S+)|https?://[^\s/@]+@|\b(?:gh[pousr]_|github_pat_|sk-)[a-z0-9_-]{10,})"#).unwrap()
    });
    let mut filtered = ANSI.replace_all(text, "").into_owned();
    filtered.retain(|c| {
        matches!(c, '\n' | '\t')
            || (!c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    });
    SECRET
        .replace_all(filtered.trim(), "[redacted]")
        .into_owned()
}

#[derive(Default)]
struct Observed {
    line: Vec<u8>,
    overflow: bool,
    names: BTreeSet<String>,
    bytes: usize,
    partial: bool,
    passed: bool,
    matched: u64,
}

impl Observed {
    fn feed(&mut self, test: &Test, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let end = memchr::memchr(b'\n', bytes).unwrap_or(bytes.len());
            if self.line.len() + end <= 2048 && !self.overflow {
                self.line.extend_from_slice(&bytes[..end]);
            } else {
                self.overflow = true;
            }
            if end == bytes.len() {
                break;
            }
            if !self.overflow {
                let mut line = std::mem::take(&mut self.line);
                if let Ok(raw) = std::str::from_utf8(&line) {
                    self.record(test, raw.trim());
                }
                line.clear();
                self.line = line;
            } else {
                self.partial = true;
                self.line.clear();
                self.overflow = false;
            }
            bytes = &bytes[end + 1..];
        }
    }

    fn record(&mut self, test: &Test, line: &str) {
        let name = match test.suite {
            Suite::Cargo { .. } if test.collect => line.strip_suffix(": test"),
            Suite::Cargo { .. }
            | Suite::Focused(Focus {
                filter: Filter::Cargo { .. },
                ..
            }) => {
                if let Some(item) = line
                    .strip_prefix("test ")
                    .and_then(|line| line.strip_suffix(" ... ok"))
                {
                    self.passed = true;
                    // A failed-only rerun can filter multiple names. A stale
                    // filter must not get a green result from the remaining ones.
                    if let Some(index) = test.names.iter().position(|name| name == item) {
                        self.matched |= 1 << index;
                    }
                }
                line.strip_prefix("test ")
                    .and_then(|line| line.strip_suffix(" ... FAILED"))
            }
            Suite::Pytest if test.collect => line.contains(".py::").then_some(line),
            Suite::Pytest => line
                .strip_prefix("FAILED ")
                .or_else(|| line.strip_prefix("ERROR "))
                .map(|s| s.split_once(" - ").map_or(s, |(name, _)| name)),
            Suite::Npm(_) | Suite::Focused(_) => None,
        };
        let Some(name) = name else { return };
        if self.names.contains(name) {
            return;
        }
        if !test.suite.valid_case(name)
            || (!test.names.is_empty() && !test.names.iter().any(|n| n == name))
            || self.names.len() >= if test.collect { 4096 } else { 64 }
            || self.bytes + name.len() > if test.collect { 128 * 1024 } else { 3600 }
        {
            self.partial = true;
            return;
        }
        self.bytes += name.len();
        self.names.insert(name.to_owned());
    }
}

async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    trace: &mut Trace,
    mut parse: Option<(&Test, &mut Observed)>,
) -> Result<()> {
    let mut buffer = vec![0; 8192];
    loop {
        let n = pipe.read(&mut buffer).await?;
        if n == 0 {
            if let Some((test, parser)) = parse {
                parser.feed(test, b"\n");
            }
            return Ok(());
        }
        trace.append(&buffer[..n]);
        if let Some((test, parser)) = &mut parse {
            parser.feed(test, &buffer[..n]);
        }
    }
}

fn spec(cwd: &Path, command: &str, explorer: bool) -> CommandSpec {
    let (program, args) = if explorer {
        // Only manifest-derived programs and validated, single-token case IDs.
        // No shell, including for names originating in test-runner output.
        let mut words = command.split_ascii_whitespace();
        (
            words.next().unwrap().to_owned(),
            words.map(str::to_owned).collect(),
        )
    } else if cfg!(windows) {
        (
            "cmd.exe".into(),
            vec!["/d".into(), "/s".into(), "/c".into(), command.into()],
        )
    } else {
        ("/bin/sh".into(), vec!["-c".into(), command.into()])
    };
    let mut spec = CommandSpec {
        program,
        args,
        cwd: Some(cwd.to_owned()),
        env: Default::default(),
        clear_env: false,
    };
    if explorer {
        spec.env.insert("NO_COLOR".into(), "1".into());
        spec.env.insert("CARGO_TERM_COLOR".into(), "never".into());
    }
    spec
}

pub(super) async fn run(
    cwd: &Path,
    command: String,
    test: Option<&Test>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Report {
    let start = Instant::now();
    let mut report = Report {
        command,
        status: "error".into(),
        exit_code: None,
        duration_ms: 0,
        output: String::new(),
        truncated: false,
        names: Vec::new(),
        partial: false,
    };
    if cancel.is_cancelled() || start >= deadline {
        report.status = if cancel.is_cancelled() {
            "cancelled"
        } else {
            "timedOut"
        }
        .into();
        return report;
    }
    let (process, stdout, stderr) =
        match ManagedProcess::spawn_with_null_stdin(spec(cwd, &report.command, test.is_some()))
            .await
        {
            Ok(child) => child,
            Err(err) => {
                report.output = clean(&format!("{err:#}"));
                return report;
            }
        };
    let mut out = Trace::default();
    let mut err = Trace::default();
    let mut observed = Observed::default();
    let (exit, io) = {
        let drains = async {
            tokio::try_join!(
                drain(stdout, &mut out, test.map(|t| (t, &mut observed))),
                drain(stderr, &mut err, None)
            )?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::pin!(drains);
        let mut finished = None;
        let status = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break "cancelled",
                _ = sleep_until(deadline) => break "timedOut",
                status = process.wait_status() => break match status {
                    Ok(exit) => { report.exit_code = exit.code(); if exit.success() { "passed" } else { "failed" } },
                    Err(error) => { report.output = clean(&error.to_string()); "error" }
                },
                result = &mut drains, if finished.is_none() => {
                    let failed = result.is_err();
                    finished = Some(result);
                    if failed { break "error"; }
                }
            }
        };
        if !matches!(status, "passed" | "failed") {
            if let Err(error) = process.terminate(Duration::ZERO).await {
                report.output = clean(&error.to_string());
            } else if let Ok(exit) = process.wait_status().await {
                report.exit_code = exit.code();
            }
        }
        let io = match finished {
            Some(result) => result,
            None => timeout(Duration::from_secs(1), drains)
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Timed out reading test output"))),
        };
        (status, io)
    };
    report.duration_ms = start.elapsed().as_millis() as u64;
    report.status = exit.into();
    if let Err(error) = io {
        if exit == "passed" {
            report.status = "error".into();
        }
        report.output.push_str(&clean(&error.to_string()));
    } else if exit == "passed"
        && let Some(test) = test
    {
        let empty = if test.collect {
            observed.names.is_empty()
        } else {
            matches!(
                test.suite,
                Suite::Cargo { .. }
                    | Suite::Focused(Focus {
                        filter: Filter::Cargo { .. },
                        ..
                    })
            ) && (!observed.passed || observed.matched.count_ones() as usize != test.names.len())
        };
        if empty {
            report.status = "empty".into();
        }
    }
    if report.exit_code == Some(5)
        && exit == "failed"
        && test.is_some_and(|t| {
            matches!(
                t.suite,
                Suite::Pytest
                    | Suite::Focused(Focus {
                        filter: Filter::Pytest,
                        ..
                    })
            )
        })
    {
        report.status = "empty".into();
    }
    report.truncated = out.truncated || err.truncated;
    for part in [out.render(), err.render()] {
        if !part.is_empty() {
            if !report.output.is_empty() {
                report.output.push('\n');
            }
            report.output.push_str(&part);
        }
    }
    if report.output.len() > 2 * TRACE {
        report
            .output
            .truncate(report.output.floor_char_boundary(2 * TRACE));
        report.truncated = true;
    }
    report.names = observed.names.into_iter().collect();
    report.partial = observed.partial;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_decodes_partial_lines_and_excludes_invalid_filters() {
        let mut observed = Observed::default();
        let test = Test {
            suite: Suite::Cargo { workspace: false },
            collect: true,
            names: vec![],
        };
        observed.feed(&test, b"module::exam");
        observed.feed(
            &test,
            b"ple: test\r\nmodule::example: test\nbench: benchmark\nx;touch: test\n",
        );
        assert_eq!(
            observed.names.into_iter().collect::<Vec<_>>(),
            ["module::example"]
        );
        assert!(observed.partial);
    }

    #[test]
    fn failure_parsing_ignores_unrelated_diagnostics_and_case_names() {
        let mut observed = Observed::default();
        let case = "tests/test_project.py::test_alpha[1]";
        let test = Test {
            suite: Suite::Pytest,
            collect: false,
            names: vec![case.into()],
        };
        observed.feed(&test,b"FAILED tests/test_project.py::test_alpha[1] - TypeError\nFAILED more.py::test_extra\n");
        assert_eq!(observed.names.into_iter().collect::<Vec<_>>(), [case]);
        let mut observed = Observed::default();
        let test = Test {
            suite: Suite::Cargo { workspace: true },
            collect: false,
            names: vec![],
        };
        observed.feed(
            &test,
            b"test a ... ok\ntest b ... FAILED\ntest c ... ignored\n",
        );
        assert!(observed.passed);
        assert_eq!(observed.names.into_iter().collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn traces_remove_terminal_instructions_bidi_and_common_secrets() {
        let output = clean(
            "\u{1b}[31merror\u{1b}[m\u{202e}\nAuthorization: Bearer hidden\ntoken=123456\nhttps://user:pass@example.test/path",
        );
        assert!(output.starts_with("error\n") && output.ends_with("example.test/path"));
        for unsafe_text in ["hidden", "123456", "user:pass", "\u{1b}", "\u{202e}"] {
            assert!(!output.contains(unsafe_text));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_cannot_be_mistaken_for_success() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let report = run(
            tmp.path(),
            "sleep 30".into(),
            None,
            &CancellationToken::new(),
            Instant::now() + Duration::from_millis(50),
        )
        .await;
        assert_eq!(report.status, "timedOut");
        assert_eq!(report.exit_code, None);
        Ok(())
    }
}
