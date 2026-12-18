//! Historical diff document model and shared Git presentation helpers.

use super::json::{array, flag, int, text};
use super::text::{t, tr};
use crate::common::tr_args;
use indexmap::IndexMap;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::HashSet;

/// One numbered diff row. `hunk` is the index of the hunk header row the line
/// belongs to, so context never crosses hunks.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub content: String,
    pub old_number: Option<i64>,
    pub new_number: Option<i64>,
    pub hunk: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Header,
    Add,
    Remove,
    Context,
}

impl LineKind {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "add" => Self::Add,
            "remove" => Self::Remove,
            "context" => Self::Context,
            "header" => Self::Header,
            _ => return None,
        })
    }
}

/// Original `numberDiff`: each hunk contributes its `@@ -a,b +c,d @@` header
/// followed by its non-header lines numbered on each side.
pub fn number_diff(file: &Value) -> Vec<DiffLine> {
    let mut result = Vec::new();
    for hunk in array(file, "hunks") {
        let mut old = int(hunk, "oldStart");
        let mut next = int(hunk, "newStart");
        let header = format!(
            "@@ -{old},{} +{next},{} @@",
            int(hunk, "oldCount"),
            int(hunk, "newCount")
        );
        let hunk_index = result.len();
        result.push(DiffLine {
            kind: LineKind::Header,
            content: header,
            old_number: None,
            new_number: None,
            hunk: hunk_index,
        });
        for line in array(hunk, "lines") {
            // Unknown line kinds render as context, the original's fallthrough.
            let kind = LineKind::parse(text(line, "type")).unwrap_or(LineKind::Context);
            if kind == LineKind::Header {
                continue;
            }
            let old_number = if kind == LineKind::Add {
                None
            } else {
                old += 1;
                Some(old - 1)
            };
            let new_number = if kind == LineKind::Remove {
                None
            } else {
                next += 1;
                Some(next - 1)
            };
            result.push(DiffLine {
                kind,
                content: text(line, "content").to_owned(),
                old_number,
                new_number,
                hunk: hunk_index,
            });
        }
    }
    result
}

/// The original single ordering authority: directories before files within a
/// level, then plain code-unit order (never locale dependent).
pub fn compare_diff_paths(mut a: &str, mut b: &str) -> Ordering {
    loop {
        match (a.split_once('/'), b.split_once('/')) {
            (Some((left, rest_a)), Some((right, rest_b))) => {
                let order = utf16_cmp(left, right);
                if order != Ordering::Equal {
                    return order;
                }
                a = rest_a;
                b = rest_b;
            }
            (Some(_), None) => return Ordering::Less,
            (None, Some(_)) => return Ordering::Greater,
            (None, None) => return utf16_cmp(a, b),
        }
    }
}

/// Dart `String.compareTo` order (UTF-16 code units).
pub fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Deleted,
    Modified,
}

/// Original `fileChangeKind`.
pub fn change_kind(file: &Value) -> ChangeKind {
    if flag(file, "isNew") || text(file, "status") == "added" {
        ChangeKind::Added
    } else if flag(file, "isDeleted") || text(file, "status") == "deleted" {
        ChangeKind::Deleted
    } else {
        ChangeKind::Modified
    }
}

/// Original `formatDiffCount`: compact en-US notation, one fraction digit.
pub fn format_diff_count(value: i64) -> String {
    const SUFFIXES: [&str; 5] = ["", "k", "m", "b", "t"];
    let mut magnitude = 0;
    let mut scaled = value.unsigned_abs() as f64;
    while scaled >= 1000.0 && magnitude < SUFFIXES.len() - 1 {
        scaled /= 1000.0;
        magnitude += 1;
    }
    let mut rounded = (scaled * 10.0).round() / 10.0;
    if rounded >= 1000.0 && magnitude < SUFFIXES.len() - 1 {
        rounded = (rounded / 100.0).round() / 10.0;
        magnitude += 1;
    }
    let text = if rounded == rounded.trunc() {
        format!("{}", rounded as i64)
    } else {
        format!("{rounded:.1}")
    };
    format!(
        "{}{text}{}",
        if value < 0 { "-" } else { "" },
        SUFFIXES[magnitude]
    )
}

/// Original `formatBaseRefLabel` / `computeBaseRefLabel`.
pub fn format_base_ref_label(base_ref: &str, fallback: &str) -> String {
    if base_ref.is_empty() {
        return fallback.to_owned();
    }
    let mut trimmed = base_ref;
    for prefix in ["refs/heads/", "refs/remotes/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            trimmed = rest;
            break;
        }
    }
    let trimmed = trimmed.trim();
    trimmed
        .strip_prefix("origin/")
        .unwrap_or(trimmed)
        .to_owned()
}

