//! Resolve only static local references against the in-memory file inventory.
//! Imports never become filesystem queries, even for deleted or renamed files.
use super::{Checkout, Filter, Target};
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};

pub(super) const JS: &[&str] = &["js", "ts", "jsx", "tsx", "mjs", "cjs", "mts", "cts"];

pub(super) fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn join(dir: &str, item: &str) -> String {
    if dir.is_empty() {
        item.to_owned()
    } else if item.is_empty() {
        dir.to_owned()
    } else {
        format!("{dir}/{item}")
    }
}

/// Cargo defaults only. Explicit custom targets are left as gaps rather than
/// running an entire package to compensate for an unknown module name.
struct Package {
    name: String,
    library: bool,
    binary: bool,
}

pub(super) struct Packages {
    roots: HashMap<String, Package>,
    crates: HashMap<String, String>,
}

impl Packages {
    pub fn new(tree: &Checkout) -> Self {
        let mut roots = HashMap::new();
        let mut crates = HashMap::new();
        if tree.sources.contains_key("Cargo.toml") {
            for (path, code) in &tree.sources {
                if path.rsplit('/').next() != Some("Cargo.toml") {
                    continue;
                }
                let Ok(manifest) = code.parse::<toml::Table>() else {
                    continue;
                };
                let Some(name) = manifest
                    .get("package")
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                else {
                    continue;
                };
                let root = parent(path);
                let library = tree.sources.contains_key(&join(root, "src/lib.rs"));
                let binary = tree.sources.contains_key(&join(root, "src/main.rs"));
                if library {
                    let lib = manifest
                        .get("lib")
                        .and_then(|v| v.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(name);
                    crates.insert(lib.replace('-', "_"), root.to_owned());
                }
                roots.insert(
                    root.to_owned(),
                    Package {
                        name: name.to_owned(),
                        library,
                        binary,
                    },
                );
            }
        }
        Self { roots, crates }
    }

    fn package<'a>(&'a self, path: &'a str) -> Option<(&'a str, &'a Package)> {
        let mut dir = parent(path);
        loop {
            if let Some(package) = self.roots.get(dir) {
                return Some((dir, package));
            }
            if dir.is_empty() {
                return None;
            }
            dir = parent(dir);
        }
    }

    pub fn target(&self, path: &str, unit: bool) -> Option<Filter> {
        let (root, package) = self.package(path)?;
        let relative = path[root.len()..].trim_start_matches('/');
        let mut module = String::new();
        let target = if let Some(file) = relative.strip_prefix("tests/") {
            let name = file
                .strip_suffix("/main.rs")
                .or_else(|| file.strip_suffix(".rs"))?;
            if name.contains('/') {
                return None;
            }
            Target::Integration(name.into())
        } else if unit {
            let file = relative.strip_prefix("src/")?.strip_suffix(".rs")?;
            if let Some(bin) = file.strip_prefix("bin/") {
                Target::Binary(bin.strip_suffix("/main").unwrap_or(bin).into())
            } else if file == "main" {
                Target::Binary(package.name.clone())
            } else {
                if file != "lib" {
                    module = file.strip_suffix("/mod").unwrap_or(file).replace('/', "::");
                }
                if package.library {
                    Target::Library
                } else if package.binary {
                    Target::Binary(package.name.clone())
                } else {
                    return None;
                }
            }
        } else {
            return None;
        };
        Some(Filter::Cargo {
            package: package.name.clone(),
            target,
            module,
        })
    }
}

pub(super) struct Links<'a> {
    pub index: &'a HashMap<&'a str, usize>,
    pub edges: Vec<usize>,
    pub partial: bool,
}

