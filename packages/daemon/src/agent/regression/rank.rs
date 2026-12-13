//! Follow a reported line backwards across zero-context Git hunks. A line
//! origin, changed literal, or path match is evidence, never a failing test.
use super::changes;
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path, sync::LazyLock};
use tokio_util::sync::CancellationToken;

const FILES: usize = 4;
const RESULTS: usize = 24;

#[derive(Clone)]
pub(super) struct Query {
    pub path: String,
    pub line: Option<u32>,
    pub literal: String,
    explicit: bool,
    words: BTreeSet<String>,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| (4..=80).contains(&s.len()) && s.chars().any(char::is_alphabetic))
}

fn location(cwd: &Path, name: &str) -> Result<String> {
    let name = name.replace('\\', "/");
    let name = name.strip_prefix("./").unwrap_or(&name);
    let path = Path::new(name);
    let path = if path.is_absolute() {
        path.strip_prefix(cwd)?
    } else {
        path
    };
    let path = path.to_str().context("Invalid file name")?;
    changes::validate_path(path)?;
    Ok(path.to_owned())
}

impl Query {
    pub fn parse(input: &Value, cwd: &Path) -> Result<Self> {
        let field = |key: &str, max: usize| -> Result<&str> {
            let value = match input.get(key) {
                None => "",
                Some(v) => v.as_str().context("Expected text")?,
            };
            ensure!(
                value.len() <= max && !value.contains('\0'),
                "Regression query too long or invalid"
            );
            Ok(value.trim())
        };
        let symptom = field("symptom", 16 << 10)?;
        let literal = field("literal", 192)?;
        let file = field("path", 512)?;
        ensure!(
            !literal.contains(['\r', '\n']),
            "Enter a single-line literal"
        );
        ensure!(
            !file.is_empty() || !symptom.is_empty() || !literal.is_empty(),
            "Enter failure details, a file or a literal"
        );
        let explicit = !file.is_empty();
        let (path, line) = if explicit {
            let mut fields = file.split(':');
            let path = location(cwd, fields.next().unwrap()).context("Invalid regression file")?;
            let line = fields
                .next()
                .map(str::parse::<u32>)
                .transpose()
                .context("Invalid regression file")?;
            ensure!(
                fields.next().is_none() && line != Some(0),
                "Expected file:line"
            );
            (path, line)
        } else {
            static SITE: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r#"([\w./\\-]+\.[\w-]+)(?::|\(|[\"'], line )(\d+)"#).unwrap()
            });
            SITE.captures_iter(symptom)
                .take(32)
                .find_map(|m| {
                    let path = location(cwd, &m[1]).ok()?;
                    let n = m[2].parse().ok()?;
                    (n != 0).then_some((path, Some(n)))
                })
                .unwrap_or_default()
        };
        let words = words(symptom)
            .filter(|word| {
                !matches!(
                    *word,
                    "test"
                        | "tests"
                        | "failed"
                        | "failures"
                        | "error"
                        | "Error"
                        | "line"
                        | "thread"
                        | "panicked"
                        | "running"
                        | "assertion"
                        | "left"
                        | "right"
                        | "note"
                        | "stack"
                        | "trace"
                        | "file"
                        | "cargo"
                        | "with"
                        | "from"
                )
            })
            .take(80)
            .map(str::to_owned)
            .collect();
        Ok(Self {
            path,
            line,
            literal: literal.to_owned(),
            explicit,
            words,
        })
    }
    pub fn scope(&self) -> &str {
        if self.explicit { &self.path } else { "." }
    }
    fn mentions(&self, text: &str) -> bool {
        !self.words.is_empty() && words(text).any(|w| self.words.contains(w))
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Hit {
    pub path: String,
    old: u32,
    removed: u32,
    new: u32,
    added: u32,
    path_match: bool,
    name_match: bool,
    origin: bool,
    identifier: bool,
    literal_added: usize,
    literal_removed: usize,
    #[serde(skip)]
    score: usize,
    #[serde(skip)]
    pub digest: Option<[u8; 32]>,
    pub blocks: Vec<usize>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Candidate {
    pub sha: String,
    subject: String,
    merge: bool,
    subject_match: bool,
    pub hits: Vec<Hit>,
    files: usize,
    #[serde(skip)]
    score: usize,
}

pub(super) struct Trace {
    pub query: Query,
    pub scanned: usize,
    pub partial: bool,
    pub candidates: Vec<Candidate>,
    pub matched: usize,
    parent: String,
    line: Option<u32>,
}

// Git reports a zero-length side by the preceding line, not the next one.
fn range(s: &str) -> Result<(u32, u32)> {
    let (start, n) = s.split_once(',').unwrap_or((s, "1"));
    let n = n.parse()?;
    let first = start
        .parse::<u32>()?
        .checked_add(u32::from(n == 0))
        .context("Invalid Git range")?;
    Ok((first, n))
}

fn header(text: &str) -> Result<Hit> {
    let (coords, _) = text.split_once(" @@").context("Invalid Git hunk")?;
    let (a, b) = coords.split_once(" +").context("Invalid Git hunk range")?;
    let (old, removed) = range(a)?;
    let (new, added) = range(b)?;
    Ok(Hit {
        old,
        removed,
        new,
        added,
        ..Hit::default()
    })
}

impl Hit {
    fn observe<'a>(&mut self, query: &Query, lines: impl Iterator<Item = (u8, &'a str)>) {
        let mut digest = Sha256::new();
        for (sign, line) in lines {
            digest.update([sign]);
            digest.update(line);
            digest.update(b"\n");
            if !self.identifier && query.mentions(line) {
                self.identifier = true;
            }
            if !query.literal.is_empty() {
                let count = line.matches(query.literal.as_str()).count();
                if sign == b'+' {
                    self.literal_added += count;
                } else {
                    self.literal_removed += count;
                }
            }
        }
        self.digest = Some(digest.finalize().into());
    }
    fn rank(&mut self, query: &Query, path: &str, line: Option<u32>) {
        self.path_match = path == query.path;
        self.name_match = query.mentions(path);
        self.origin =
            self.path_match && line.is_some_and(|n| n >= self.new && n - self.new < self.added);
        let literal = if self.literal_added != self.literal_removed {
            90
        } else if self.literal_added > 0 {
            45
        } else {
            0
        };
        self.score = 120 * usize::from(self.origin)
            + literal
            + 30 * usize::from(self.path_match)
            + 20 * usize::from(self.identifier)
            + 8 * usize::from(self.name_match);
    }
}