/// Original `buildAbsoluteExplorerPath`: Windows roots keep their separator.
pub fn absolute_path(cwd: &str, entry: &str) -> String {
    let root = cwd.trim().trim_end_matches(['/', '\\']);
    let path = entry.trim();
    if root.is_empty() {
        return path.to_owned();
    }
    if path.is_empty() || path == "." {
        return root.to_owned();
    }
    let bytes = path.as_bytes();
    let windows_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\');
    if path.starts_with('/') || windows_absolute {
        return path.to_owned();
    }
    let separator = if root.contains('\\') { "\\" } else { "/" };
    let mut parts = vec![root.to_owned()];
    parts.extend(
        path.split(['/', '\\'])
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned),
    );
    parts.join(separator)
}

// ---------------------------------------------------------------------------
// Changed files tree (original `ChangedFilesTree`).

#[derive(Default)]
struct ChangeFolder<'a> {
    path: &'a str,
    name: &'a str,
    folders: IndexMap<&'a str, Self>,
    files: Vec<(&'a str, usize)>,
    additions: i64,
    deletions: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TreeRow {
    Folder {
        path: String,
        /// Compressed single-child chain, e.g. `src/lib`.
        display: String,
        depth: usize,
        additions: i64,
        deletions: i64,
    },
    File {
        index: usize,
        depth: usize,
    },
}

impl<'a> ChangeFolder<'a> {
    fn insert(&mut self, path: &'a str, index: usize) {
        let mut folder = self;
        // `/file` belongs to the root, but `/dir` and `dir` are distinct
        // siblings with the same display name. Keep their first-seen order.
        let mut rest = path.strip_prefix('/').unwrap_or(path);
        while let Some((name, tail)) = rest.split_once('/') {
            let prefix = &path[..path.len() - tail.len() - 1];
            let key = if folder.path.is_empty() { prefix } else { name };
            folder = folder.folders.entry(key).or_insert_with(|| Self {
                path: prefix,
                name,
                ..Self::default()
            });
            rest = tail;
        }
        folder.files.push((path, index));
    }

    fn stats(&mut self, files: &[Value]) {
        self.additions = 0;
        self.deletions = 0;
        for folder in self.folders.values_mut() {
            folder.stats(files);
            self.additions += folder.additions;
            self.deletions += folder.deletions;
        }
        for &(_, index) in &self.files {
            self.additions += int(&files[index], "additions");
            self.deletions += int(&files[index], "deletions");
        }
    }
}

/// Original tree rows: compressed single-child folder chains, folders before
/// files (each sorted by code unit), collapsed folders hide their subtree.
pub fn changed_tree_rows(files: &[Value], collapsed: &HashSet<String>) -> Vec<TreeRow> {
    let mut root = ChangeFolder::default();
    for (index, file) in files.iter().enumerate() {
        root.insert(text(file, "path"), index);
    }
    root.stats(files);
    let mut rows = Vec::with_capacity(files.len());
    fn walk(
        node: ChangeFolder<'_>,
        depth: usize,
        collapsed: &HashSet<String>,
        rows: &mut Vec<TreeRow>,
    ) {
        let mut folders = node.folders;
        folders.sort_by(|_, a, _, b| utf16_cmp(a.name, b.name));
        for mut folder in folders.into_values() {
            let mut display = folder.name.to_owned();
            while folder.folders.len() == 1 && folder.files.is_empty() {
                folder = folder.folders.pop().expect("one child").1;
                display.push('/');
                display.push_str(folder.name);
            }
            rows.push(TreeRow::Folder {
                path: folder.path.to_owned(),
                display,
                depth,
                additions: folder.additions,
                deletions: folder.deletions,
            });
            if !collapsed.contains(folder.path) {
                walk(folder, depth + 1, collapsed, rows);
            }
        }
        let mut leaves = node.files;
        leaves.sort_by(|a, b| utf16_cmp(a.0, b.0));
        rows.extend(
            leaves
                .into_iter()
                .map(|(_, index)| TreeRow::File { index, depth }),
        );
    }
    walk(root, 0, collapsed, &mut rows);
    rows
}

// ---------------------------------------------------------------------------
// Time formatting.

/// Original PR activity `formatAge`.
pub fn format_age(created_at_ms: i64, now_ms: i64) -> String {
    if created_at_ms <= 0 {
        return String::new();
    }
    let seconds = (now_ms - created_at_ms).max(0) / 1000;
    if seconds < 60 {
        return t("workspace.git.log.time.justNow");
    }
    let minutes = seconds / 60;
    let hours = minutes / 60;
    let days = hours / 24;
    let (key, count) = if minutes < 60 {
        ("workspace.git.log.time.minutesAgo", minutes)
    } else if hours < 24 {
        ("workspace.git.log.time.hoursAgo", hours)
    } else if days < 30 {
        ("workspace.git.log.time.daysAgo", days)
    } else if days < 365 {
        ("workspace.git.log.time.monthsAgo", days / 30)
    } else {
        ("workspace.git.log.time.yearsAgo", days / 365)
    };
    tr(key, &[("count", count.to_string())])
}

/// Original `formatDuration` for pipeline job durations.
pub fn format_duration(total_seconds: i64) -> String {
    if total_seconds < 60 {
        return tr_args(
            "workspace.git.pr.duration.seconds",
            &[("seconds", &total_seconds.to_string())],
        );
    }
    let minutes = total_seconds / 60;
    if minutes < 60 {
        let seconds = total_seconds % 60;
        let minutes = minutes.to_string();
        return if seconds == 0 {
            tr_args(
                "workspace.git.pr.duration.minutes",
                &[("minutes", &minutes)],
            )
        } else {
            tr_args(
                "workspace.git.pr.duration.minutesSeconds",
                &[("minutes", &minutes), ("seconds", &seconds.to_string())],
            )
        };
    }
    let hours = (minutes / 60).to_string();
    let remaining = minutes % 60;
    if remaining == 0 {
        tr_args("workspace.git.pr.duration.hours", &[("hours", &hours)])
    } else {
        tr_args(
            "workspace.git.pr.duration.hoursMinutes",
            &[("hours", &hours), ("minutes", &remaining.to_string())],
        )
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `DateTime.tryParse` for the RFC 3339 timestamps the daemon sends
/// (offsets, fractional seconds, `Z`), into epoch milliseconds.
pub fn parse_iso8601_ms(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(parsed.timestamp_millis());
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(naive.and_utc().timestamp_millis());
    }
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|naive| naive.and_utc().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pull_request_ages_and_durations_follow_the_active_locale() {
        use crate::common::i18n::{locale_tag, set_language};

        let previous = json!(locale_tag());
        let day = 86_400_000;
        for (locale, ages, durations) in [
            (
                "en",
                [
                    "just now", "1m ago", "1h ago", "29d ago", "1mo ago", "1y ago",
                ],
                ["59s", "1m", "1m 1s", "1h", "1h 1m"],
            ),
            (
                "ko",
                [
                    "방금 전",
                    "1분 전",
                    "1시간 전",
                    "29일 전",
                    "1개월 전",
                    "1년 전",
                ],
                ["59초", "1분", "1분 1초", "1시간", "1시간 1분"],
            ),
        ] {
            set_language(Some(&json!(locale)));
            for (elapsed, expected) in [59_999, 60_000, 3_600_000, 29 * day, 30 * day, 365 * day]
                .into_iter()
                .zip(ages)
            {
                assert_eq!(format_age(1, elapsed + 1), expected);
            }
            for (seconds, expected) in [59, 60, 61, 3600, 3660].into_iter().zip(durations) {
                assert_eq!(format_duration(seconds), expected);
            }
        }
        set_language(Some(&previous));
    }

    #[test]
    fn numbering_skips_wire_headers_and_counts_each_side() {
        let file = json!({"hunks":[{"oldStart":3,"oldCount":2,"newStart":3,"newCount":3,"lines":[
            {"type":"header","content":"@@"},
            {"type":"context","content":"a"},
            {"type":"remove","content":"b"},
            {"type":"add","content":"c"},
            {"type":"add","content":"d"}
        ]}]});
        let lines = number_diff(&file);
        assert_eq!(lines[0].content, "@@ -3,2 +3,3 @@");
        assert_eq!(
            (lines[1].old_number, lines[1].new_number),
            (Some(3), Some(3))
        );
        assert_eq!((lines[2].old_number, lines[2].new_number), (Some(4), None));
        assert_eq!((lines[3].old_number, lines[3].new_number), (None, Some(4)));
        assert_eq!((lines[4].old_number, lines[4].new_number), (None, Some(5)));
    }

    #[test]
    fn paths_order_directories_before_files_per_level() {
        let mut paths = vec!["b.txt", "a/z.txt", "a/b/c.txt", "A.txt"];
        paths.sort_by(|a, b| compare_diff_paths(a, b));
        assert_eq!(paths, ["a/b/c.txt", "a/z.txt", "A.txt", "b.txt"]);
    }

    #[test]
    fn diff_counts_use_compact_notation() {
        assert_eq!(format_diff_count(999), "999");
        assert_eq!(format_diff_count(156_200), "156.2k");
        assert_eq!(format_diff_count(999_950), "1m");
        assert_eq!(format_diff_count(1000), "1k");
    }

    #[test]
    fn tree_compresses_single_child_chains_and_sums_stats() {
        let files = vec![
            json!({"path":"src/lib/a.rs","additions":1,"deletions":2}),
            json!({"path":"src/lib/b.rs","additions":3,"deletions":0}),
            json!({"path":"README.md","additions":1,"deletions":1}),
        ];
        let rows = changed_tree_rows(&files, &HashSet::new());
        assert_eq!(
            rows[0],
            TreeRow::Folder {
                path: "src/lib".into(),
                display: "src/lib".into(),
                depth: 0,
                additions: 4,
                deletions: 2
            }
        );
        assert_eq!(rows[1], TreeRow::File { index: 0, depth: 1 });
        assert_eq!(rows[3], TreeRow::File { index: 2, depth: 0 });
        let collapsed: HashSet<String> = ["src/lib".to_owned()].into();
        assert_eq!(changed_tree_rows(&files, &collapsed).len(), 2);
    }

    #[test]
    fn tree_rejoins_interleaved_wide_siblings_before_collapsing() {
        let mut files = Vec::new();
        for i in (0..64).rev() {
            files.push(json!({"path": format!("src/{i:02}/tests/b"), "additions": i}));
        }
        for i in 0..64 {
            files.push(json!({"path": format!("src/{i:02}/tests/a"), "deletions": i + 1}));
        }
        let rows = changed_tree_rows(&files, &HashSet::from(["src/31/tests".to_owned()]));
        let mut rows = rows.into_iter();
        assert!(matches!(
            rows.next(),
            Some(TreeRow::Folder {
                additions: 2016,
                deletions: 2080,
                ..
            })
        ));
        for i in 0..64 {
            assert_eq!(
                rows.next(),
                Some(TreeRow::Folder {
                    path: format!("src/{i:02}/tests"),
                    display: format!("{i:02}/tests"),
                    depth: 1,
                    additions: i as i64,
                    deletions: i as i64 + 1,
                })
            );
            if i != 31 {
                assert_eq!(
                    rows.next(),
                    Some(TreeRow::File {
                        index: 64 + i,
                        depth: 2
                    })
                );
                assert_eq!(
                    rows.next(),
                    Some(TreeRow::File {
                        index: 63 - i,
                        depth: 2
                    })
                );
            }
        }
        assert_eq!(rows.next(), None);
    }

    #[test]
    fn tree_keeps_raw_paths_duplicate_indices_and_utf16_sibling_order() {
        let files = [
            json!({"path":"/src//z", "additions":2}),
            json!({"path":"src/x"}),
            json!({"path":"/src//z", "deletions":5}),
            json!({"path":"\u{e000}/x"}),
            json!({"path":"\u{10000}/x"}),
            json!({"path":"/root"}),
            json!({}),
        ];
        let rows = changed_tree_rows(&files, &HashSet::new());
        assert_eq!(
            rows[0],
            TreeRow::Folder {
                path: "/src/".into(),
                display: "src/".into(),
                depth: 0,
                additions: 2,
                deletions: 5,
            }
        );
        let indices: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                TreeRow::File { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(indices, [0, 2, 1, 4, 3, 6, 5]);
        assert_eq!(compare_diff_paths("a//z", "a/b"), Ordering::Less);
        assert_eq!(compare_diff_paths("a/", "a"), Ordering::Less);
        assert_eq!(
            compare_diff_paths("a/\u{10000}", "a/\u{e000}"),
            Ordering::Less
        );
    }

    #[test]
    fn absolute_paths_keep_windows_separators() {
        assert_eq!(absolute_path("/repo/", "a/b.rs"), "/repo/a/b.rs");
        assert_eq!(absolute_path("C:\\repo", "a/b.rs"), "C:\\repo\\a\\b.rs");
        assert_eq!(absolute_path("/repo", "."), "/repo");
        assert_eq!(absolute_path("/repo", "/etc/x"), "/etc/x");
    }

    #[test]
    fn iso_timestamps_parse_with_offsets() {
        assert_eq!(parse_iso8601_ms("1970-01-01T00:00:01Z"), Some(1000));
        assert_eq!(parse_iso8601_ms("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(parse_iso8601_ms("1970-01-02"), Some(86_400_000));
        assert_eq!(parse_iso8601_ms("nope"), None);
    }

    #[test]
    fn base_ref_labels_strip_ref_prefixes_and_origin() {
        assert_eq!(
            format_base_ref_label("refs/remotes/origin/main", "base"),
            "main"
        );
        assert_eq!(format_base_ref_label("", "base"), "base");
    }
}
