//! Evidence is the owner-selected file list, not a repository crawl. Never run a
//! package manager, test command, Git filter or project hook during a review.
use super::{Plan, profiles};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

const FILE_BYTES: usize = 512 * 1024;
const EXCERPT: usize = 6144;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Root {
    path: PathBuf,
    identity: String,
}

fn identity(meta: &std::fs::Metadata) -> Result<String> {
    ensure!(meta.is_dir(), "Invalid maintenance directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!("{}:{}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(format!("{:?}", meta.created()?))
    }
}

impl Root {
    pub(super) async fn resolve(cwd: &str) -> Result<Self> {
        let path = tokio::fs::canonicalize(cwd).await?;
        let identity = identity(&tokio::fs::metadata(&path).await?)?;
        Ok(Self { path, identity })
    }

    pub(super) fn outside(&self, path: &Path) -> bool {
        !path.starts_with(&self.path)
    }

    #[cfg(unix)]
    fn open(&self, path: &str) -> Result<File> {
        use nix::{
            fcntl::{OFlag, openat},
            sys::stat::Mode,
        };
        use std::os::unix::fs::MetadataExt;
        let mut file = File::open(&self.path)?;
        ensure!(
            identity(&file.metadata()?)? == self.identity,
            "Session or directory changed"
        );
        for part in path.split('/') {
            file = File::from(openat(
                &file,
                part,
                OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
                Mode::empty(),
            )?);
        }
        ensure!(file.metadata()?.nlink() == 1, "Linked maintenance file");
        Ok(file)
    }

    #[cfg(not(unix))]
    fn open(&self, path: &str) -> Result<File> {
        ensure!(
            identity(&self.path.metadata()?)? == self.identity,
            "Session or directory changed"
        );
        let mut current = self.path.clone();
        for part in path.split('/') {
            current.push(part);
            ensure!(
                !current.symlink_metadata()?.is_symlink(),
                "Linked maintenance file"
            );
        }
        ensure!(
            current.canonicalize()? == current,
            "Linked maintenance file"
        );
        Ok(File::open(current)?)
    }
}

pub(super) fn safe(text: &str) -> bool {
    // Generic token assignments and registry auth keys also occur in logs
    // without an Authorization header. Reject the whole sample, not one line.
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)-----BEGIN .*PRIVATE KEY|\b(?:authorization|cookie|password|passwd|api[_-]?key|secret|token|_auth(?:token)?|accesskey|clientsecret|authtoken|access[_-]?token|\w+[_-](?:token|secret|password))['"]?\s*[:=]|"#,
            r"\bbearer\s+\S+|\b(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|ASIA|AIza)[a-z0-9_-]{8,}|://[^/\s@]+@|<[/!]?(?:passession-memory|psess-system|paseo-system)|\$\$SEC\d+\$\$"
        )).expect("credential pattern")
    });
    !text.chars().any(|c| {
        (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
    }) && !SECRET.is_match(text)
}

fn package(name: &str) -> Option<(&str, &str)> {
    let (registry, id) = name.split_once(':')?;
    (matches!(registry, "npm" | "cargo" | "pypi")
        && id.len() <= 128
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)))
    .then_some((registry, id))
}

