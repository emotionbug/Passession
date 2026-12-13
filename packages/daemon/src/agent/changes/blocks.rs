//! A block is a pair of half-open line ranges. Keep terminators on the lines:
//! selecting a block must not rewrite unrelated whitespace or a final newline.
use super::{Image, MAX_FILE, safe_text, validate_path};
use anyhow::{Context, Result, bail, ensure};
use std::{collections::BTreeSet, ops::Range};

#[derive(Debug, PartialEq)]
pub(super) struct Block {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

pub(super) fn lines(image: &Option<Image>) -> Vec<&str> {
    image
        .as_ref()
        .map_or("", |s| s.text.as_str())
        .split_inclusive('\n')
        .collect()
}

pub(super) fn diff(before: &Option<Image>, after: &Option<Image>) -> Vec<Block> {
    if before == after {
        return vec![];
    }
    let a = lines(before);
    let b = lines(after);
    let mut start = 0;
    while start < a.len().min(b.len()) && a[start] == b[start] {
        start += 1;
    }
    let (mut end_a, mut end_b) = (a.len(), b.len());
    while start < end_a && start < end_b && a[end_a - 1] == b[end_b - 1] {
        end_a -= 1;
        end_b -= 1;
    }
    let (m, n) = (end_a - start, end_b - start);
    let whole = || {
        vec![Block {
            old: start..end_a,
            new: start..end_b,
        }]
    };
    // Never split an oversized replacement by guessing which repeated lines match.
    if m == 0 || n == 0 || (m + 1).saturating_mul(n + 1) > 4_000_000 {
        return whole();
    }
    let mut lcs = vec![0u16; (m + 1) * (n + 1)];
    let at = |i: usize, j: usize| i * (n + 1) + j;
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            lcs[at(i, j)] = if a[start + i] == b[start + j] {
                1 + lcs[at(i + 1, j + 1)]
            } else {
                lcs[at(i + 1, j)].max(lcs[at(i, j + 1)])
            };
        }
    }
    let mut blocks = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < m || j < n {
        if i < m && j < n && a[start + i] == b[start + j] {
            i += 1;
            j += 1;
            continue;
        }
        let (x, y) = (i, j);
        while i < m || j < n {
            if i < m && j < n && a[start + i] == b[start + j] {
                break;
            }
            if j == n || (i < m && lcs[at(i + 1, j)] >= lcs[at(i, j + 1)]) {
                i += 1;
            } else {
                j += 1;
            }
        }
        blocks.push(Block {
            old: start + x..start + i,
            new: start + y..start + j,
        });
        if blocks.len() > 128 {
            return whole();
        }
    }
    blocks
}

/// Map a selection onto HEAD and the original index independently. Only lines
/// unchanged in both bases may be committed. Never move a hunk by fuzzy search.
pub(super) fn project(
    before: &Option<Image>,
    after: &Option<Image>,
    target: &Option<Image>,
    blocks: &[Block],
    selected: &BTreeSet<usize>,
) -> Result<Option<Image>> {
    if selected.is_empty() {
        return Ok(target.clone());
    }
    if before.is_none() || after.is_none() {
        ensure!(
            before == target,
            "File creation or deletion overlaps existing work"
        );
        return Ok(after.clone());
    }
    let base = target
        .as_ref()
        .context("File not present in both HEAD and index")?;
    let a = lines(target);
    let b = lines(after);
    let changes = diff(before, target);
    let original = (!changes.is_empty()).then(|| lines(before));
    let mut cursor = 0;
    let mut text = String::new();
    for &index in selected {
        let block = &blocks[index];
        let mut pos = block.old.start;
        for change in &changes {
            if change.old.end < block.old.start
                || (change.old.end == block.old.start
                    && !block.old.is_empty()
                    && !change.old.is_empty())
            {
                pos = pos + change.new.len() - change.old.len();
            } else if change.old.start < block.old.end
                || (change.old.start == block.old.end
                    && (block.old.is_empty() || change.old.is_empty()))
            {
                bail!("Selected block overlaps staged or unstaged work");
            }
        }
        let end = pos + block.old.len();
        ensure!(
            cursor <= pos && end <= a.len(),
            "Conflicting block positions"
        );
        if let Some(original) = &original {
            let left = block.old.start.saturating_sub(1);
            let right = (block.old.end + 1).min(original.len());
            // A pre-existing deletion can make the surrounding lines unique
            // in the capture while leaving two valid locations in HEAD/index.
            let unique = |lines: &[&str], range: Range<usize>| {
                let context = &lines[range];
                !context.is_empty()
                    && lines
                        .windows(context.len())
                        .filter(|slice| *slice == context)
                        .take(2)
                        .count()
                        == 1
            };
            ensure!(
                original[block.old.clone()] == a[pos..end]
                    && unique(original, left..right)
                    && unique(&a, pos.saturating_sub(1)..(end + 1).min(a.len())),
                "Ambiguous selection in pre-existing work"
            );
        }
        text.extend(a[cursor..pos].iter().copied());
        text.extend(b[block.new.clone()].iter().copied());
        cursor = end;
    }
    text.extend(a[cursor..].iter().copied());
    safe_text(&text)?;
    Ok(Some(Image {
        text,
        mode: base.mode,
    }))
}

