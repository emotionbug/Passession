//! Local lexical evidence only. Never execute project tooling, follow links or return source bodies.
use crate::files;
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

const PER_FILE: usize = 384 * 1024;
const TOTAL: usize = 16 * 1024 * 1024;
const MAX_SITES: usize = 32;
const MAX_SYMBOLS: usize = 80;
const STALE: &str = "Sources changed; analyze again";

fn allowed(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name.trim() == name
        && !name.contains([':', '\\', '#', '/'])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        && !matches!(
            name,
            "node_modules"
                | "target"
                | "vendor"
                | "dist"
                | "build"
                | "coverage"
                | "__pycache__"
                | "venv"
                | "~"
        )
        && !name.split(['.', '-', '_']).any(|part| {
            [
                "secrets",
                "secret",
                "credentials",
                "passwords",
                "apikey",
                "keychain",
            ]
            .iter()
            .any(|s| s.eq_ignore_ascii_case(part))
        })
}

fn source(path: &str) -> bool {
    path.len() <= 384
        && path.split('/').all(allowed)
        && matches!(
            path.rsplit_once('.').map(|(_, ext)| ext),
            Some(
                "rs" | "py"
                    | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "mjs"
                    | "cjs"
                    | "go"
                    | "c"
                    | "cpp"
                    | "h"
                    | "hpp"
                    | "cs"
                    | "java"
                    | "kt"
                    | "swift"
                    | "rb"
                    | "php"
                    | "dart"
                    | "scala"
                    | "vue"
                    | "svelte"
            )
        )
}

pub(in crate::agent) fn root(cwd: &Path, workspace: &Path) -> Result<PathBuf> {
    ensure!(
        cwd.is_absolute() && workspace.is_absolute(),
        "Invalid directory"
    );
    let root = cwd.canonicalize()?;
    ensure!(
        root.is_dir() && root.starts_with(workspace.canonicalize()?),
        "Session is outside the selected project directory"
    );
    Ok(root)
}

// Bound directory entries, not just successful matches. A query with zero hits must still finish.
pub(in crate::agent) fn inventory(
    root: &Path,
    query: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<String>, bool)> {
    ensure!(query.len() <= 384, "Path query too long");
    let mut paths = Vec::new();
    let mut partial = false;
    let mut entries = WalkDir::new(root)
        .max_open(25)
        .follow_root_links(false)
        .into_iter();
    let mut count = 0;
    while let Some(entry) = entries.next() {
        ensure!(!cancel.is_cancelled(), "Canceled");
        count += 1;
        if count > 16_000 {
            partial = true;
            break;
        }
        let Ok(entry) = entry else {
            partial = true;
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        if entry.file_type().is_dir() {
            if entry.depth() >= 24 || !entry.file_name().to_str().is_some_and(allowed) {
                partial |= entry.depth() >= 24;
                entries.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(relative) = entry.path().strip_prefix(root)?.to_str() else {
            continue;
        };
        #[cfg(windows)]
        let relative: &str = &relative.replace('\\', "/");
        if source(relative) && relative.contains(query) {
            if paths.len() == limit {
                partial = true;
                break;
            }
            paths.push(relative.to_owned());
        }
    }
    paths.sort_unstable();
    Ok((paths, partial))
}

pub(in crate::agent) fn files(
    root: &Path,
    query: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let (paths, partial) = inventory(root, query, 48, cancel)?;
    Ok(json!({"paths":paths,"partial":partial}))
}

pub(in crate::agent) fn read(
    root: &Path,
    path: &str,
    remaining: &mut usize,
) -> Result<(String, String)> {
    ensure!(source(path), "Choose a relative source file");
    let mut full = root.to_path_buf();
    for part in path.split('/') {
        full.push(part);
        let meta = fs::symlink_metadata(&full)?;
        ensure!(!meta.is_symlink(), "Linked source paths are not supported");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "Linked source paths are not supported"
            );
        }
    }
    ensure!(
        full.canonicalize()?.starts_with(root) && full.is_file(),
        "Choose a regular source file"
    );
    let file = files::open_no_follow(&full)?;
    let meta = file.metadata()?;
    let limit = PER_FILE.min(*remaining);
    ensure!(
        meta.is_file() && meta.len() <= limit as u64,
        "Source exceeds the analysis limit"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    *remaining = remaining.saturating_sub(bytes.len());
    ensure!(
        bytes.len() <= limit
            && !bytes.contains(&0)
            && bytes
                .split(|&b| b == b'\n')
                .all(|line| line.len() <= 16_384),
        "Choose a non-minified UTF-8 source file"
    );
    let revision = hex::encode(Sha256::digest(&bytes));
    Ok((
        String::from_utf8(bytes).context("Choose a non-minified UTF-8 source file")?,
        revision,
    ))
}

pub(in crate::agent) fn locate(
    root: &Path,
    path: &str,
    line: u64,
    revision: &str,
) -> Result<Value> {
    let mut remaining = PER_FILE;
    let (code, current) = read(root, path, &mut remaining)?;
    ensure!(
        current == revision && (1..=code.lines().count().max(1) as u64).contains(&line),
        STALE
    );
    Ok(json!({"path":path, "line":line}))
}

fn identifier(name: &str) -> bool {
    name.len() <= 96
        && name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

// Mask non-code without changing UTF-8 byte offsets or line numbers. This deliberately
// does not claim to resolve aliasing, overloads, dynamic dispatch or generated code.
fn masked(path: &str, code: &str) -> String {
    static C: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?s:/\*.*?\*/)|//[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\])*`"#,
        )
        .unwrap()
    });
    static HASH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s:""".*?"""|'''.*?''')|#[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'"#)
            .unwrap()
    });
    let skip = if path.ends_with(".py") || path.ends_with(".rb") {
        &HASH
    } else {
        &C
    };
    let mut bytes = code.as_bytes().to_vec();
    for m in skip.find_iter(code) {
        for byte in &mut bytes[m.range()] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).expect("mask replaces whole UTF-8 spans")
}