impl Links<'_> {
    fn add(&mut self, file: &str) -> bool {
        if let Some(&index) = self.index.get(file) {
            if self.edges.len() >= 256 {
                self.partial = true;
            } else {
                self.edges.push(index);
            }
            true
        } else {
            false
        }
    }

    pub fn js(&mut self, path: &str, code: &str) {
        static REF: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?s:/\*.*?\*/)|//[^\n]*|\b(?:from\s*|import\s*\(?\s*|require\s*\(\s*)["'](\.{1,2}/[^"'\r\n\\]{1,384})["']|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\])*`"#).unwrap()
        });
        for found in REF.captures_iter(code) {
            if self.partial {
                break;
            }
            let Some(import) = found.get(1) else {
                continue;
            };
            let mut dir = parent(path);
            let mut item = import.as_str();
            while let Some(rest) = item.strip_prefix("../") {
                if dir.is_empty() {
                    break;
                }
                dir = parent(dir);
                item = rest;
            }
            let full = join(dir, item.trim_start_matches("./"));
            if self.add(&full) {
                continue;
            }
            let base = full.strip_suffix(".js").unwrap_or(&full);
            if !JS.iter().any(|ext| self.add(&format!("{base}.{ext}"))) {
                let _ = JS
                    .iter()
                    .any(|ext| self.add(&format!("{base}/index.{ext}")));
            }
        }
    }

    fn py_module(&mut self, dir: &str, item: &str) -> bool {
        let full = join(dir, &item.replace('.', "/"));
        self.add(&format!("{full}.py")) || self.add(&join(&full, "__init__.py"))
    }

    pub fn python(&mut self, path: &str, code: &str) {
        static SKIP: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(?s:""".*?"""|'''.*?''')|#[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'"#,
            )
            .unwrap()
        });
        static IMPORT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?m)^\s*(?:from\s+([.\w]+)\s+)?import\s+(\([^)]*\)|[^;\n]+)").unwrap()
        });
        let code = SKIP.replace_all(code, " ");
        for found in IMPORT.captures_iter(&code) {
            let module = found.get(1).map_or("", |m| m.as_str());
            let relative = module.starts_with('.');
            let mut dir = if relative { parent(path) } else { "" };
            let base = module.trim_start_matches('.');
            for _ in 1..(module.len() - base.len()) {
                dir = parent(dir);
            }
            if !base.is_empty() && !self.py_module(dir, base) && !relative {
                self.py_module("src", base);
            }
            for entry in found[2].trim_matches(['(', ')']).split(',') {
                if self.partial {
                    return;
                }
                let Some(item) = entry.split_whitespace().next() else {
                    continue;
                };
                if item.len() + module.len() > 384 {
                    self.partial = true;
                    return;
                }
                let name = if base.is_empty() {
                    item.to_owned()
                } else {
                    format!("{base}.{item}")
                };
                if !self.py_module(dir, &name) && !relative {
                    self.py_module("src", &name);
                }
            }
        }
    }

    fn rust_module(&mut self, path: &str) -> bool {
        self.add(&format!("{path}.rs")) || self.add(&format!("{path}/mod.rs"))
    }

    pub fn rust(&mut self, path: &str, code: &str, packages: &Packages) -> bool {
        static SKIP: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"(?s:/\*.*?\*/)|//[^\n]*|"(?:\\.|[^"\\])*""#).unwrap());
        static TEST: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"#\s*\[\s*(?:\w+::)*test\b").unwrap());
        static REF: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\bmod\s+(\w+)\s*;|\b((?:\w+::)+(?:\w+|\*|\{[^{};]*\}))").unwrap()
        });
        let code = SKIP.replace_all(code, " ");
        let source = join(packages.package(path).map_or("", |(dir, _)| dir), "src");
        let module = match path.rsplit('/').next() {
            Some("mod.rs" | "lib.rs" | "main.rs") => parent(path),
            _ => path.trim_end_matches(".rs"),
        };
        if path.ends_with("/tests.rs") {
            self.rust_module(parent(path));
        }
        for found in REF.captures_iter(&code) {
            if self.partial {
                break;
            }
            if let Some(child) = found.get(1) {
                self.rust_module(&join(module, child.as_str()));
                continue;
            }
            let reference = &found[2];
            if reference.len() > 1024 {
                self.partial = true;
                break;
            }
            let (first, mut suffix) = reference.split_once("::").unwrap();
            let dir = match first {
                "crate" => source.clone(),
                "self" => module.into(),
                "super" => {
                    let mut dir = parent(module);
                    while let Some(rest) = suffix.strip_prefix("super::") {
                        dir = parent(dir);
                        suffix = rest;
                    }
                    dir.into()
                }
                key if packages.crates.contains_key(key) => join(&packages.crates[key], "src"),
                _ => {
                    let local = join(module, first);
                    if !self.rust_module(&local) {
                        continue;
                    }
                    local
                }
            };
            let (prefix, names) = suffix
                .split_once('{')
                .map_or(("", suffix), |(prefix, names)| {
                    (prefix, names.trim_end_matches('}'))
                });
            for name in names.split(',') {
                let item = name.split_whitespace().next().unwrap_or("");
                let mut candidate = join(&dir, &format!("{prefix}{item}").replace("::", "/"));
                while candidate.len() > dir.len() {
                    if self.rust_module(&candidate) {
                        break;
                    }
                    candidate.truncate(parent(&candidate).len());
                }
                if candidate == dir {
                    if dir.ends_with("/src") || dir == "src" {
                        self.add(&join(&dir, "lib.rs"));
                    } else {
                        self.rust_module(&dir);
                    }
                }
            }
        }
        TEST.is_match(&code)
    }
}