pub(super) fn validate(files: &[String], packages: &[String]) -> Result<()> {
    profiles::validate_files(files)?;
    ensure!(
        (1..=8).contains(&files.len())
            && files.iter().all(|file| {
                let lower = file.to_ascii_lowercase();
                !lower.split('/').any(|part| {
                    part.starts_with('.') || part.contains("secret") || part.contains("credential")
                }) && matches!(
                    lower.rsplit('.').next(),
                    Some(
                        "rs" | "c"
                            | "h"
                            | "cpp"
                            | "hpp"
                            | "cs"
                            | "go"
                            | "py"
                            | "java"
                            | "kt"
                            | "swift"
                            | "js"
                            | "jsx"
                            | "ts"
                            | "tsx"
                            | "mjs"
                            | "vue"
                            | "rb"
                            | "php"
                            | "dart"
                            | "json"
                            | "toml"
                            | "xml"
                            | "lock"
                            | "mod"
                            | "sum"
                            | "yaml"
                            | "yml"
                            | "txt"
                            | "log"
                            | "gradle"
                            | "kts"
                    )
                )
            }),
        "Choose 1–8 source, manifest or diagnostic files without hidden paths"
    );
    ensure!(
        packages.len() <= 5
            && packages
                .iter()
                .enumerate()
                .all(|(i, name)| package(name).is_some() && !packages[..i].contains(name)),
        "Choose up to 5 unique public packages (npm:name, cargo:name or pypi:name)"
    );
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Source {
    pub(super) path: String,
    pub(super) digest: String,
    truncated: bool,
    changed: Option<bool>,
    diagnostics: usize,
    previous_diagnostics: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct Sample {
    pub(super) source: Source,
    pub(super) excerpt: String,
}

fn sample(root: &Root, path: &str, previous: &[Source]) -> Result<Sample> {
    static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(warning[:\[]|error[:\[]|failed\b|panic(?:ked)?\b|regression\b)")
            .expect("diagnostic pattern")
    });
    let file = root.open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= FILE_BYTES as u64,
        "Unsupported maintenance file"
    );
    let mut text = String::new();
    file.take(FILE_BYTES as u64 + 1).read_to_string(&mut text)?;
    ensure!(
        !text.trim().is_empty() && text.len() <= FILE_BYTES && safe(&text),
        "Empty, oversized or sensitive evidence"
    );
    let digest = hex::encode(Sha256::digest(&text));
    let prior = previous.iter().find(|s| s.path == path);
    let diagnostics = text
        .lines()
        .filter(|line| DIAGNOSTIC.is_match(line))
        .count();
    let truncated = text.len() > EXCERPT;
    if truncated {
        let end = text.floor_char_boundary(EXCERPT / 2);
        let tail = text.ceil_char_boundary(text.len() - EXCERPT / 2);
        text.replace_range(end..tail, "\n[… omitted …]\n");
        text.shrink_to_fit();
    }
    Ok(Sample {
        source: Source {
            path: path.to_owned(),
            truncated,
            diagnostics,
            previous_diagnostics: prior.map(|s| s.diagnostics),
            changed: prior.map(|s| s.digest != digest),
            digest,
        },
        excerpt: text,
    })
}

pub(super) async fn read(plan: &Plan, previous: Vec<Source>) -> Result<Vec<Sample>> {
    let files = plan.settings.files.clone();
    let root = plan.root.clone();
    tokio::task::spawn_blocking(move || files.iter().map(|p| sample(&root, p, &previous)).collect())
        .await?
}

#[derive(Serialize, Deserialize)]
pub(super) struct Version {
    package: String,
    version: Option<String>,
}

// Only explicitly entered names leave the host. No URLs from manifests or
// redirects, and a failed lookup is never interpreted as 'up to date'.
async fn version(client: &reqwest::Client, name: &str) -> Result<String> {
    let (registry, id) = package(name).context("Invalid package")?;
    let (url, pointer) = match registry {
        "npm" => (
            format!("https://registry.npmjs.org/{id}/latest"),
            "/version",
        ),
        "cargo" => (
            format!("https://crates.io/api/v1/crates/{id}"),
            "/crate/max_stable_version",
        ),
        _ => (format!("https://pypi.org/pypi/{id}/json"), "/info/version"),
    };
    let mut response = client.get(url).send().await?.error_for_status()?;
    ensure!(response.status().is_success(), "Package lookup redirected");
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 2 * 1024 * 1024,
            "Registry response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    let data: serde_json::Value = serde_json::from_slice(&bytes)?;
    let found = data
        .pointer(pointer)
        .and_then(|v| v.as_str())
        .context("Missing version")?;
    ensure!(
        !found.is_empty()
            && found.len() <= 80
            && found
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)),
        "Invalid package version"
    );
    Ok(found.into())
}

pub(super) async fn versions(names: &[String]) -> Result<Vec<Version>> {
    if names.is_empty() {
        return Ok(vec![]);
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Passession-upkeep/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let mut versions = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        if i != 0 && name.starts_with("cargo:") {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        versions.push(Version {
            package: name.clone(),
            version: version(&client, name).await.ok(),
        });
    }
    Ok(versions)
}