fn declarations(code: &str) -> impl Iterator<Item = (usize, &str)> {
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:fn|func(?:\s*\([^()\n]*\))?|function|def|fun|struct|class|trait|enum|interface|type|const|static|mod)\s+([\p{L}_][\p{L}\p{N}_]*)").unwrap()
    });
    DECL.captures_iter(code).filter_map(|c| {
        let name = c.get(1)?;
        (identifier(name.as_str()) && !matches!(name.as_str(), "fn" | "mut" | "class" | "struct"))
            .then_some((name.start(), name.as_str()))
    })
}

fn symbols_in(code: &str) -> (Vec<Value>, bool) {
    let mut symbols = Vec::new();
    let mut seen = BTreeSet::new();
    for (index, line) in code.lines().enumerate() {
        for (_, name) in declarations(line) {
            if seen.insert(name) {
                if symbols.len() == MAX_SYMBOLS {
                    return (symbols, true);
                }
                symbols.push(json!({"name":name,"line":index+1}));
            }
        }
    }
    (symbols, false)
}

pub(super) fn symbols(root: &Path, path: &str) -> Result<Value> {
    let mut remaining = PER_FILE;
    let (raw, revision) = read(root, path, &mut remaining)?;
    let (names, partial) = symbols_in(&masked(path, &raw));
    Ok(json!({"path":path,"revision":revision,"symbols":names,"partial":partial}))
}

fn test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    path.split('/')
        .any(|dir| matches!(dir, "test" | "tests" | "__tests__" | "spec" | "specs"))
        || stem.starts_with("test_")
        || [".test", ".spec", "_test", "_spec", "Test", "Tests"]
            .iter()
            .any(|suffix| stem.ends_with(suffix))
}

#[derive(Default)]
struct Matches {
    calls: Vec<Value>,
    references: Vec<Value>,
    tests: Vec<Value>,
    partial: bool,
}

