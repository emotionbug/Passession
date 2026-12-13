//! Reading a manifest never invokes its package manager. Compiling/listing tests
//! is executable project code, so it uses the same review path as running them.
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{path::Path, sync::LazyLock};
use tokio::{fs, io::AsyncReadExt};

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum Suite {
    Cargo { workspace: bool },
    Pytest,
    Npm(String),
    Focused(Focus),
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(in crate::agent) enum Target {
    Library,
    Binary(String),
    Integration(String),
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(in crate::agent) enum Filter {
    Cargo {
        package: String,
        target: Target,
        module: String,
    },
    Pytest,
    Npm {
        script: String,
        runner: String,
    },
}

/// Commands selected by the host's static analysis, never by client arguments.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(in crate::agent) struct Focus {
    pub file: String,
    pub filter: Filter,
}

fn safe_file(path: &str) -> bool {
    !path.starts_with('-')
        && path.len() <= 384
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

impl Focus {
    pub(in crate::agent) fn valid(&self) -> bool {
        let ident = |s: &str| {
            !s.is_empty()
                && !s.starts_with('-')
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        };
        if !safe_file(&self.file) {
            return false;
        }
        match &self.filter {
            Filter::Pytest => self.file.ends_with(".py"),
            Filter::Cargo {
                package,
                target,
                module,
            } => {
                let valid_target = match target {
                    Target::Library => true,
                    Target::Binary(name) | Target::Integration(name) => ident(name),
                };
                self.file.ends_with(".rs")
                    && ident(package)
                    && valid_target
                    && (module.is_empty() || module.split("::").all(ident))
            }
            Filter::Npm { script, runner } => {
                (script == "test" || script.starts_with("test:"))
                    && script.len() <= 80
                    && script
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b":._-".contains(&b))
                    && matches!(
                        runner.as_str(),
                        "jest" | "vitest" | "vitest run" | "node --test" | "mocha"
                    )
            }
        }
    }

    pub(in crate::agent) fn command(&self) -> String {
        match &self.filter {
            Filter::Pytest => format!("{} -q {}", Suite::Pytest.command(), self.file),
            Filter::Cargo {
                package,
                target,
                module,
            } => {
                let target = match target {
                    Target::Library => "--lib".into(),
                    Target::Binary(name) => format!("--bin {name}"),
                    Target::Integration(name) => format!("--test {name}"),
                };
                let mut command = format!("cargo test -p {package} {target}");
                if !module.is_empty() {
                    command.push_str(&format!(" {module}::"));
                }
                command
            }
            Filter::Npm { script, runner } => {
                let flags = match runner.as_str() {
                    "jest" => " --runTestsByPath",
                    "vitest" => " run",
                    _ => "",
                };
                format!(
                    "{} --{flags} {}",
                    Suite::Npm(script.clone()).command(),
                    self.file
                )
            }
        }
    }
}

impl Suite {
    pub(super) fn command(&self) -> String {
        match self {
            Self::Cargo { workspace: true } => "cargo test --workspace".into(),
            Self::Cargo { workspace: false } => "cargo test".into(),
            Self::Pytest => if cfg!(windows) {
                "python -m pytest"
            } else {
                "python3 -m pytest"
            }
            .into(),
            Self::Npm(script) if script == "test" => "npm test".into(),
            Self::Npm(script) => format!("npm run {script}"),
            Self::Focused(test) => test.command(),
        }
    }

    pub(super) fn supports_cases(&self) -> bool {
        !matches!(self, Self::Npm(_) | Self::Focused(_))
    }

    pub(super) fn valid_case(&self, name: &str) -> bool {
        if name.is_empty() || name.len() > 384 {
            return false;
        }
        match self {
            Self::Cargo { .. } => name.split("::").all(|part| {
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }),
            Self::Pytest => {
                let Some((path, item)) = name.split_once("::") else {
                    return false;
                };
                safe_file(path)
                    && path.ends_with(".py")
                    && !item.is_empty()
                    && item
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-:[]".contains(&b))
            }
            Self::Npm(_) | Self::Focused(_) => false,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Test {
    pub suite: Suite,
    pub collect: bool,
    pub names: Vec<String>,
}

impl Test {
    pub(super) fn command(&self) -> String {
        let mut command = self.suite.command();
        match self.suite {
            Suite::Cargo { .. } if self.collect => command.push_str(" -- --list"),
            Suite::Cargo { .. } if !self.names.is_empty() => command.push_str(" -- --exact"),
            Suite::Pytest if self.collect => command.push_str(" --collect-only -q"),
            Suite::Pytest => command.push_str(" -q"),
            _ => (),
        }
        for name in &self.names {
            command.push(' ');
            command.push_str(name);
        }
        command
    }

    pub(super) async fn validate(&self, root: &Path, suites: &[Suite]) -> Result<()> {
        if let Suite::Focused(focus) = &self.suite {
            ensure!(
                !self.collect && self.names.is_empty() && focus.valid(),
                super::CHANGED
            );
            let present = match &focus.filter {
                Filter::Cargo { .. } => suites.iter().any(|s| matches!(s, Suite::Cargo { .. })),
                Filter::Pytest => suites.contains(&Suite::Pytest),
                Filter::Npm { script, runner } => {
                    let bytes = manifest(root, "package.json")
                        .await?
                        .context(super::CHANGED)?;
                    let package: Value = serde_json::from_slice(&bytes)?;
                    suites.contains(&Suite::Npm(script.clone()))
                        && package["scripts"][script].as_str().map(str::trim)
                            == Some(runner.as_str())
                }
            };
            ensure!(present, super::CHANGED);
            return validate_file(root, &focus.file).await;
        }
        ensure!(
            suites.contains(&self.suite)
                && (!self.collect || (self.names.is_empty() && self.suite.supports_cases())),
            "Test suite changed; refresh first"
        );
        ensure!(
            self.names.len() <= 64 && self.command().len() <= 4096,
            "Too many failed tests; select a smaller set"
        );
        for name in &self.names {
            ensure!(self.suite.valid_case(name), "Invalid test name");
            if self.suite == Suite::Pytest {
                validate_file(root, name.split_once("::").context("Invalid test node")?.0).await?;
            }
        }
        Ok(())
    }
}

async fn validate_file(root: &Path, name: &str) -> Result<()> {
    let path = root.join(name);
    ensure!(
        fs::canonicalize(&path).await? == path && fs::symlink_metadata(&path).await?.is_file(),
        "Test file changed; collect tests again"
    );
    Ok(())
}

pub(super) struct Project {
    pub suites: Vec<Suite>,
    pub manifest: String,
    pub partial: bool,
}

const MAX_MANIFEST: u64 = 512 * 1024;

async fn manifest(root: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let path = root.join(name);
    let meta = match fs::symlink_metadata(&path).await {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    ensure!(
        meta.len() <= MAX_MANIFEST && fs::canonicalize(&path).await?.starts_with(root),
        "Invalid test manifest: {name}"
    );
    let mut bytes = Vec::new();
    fs::File::open(path)
        .await?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "Test manifest is too large"
    );
    Ok(Some(bytes))
}

pub(super) async fn inspect(root: &Path) -> Result<Project> {
    static WORKSPACE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^\s*\[\s*workspace\s*\]").unwrap());
    let mut hash = Sha256::new();
    let mut suites = Vec::new();
    let mut partial = false;
    let mut python = false;
    for name in [
        "Cargo.toml",
        "pytest.ini",
        "pyproject.toml",
        "setup.cfg",
        "requirements.txt",
        "package.json",
    ] {
        let Some(bytes) = manifest(root, name).await? else {
            continue;
        };
        hash.update(name);
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(&bytes);
        match name {
            "Cargo.toml" => suites.push(Suite::Cargo {
                workspace: WORKSPACE.is_match(&String::from_utf8_lossy(&bytes)),
            }),
            "package.json" => {
                let Ok(package) = serde_json::from_slice::<Value>(&bytes) else {
                    partial = true;
                    continue;
                };
                if let Some(scripts) = package["scripts"].as_object() {
                    for (key, body) in scripts {
                        if !(key == "test" || key.starts_with("test:"))
                            || body.as_str().is_none_or(|s| s.trim().is_empty())
                        {
                            continue;
                        }
                        if key.len() > 80
                            || !key
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b":_.-".contains(&b))
                            || suites.len() >= 32
                        {
                            partial = true;
                            continue;
                        }
                        suites.push(Suite::Npm(key.clone()));
                    }
                }
            }
            "pytest.ini" => python = true,
            _ => {
                let text = String::from_utf8_lossy(&bytes);
                python |= text.contains("pytest")
                    || (name == "pyproject.toml" && text.contains("[project]"));
            }
        }
    }
    if python {
        suites.push(Suite::Pytest);
    }
    Ok(Project {
        suites,
        manifest: hex::encode(hash.finalize()),
        partial,
    })
}