pub(super) struct Patch<'a> {
    pub path: &'a str,
    create: bool,
    delete: bool,
    hunks: Vec<(Block, Vec<&'a str>, Vec<&'a str>)>,
}

fn range(s: &str) -> Result<Range<usize>> {
    let (line, count) = s.split_once(',').unwrap_or((s, "1"));
    let n: usize = count.parse()?;
    let line: usize = line.parse()?;
    ensure!(
        line <= MAX_FILE && n <= MAX_FILE && (line > 0 || n == 0),
        "Invalid patch range"
    );
    let start = line - usize::from(n > 0);
    Ok(start..start + n)
}

/// Strict unified text only. Interpret no shell commands, mode changes, rename
/// instructions, binary payloads, pathspecs, offsets or external patch drivers.
pub(super) fn parse(patch: &str) -> Result<Vec<Patch<'_>>> {
    ensure!(patch.len() <= MAX_FILE, "Patch exceeds 128 KiB");
    safe_text(patch)?;
    let mut rows = patch.split_inclusive('\n').peekable();
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(mut first) = rows.next() {
        if first.starts_with("diff --git ") {
            first = rows.next().context("Missing patch header")?;
            if first.starts_with("index ") {
                first = rows.next().context("Missing patch header")?;
            }
        }
        let old = first
            .trim_end_matches('\n')
            .strip_prefix("--- ")
            .context("Expected --- file header")?;
        let new = rows
            .next()
            .and_then(|s| s.trim_end_matches('\n').strip_prefix("+++ "))
            .context("Expected +++ file header")?;
        let create = old == "/dev/null";
        let delete = new == "/dev/null";
        let (old, new) = if (old.starts_with("a/") || create) && (new.starts_with("b/") || delete) {
            (
                old.strip_prefix("a/").unwrap_or(old),
                new.strip_prefix("b/").unwrap_or(new),
            )
        } else {
            (old, new)
        };
        ensure!(
            create || delete || old == new,
            "Patch renames are not supported"
        );
        let path = if create { new } else { old };
        validate_path(path)?;
        ensure!(
            seen.insert(path.to_lowercase()) && seen.len() <= super::MAX_FILES,
            "Repeated or too many patch paths"
        );
        let mut hunks = Vec::new();
        while let Some(header) = rows.next_if(|s| s.starts_with("@@ ")) {
            let (header, _) = header[3..]
                .split_once(" @@")
                .context("Invalid patch header")?;
            let (left, right) = header
                .strip_prefix('-')
                .and_then(|s| s.split_once(" +"))
                .context("Invalid patch coordinates")?;
            let block = Block {
                old: range(left)?,
                new: range(right)?,
            };
            let (mut from, mut to) = (Vec::new(), Vec::new());
            while from.len() < block.old.len() || to.len() < block.new.len() {
                let row = rows.next().context("Incomplete patch")?;
                let kind = row.as_bytes()[0];
                ensure!(matches!(kind, b' ' | b'+' | b'-'), "Invalid patch line");
                let mut content = &row[1..];
                if rows
                    .next_if(|line| line.trim_end_matches('\n') == "\\ No newline at end of file")
                    .is_some()
                {
                    content = content
                        .strip_suffix('\n')
                        .context("Invalid newline marker")?;
                }
                if kind != b'+' {
                    from.push(content);
                }
                if kind != b'-' {
                    to.push(content);
                }
            }
            ensure!(
                from.len() == block.old.len()
                    && to.len() == block.new.len()
                    && from != to
                    && hunks.len() < 128,
                "Invalid patch counts or unchanged hunk"
            );
            hunks.push((block, from, to));
        }
        ensure!(!hunks.is_empty(), "Missing text hunks");
        files.push(Patch {
            path,
            create,
            delete,
            hunks,
        });
    }
    ensure!(!files.is_empty(), "Empty patch");
    Ok(files)
}

impl Patch<'_> {
    pub fn apply(&self, before: &Option<Image>) -> Result<Option<Image>> {
        ensure!(
            self.create == before.is_none(),
            "Patch expects different file existence"
        );
        let a = lines(before);
        let (mut old, mut new) = (0, 0);
        let mut text = String::new();
        for (hunk, from, to) in &self.hunks {
            ensure!(
                hunk.old.start >= old
                    && hunk.old.end <= a.len()
                    && hunk.new.start == new + (hunk.old.start - old)
                    && &a[hunk.old.clone()] == from.as_slice(),
                "Patch context changed or hunks overlap"
            );
            text.extend(a[old..hunk.old.start].iter().copied());
            text.extend(to.iter().copied());
            old = hunk.old.end;
            new = hunk.new.end;
        }
        text.extend(a[old..].iter().copied());
        safe_text(&text)?;
        ensure!(!self.delete || text.is_empty(), "Incomplete deletion");
        Ok((!self.delete).then(|| Image {
            text,
            mode: before.as_ref().map_or(0o644, |i| i.mode),
        }))
    }
}