impl Candidate {
    fn file(&mut self, query: &Query, path: &str, mut hit: Hit) {
        if !query.literal.is_empty() && hit.literal_added == 0 && hit.literal_removed == 0 {
            return;
        }
        self.files += 1;
        let i = self.hits.partition_point(|h| h.score >= hit.score);
        if i < FILES {
            hit.path = path.to_owned();
            self.hits.insert(i, hit);
            self.hits.truncate(FILES);
        }
    }
}

impl Trace {
    pub fn new(query: Query, head: &str) -> Self {
        Self {
            line: query.line,
            query,
            parent: head.into(),
            scanned: 0,
            partial: false,
            candidates: Vec::new(),
            matched: 0,
        }
    }

    fn file(
        &mut self,
        candidate: &mut Candidate,
        path: &str,
        body: &str,
        follow: bool,
    ) -> Result<()> {
        let mut best = Hit::default();
        best.rank(&self.query, path, None);
        let line = follow
            .then_some(self.line)
            .flatten()
            .filter(|_| path == self.query.path);
        let mut prior = line;
        let mut has_hunks = false;
        for hunk in body.split("\n@@ -").skip(1) {
            let (coordinates, lines) = hunk.split_once('\n').context("Missing Git hunk body")?;
            let mut hit = header(coordinates)?;
            hit.observe(
                &self.query,
                lines.split_terminator('\n').filter_map(|s| {
                    let sign = *s.as_bytes().first()?;
                    matches!(sign, b'+' | b'-').then(|| (sign, &s[1..]))
                }),
            );
            hit.rank(&self.query, path, line);
            if let Some(n) = line
                && n >= hit.new
            {
                // Coordinates are absolute, so only the last preceding hunk
                // contributes a displacement (including pure deletions).
                prior = if hit.origin {
                    None
                } else {
                    n.checked_sub(hit.new)
                        .and_then(|v| v.checked_sub(hit.added))
                        .and_then(|v| v.checked_add(hit.old))
                        .and_then(|v| v.checked_add(hit.removed))
                };
            }
            let qualifies =
                self.query.literal.is_empty() || hit.literal_added > 0 || hit.literal_removed > 0;
            if qualifies && (!has_hunks || hit.score > best.score) {
                best = hit;
            }
            has_hunks |= qualifies;
        }
        if line.is_some() {
            self.line = if !has_hunks && body.contains("\nBinary files ") {
                None
            } else {
                prior
            };
        }
        candidate.file(&self.query, path, best);
        Ok(())
    }

