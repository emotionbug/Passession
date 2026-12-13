use super::{memory, text};
use anyhow::{Result, ensure};
use regex::Regex;
use serde_json::Value;
use std::{
    fs,
    path::{Component, Path},
    sync::LazyLock,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Location {
    pub path: String,
    pub line: Option<u32>,
}

fn valid_line(s: &str) -> Option<u32> {
    s.parse()
        .ok()
        .filter(|line| (1..=10_000_000).contains(line))
}

// Only source-like files. Do not let provider text create file-tab fragments,
// path traversal, drive prefixes, hidden files, URL handlers or directory links.
fn allowed(path: &str) -> bool {
    if path.is_empty()
        || path.len() > 320
        || path.contains(['\\', ':', '#', '?', '%'])
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| {
            part.is_empty()
                || part == "~"
                || part.starts_with('.')
                || part.ends_with('.')
                || part.trim() != part
                || memory::sensitive(part)
        })
    {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    matches!(
        name,
        "Makefile" | "Dockerfile" | "CMakeLists.txt" | "Gemfile" | "Podfile"
    ) || name.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "rs" | "go"
                | "js"
                | "ts"
                | "tsx"
                | "jsx"
                | "vue"
                | "svelte"
                | "cjs"
                | "mjs"
                | "py"
                | "php"
                | "rb"
                | "java"
                | "kt"
                | "kts"
                | "gradle"
                | "swift"
                | "m"
                | "mm"
                | "dart"
                | "c"
                | "cc"
                | "cpp"
                | "cs"
                | "h"
                | "hpp"
                | "sh"
                | "bash"
                | "ps1"
                | "lua"
                | "ex"
                | "exs"
                | "sql"
                | "proto"
                | "graphql"
                | "html"
                | "css"
                | "scss"
                | "toml"
                | "json"
                | "md"
                | "mdx"
                | "xml"
                | "yaml"
                | "yml"
        )
    })
}

fn relative(root: &Path, cwd: &Path, raw: &str, line: Option<u32>) -> Option<Location> {
    if raw.len() > 4096 {
        return None;
    }
    let full = cwd.join(raw);
    let mut path = String::new();
    for part in full.strip_prefix(root).ok()?.components() {
        let Component::Normal(name) = part else {
            return None;
        };
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(name.to_str()?);
    }
    allowed(&path).then_some(Location { path, line })
}

pub(super) fn mentions(root: &Path, cwd: &Path, body: &str) -> Vec<Location> {
    static SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?::(\d+)(?::\d+)?|#L(\d+)(?:-L?\d+)?)$").unwrap());
    body.split(|c: char| c.is_whitespace() || "`\"'()[]{}<>,;".contains(c))
        .filter(|s| s.contains('.'))
        .filter_map(|s| {
            let mut path = s.trim_end_matches(['.', ':']);
            let mut line = None;
            if let Some(c) = SUFFIX.captures(path) {
                line = valid_line(c.get(1).or_else(|| c.get(2))?.as_str());
                path = &path[..c.get(0)?.start()];
            }
            relative(root, cwd, path, line)
        })
        .take(4)
        .collect()
}

// Only a completed structured edit is evidence of a change. A path in prose is
// a mention, and arbitrary shell output is never evidence of either.
pub(super) fn changes(root: &Path, cwd: &Path, item: &Value, output: &mut Vec<Location>) {
    if item["type"] != "tool_call" || item["status"] != "completed" || output.len() >= 12 {
        return;
    }
    let detail = &item["detail"];
    let mut add = |raw: &Value, line| {
        if output.len() < 12
            && let Some(path) = raw.as_str().and_then(|s| relative(root, cwd, s, line))
            && !output.iter().any(|old| old.path == path.path)
        {
            output.push(path);
        }
    };
    if matches!(text(detail, "type"), Some("write" | "edit")) {
        let line = text(detail, "unifiedDiff").and_then(|diff| {
            let hunk = diff[..diff.floor_char_boundary(2048)]
                .lines()
                .find(|s| s.starts_with("@@ -"))?;
            valid_line(hunk.split_once(" +")?.1.split([',', ' ']).next()?)
        });
        add(&detail["filePath"], line);
        for path in item["metadata"]["additionalEditPaths"]
            .as_array()
            .into_iter()
            .flatten()
            .take(12)
        {
            add(path, None);
        }
    } else if item["name"] == "apply_patch" && detail["type"] == "unknown" {
        for file in detail["output"]["files"]
            .as_array()
            .into_iter()
            .flatten()
            .take(12)
        {
            if file["kind"] != "delete" {
                add(&file["path"], None);
            }
        }
    }
}

// Don't probe files during search. Revalidate every component only upon an
// explicit open, then hand a slash-relative name to the workspace file viewer.
pub(super) fn check(root: &Path, path: &str) -> Result<()> {
    ensure!(allowed(path), "Invalid code location");
    let root = root.canonicalize()?;
    let mut file = root.clone();
    for part in path.split('/') {
        file.push(part);
        let meta = fs::symlink_metadata(&file)?;
        ensure!(meta.is_dir() || meta.is_file(), "Invalid code location");
    }
    ensure!(
        file.is_file() && file.canonicalize()?.starts_with(root),
        "Invalid code location"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_mentions_use_workspace_coordinates_and_ignore_escape_paths() {
        let root = Path::new("repo");
        let hits = mentions(
            root,
            &root.join("app"),
            "`src/lib.rs:19:2` (tests/login.ts#L82) ../escape.rs .env.json https://remote/test.rs",
        );
        assert_eq!(
            hits,
            [
                Location {
                    path: "app/src/lib.rs".into(),
                    line: Some(19)
                },
                Location {
                    path: "app/tests/login.ts".into(),
                    line: Some(82)
                }
            ]
        );
    }

    #[test]
    fn failed_tools_do_not_create_write_edges() {
        let root = Path::new("repo");
        let mut edits = vec![];
        let mut item = serde_json::json!({"type":"tool_call", "status":"failed", "detail":{"type":"edit", "filePath":"src/test.rs", "unifiedDiff":"@@ -2 +45,6 @@"}});
        changes(root, root, &item, &mut edits);
        assert!(edits.is_empty());
        item["status"] = "completed".into();
        changes(root, root, &item, &mut edits);
        assert_eq!(edits[0].line, Some(45));
    }

    #[cfg(unix)]
    #[test]
    fn open_rejects_replaced_parent_symlink() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("repo");
        fs::create_dir(&root).unwrap();
        fs::write(home.path().join("private.rs"), "").unwrap();
        std::os::unix::fs::symlink(home.path(), root.join("src")).unwrap();
        assert!(check(&root, "src/private.rs").is_err());
        assert!(check(&root, "../private.rs").is_err());
    }
}