impl Matches {
    fn collect(
        &mut self,
        path: &str,
        raw: &str,
        code: &str,
        revision: &str,
        names: &BTreeSet<&str>,
        module: Option<&str>,
    ) {
        static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_]+").unwrap());
        let tests = test_file(path);
        let mut test_at = None;
        let mut depth = 0usize;
        let mut caller = None;
        for (index, (line, original)) in code.lines().zip(raw.lines()).enumerate() {
            let trimmed = line.trim_start();
            if path.ends_with(".rs")
                && (trimmed.starts_with("#[cfg(test)]")
                    || trimmed.starts_with("#[test]")
                    || trimmed.starts_with("#[tokio::test]"))
            {
                test_at = Some(depth);
            }
            if trimmed.starts_with("def ")
                || trimmed.starts_with("async def ")
                || (path.ends_with(".py")
                    && !line.starts_with(char::is_whitespace)
                    && !line.is_empty())
            {
                caller = None;
            }
            let mut declarations = declarations(line).peekable();
            let mut found = None;
            for word in WORD.find_iter(line) {
                if let Some(&(offset, name)) = declarations.peek()
                    && offset == word.start()
                {
                    declarations.next();
                    if module.is_none() && names.contains(name) {
                        found = Some((name, false, None));
                    }
                    if ["fn ", "func ", "def ", "fun ", "function "]
                        .iter()
                        .any(|kw| line[..offset].contains(kw))
                    {
                        caller = Some((depth, name));
                    }
                    continue;
                }
                if names.contains(word.as_str()) {
                    let suffix = line[word.end()..].trim_start();
                    let call = suffix.starts_with('(')
                        || suffix.starts_with("!(")
                        || suffix
                            .strip_prefix("::<")
                            .and_then(|s| s.split_once('>'))
                            .is_some_and(|(_, tail)| tail.trim_start().starts_with('('));
                    if found.is_none() || call {
                        found = Some((word.as_str(), call, caller.map(|(_, name)| name)));
                    }
                    if call {
                        break;
                    }
                }
            }
            if found.is_none()
                && let Some(stem) = module
                && (trimmed.starts_with("import ")
                    || trimmed.starts_with("export ")
                    || line.contains("require(")
                    || trimmed.starts_with("#include"))
                && original
                    .split(['\'', '"', '<', '>'])
                    .skip(1)
                    .step_by(2)
                    .any(|s| {
                        let name = s.rsplit('/').next().unwrap_or(s);
                        name == stem || name.rsplit_once('.').is_some_and(|(base, _)| base == stem)
                    })
            {
                found = Some((stem, false, None));
            }
            if let Some((symbol, call, caller)) = found {
                let bucket = if tests || test_at.is_some() {
                    &mut self.tests
                } else if call {
                    &mut self.calls
                } else {
                    &mut self.references
                };
                if bucket.len() < MAX_SITES {
                    bucket.push(json!({"path":path,"line":index+1,"symbol":symbol,"caller":caller,"revision":revision}));
                } else {
                    self.partial = true;
                }
            }
            for byte in line.bytes() {
                match byte {
                    b'{' => depth += 1,
                    b'}' => {
                        depth = depth.saturating_sub(1);
                        if test_at.is_some_and(|start| depth <= start) {
                            test_at = None;
                        }
                        if caller.is_some_and(|(start, _)| depth <= start) {
                            caller = None;
                        }
                    }
                    _ => (),
                }
            }
        }
    }
}

pub(super) fn analyze(
    root: &Path,
    path: &str,
    symbol: &str,
    revision: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    ensure!(
        !path.is_empty() || !symbol.is_empty(),
        "Choose a source file or symbol"
    );
    ensure!(
        symbol.is_empty() || identifier(symbol),
        "Enter one identifier"
    );
    let mut remaining = TOTAL;
    let primary;
    let mut names = BTreeSet::new();
    let mut hits = Matches::default();
    let mut fingerprint = Sha256::new();
    fingerprint.update(root.as_os_str().as_encoded_bytes());
    let mut count = 0;
    let mut origin_line = 1;
    let module = if symbol.is_empty() {
        Path::new(path).file_stem().and_then(|s| s.to_str())
    } else {
        names.insert(symbol);
        None
    };
    if !path.is_empty() {
        let (raw, current) = read(root, path, &mut remaining)?;
        ensure!(revision == current, STALE);
        primary = masked(path, &raw);
        if let Some(stem) = module
            && identifier(stem)
        {
            names.insert(stem);
        }
        for (i, line) in primary.lines().enumerate() {
            for (_, name) in declarations(line) {
                if name == symbol {
                    origin_line = i + 1;
                }
                if symbol.is_empty() && names.insert(name) && names.len() >= MAX_SYMBOLS {
                    hits.partial = true;
                    break;
                }
            }
            if hits.partial {
                break;
            }
        }
        hits.collect(path, &raw, &primary, &current, &names, module);
        count += 1;
    }
    fingerprint.update(serde_json::to_vec(&(path, symbol, revision))?);
    let (paths, partial) = inventory(root, "", 2400, cancel)?;
    hits.partial |= partial;
    for candidate in &paths {
        ensure!(!cancel.is_cancelled(), "Canceled");
        if candidate == path {
            continue;
        }
        if remaining == 0 {
            hits.partial = true;
            break;
        }
        let Ok((raw, hash)) = read(root, candidate, &mut remaining) else {
            hits.partial = true;
            continue;
        };
        count += 1;
        fingerprint.update(candidate.as_bytes());
        fingerprint.update(hash.as_bytes());
        if names.len() == 1 && module.is_none() && !raw.contains(symbol) {
            continue;
        }
        hits.collect(
            candidate,
            &raw,
            &masked(candidate, &raw),
            &hash,
            &names,
            module,
        );
    }
    Ok(
        json!({"path":path,"line":origin_line,"symbol":symbol,"revision":revision,"snapshot":hex::encode(fingerprint.finalize()),"scanned":count,"partial":hits.partial,
        "calls":hits.calls, "references":hits.references, "tests":hits.tests}),
    )
}