    fn patch(
        &mut self,
        candidate: &mut Candidate,
        patch: &str,
        follow: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        for raw in patch.trim_start_matches('\n').split("\ndiff --git ") {
            ensure!(!cancel.is_cancelled(), "Request cancelled");
            if raw.is_empty() {
                continue;
            }
            let section = raw.strip_prefix("diff --git ").unwrap_or(raw);
            let (names, body) = section.split_once('\n').context("Invalid Git patch")?;
            // With renames off both names are identical, including spaces and
            // embedded ` b/`. Never misattribute a quoted or non-UTF-8 name.
            let Some(path) = names
                .strip_prefix("a/")
                .and_then(|s| s.get(..s.len().saturating_sub(3) / 2))
                .filter(|p| {
                    names
                        .strip_prefix("a/")
                        .and_then(|s| s.strip_prefix(*p))
                        .and_then(|s| s.strip_prefix(" b/"))
                        == Some(*p)
                })
                .filter(|p| !p.contains('\u{fffd}') && changes::validate_path(p).is_ok())
            else {
                self.partial = true;
                continue;
            };
            if self.query.explicit && path != self.query.path {
                continue;
            }
            self.file(candidate, path, body, follow)?;
        }
        Ok(())
    }

    pub fn working(
        &mut self,
        patch: &str,
        others: &str,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut candidate = Candidate::default();
        self.patch(&mut candidate, patch, true, cancel)?;
        for (i, path) in others.split_terminator('\0').enumerate() {
            ensure!(!cancel.is_cancelled(), "Request cancelled");
            if i >= 64 {
                self.partial = true;
                break;
            }
            if self.query.explicit && path != self.query.path {
                continue;
            }
            if path.contains('\u{fffd}') || path.ends_with('/') {
                self.partial = true;
                continue;
            }
            let Ok(Some(text)) = changes::proof_text(cwd, path) else {
                self.partial = true;
                continue;
            };
            let mut hit = Hit {
                old: 1,
                new: 1,
                added: text.lines().count() as u32,
                ..Hit::default()
            };
            hit.observe(&self.query, text.split_terminator('\n').map(|s| (b'+', s)));
            hit.rank(&self.query, path, self.line);
            if path == self.query.path {
                self.line = None;
            }
            candidate.file(&self.query, path, hit);
        }
        self.add(candidate);
        Ok(())
    }

    pub fn commit(
        &mut self,
        sha: &str,
        parents: &str,
        subject: &str,
        patch: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.scanned += 1;
        let follow = self.parent == sha;
        if follow {
            self.parent = parents.split_whitespace().next().unwrap_or_default().into();
        }
        let mut candidate = Candidate {
            sha: sha.into(),
            subject: subject.into(),
            merge: parents.contains(' '),
            subject_match: self.query.mentions(subject),
            ..Candidate::default()
        };
        self.patch(&mut candidate, patch, follow, cancel)?;
        self.add(candidate);
        Ok(())
    }
    fn add(&mut self, mut candidate: Candidate) {
        if let Some(first) = candidate.hits.first() {
            candidate.score = first.score + 5 * usize::from(candidate.subject_match);
            self.candidates.push(candidate);
        }
    }
    pub fn finish(&mut self) {
        self.candidates.sort_by_key(|c| std::cmp::Reverse(c.score));
        self.matched = self.candidates.len();
        // Do not hide current work behind a long list of historical hits.
        if let Some(i) = self.candidates.iter().position(|c| c.sha.is_empty())
            && i >= RESULTS
        {
            self.candidates.swap(i, RESULTS - 1);
        }
        self.candidates.truncate(RESULTS);
    }
}