pub(super) fn require_snapshot(report: &Value, expected: &str) -> Result<()> {
    ensure!(
        report["snapshot"].as_str().context(STALE)? == expected,
        STALE
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impact_distinguishes_calls_tests_and_comments_and_fences_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().canonicalize()?;
        fs::write(
            dir.join("core.rs"),
            "pub fn calculate() {}\n#[cfg(test)]\nmod tests { fn t() { calculate(); } }\n",
        )?;
        fs::write(
            dir.join("caller.rs"),
            "// calculate()\nfn compute() {\n let s = \"calculate()\";\n recalculate();\n calculate ();\n}\nuse core::calculate;",
        )?;
        fs::write(dir.join("math_test.py"), "# calculate()\ncalculate()\n")?;
        let token = CancellationToken::new();
        let data = symbols(&dir, "core.rs")?;
        let scan = || {
            analyze(
                &dir,
                "core.rs",
                "calculate",
                data["revision"].as_str().unwrap(),
                &token,
            )
        };
        let report = scan()?;
        assert_eq!(report["calls"].as_array().unwrap().len(), 1);
        assert_eq!(report["calls"][0]["caller"], "compute");
        assert_eq!(report["calls"][0]["line"], 5);
        assert_eq!(report["references"][0]["line"], 1);
        assert_eq!(report["references"][1]["line"], 7);
        assert_eq!(report["tests"].as_array().unwrap().len(), 2);
        fs::write(dir.join("caller.rs"), "fn changed() {}")?;
        assert!(require_snapshot(&scan()?, report["snapshot"].as_str().unwrap()).is_err());
        fs::write(dir.join("core.rs"), "fn other() {}")?;
        assert!(scan().is_err());
        Ok(())
    }

    #[test]
    fn impact_path_finds_imports_and_limits_large_inputs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        fs::write(dir.join("util.ts"), "export function fold() {}")?;
        fs::write(
            dir.join("other.ts"),
            "import * as x from './util';\nx.fold();",
        )?;
        fs::write(dir.join("large.ts"), vec![b'a'; PER_FILE + 1])?;
        let data = symbols(&dir, "util.ts")?;
        let cancel = CancellationToken::new();
        let result = analyze(
            &dir,
            "util.ts",
            "",
            data["revision"].as_str().unwrap(),
            &cancel,
        )?;
        assert_eq!(result["references"][0]["line"], 1);
        assert_eq!(result["calls"][0]["symbol"], "fold");
        assert_eq!(result["partial"], true);
        for name in [
            "../util.ts",
            "/etc/util.ts",
            "a\\b.ts",
            ".git/config.rs",
            "credentials.ts",
            "node_modules/x.ts",
            "x#L5.rs",
        ] {
            assert!(!source(name));
        }
        cancel.cancel();
        assert!(files(&dir, "", &cancel).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn impact_refuses_linked_sources() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        fs::write(other.path().join("other.rs"), "pub fn private() {}")?;
        std::os::unix::fs::symlink(other.path(), temp.path().join("linked"))?;
        assert!(symbols(temp.path(), "linked/other.rs").is_err());
        Ok(())
    }
}
