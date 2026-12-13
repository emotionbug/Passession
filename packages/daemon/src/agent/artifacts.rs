//! A shelf of host file references, never a copy of a workspace or its file contents.
use super::{AgentManager, required, storage, text};
use crate::{files, transport::RequestContext};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{BufReader, ErrorKind, Read},
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

const MAX_PATH: usize = 1024;
const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PINS: usize = 128;
const MAX_STORE: u64 = 384 * 1024;
const MAX_OUTPUTS: usize = 144;
const MAX_WRITES: usize = 64;
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);

#[derive(Serialize, Deserialize)]
struct Pin {
    id: String,
    session: String,
    path: String,
}

fn read_pins(path: &Path) -> Result<Vec<Pin>> {
    let file = match files::open_no_follow(path) {
        Ok(file) => file,
        Err(error) => {
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::NotFound)
            {
                return Ok(Vec::new());
            }
            return Err(error);
        }
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_STORE,
        "Invalid result library"
    );
    let pins: Vec<Pin> = serde_json::from_reader(BufReader::new(file).take(MAX_STORE + 1))?;
    ensure!(pins.len() <= MAX_PINS, "Too many saved results");
    Ok(pins)
}

struct Root {
    cwd: PathBuf,
    canonical: PathBuf,
}

impl Root {
    fn new(cwd: PathBuf, workspace: &Path) -> Result<Self> {
        ensure!(
            cwd.is_absolute() && workspace.is_absolute(),
            "Invalid directory"
        );
        let canonical = fs::canonicalize(&cwd)?;
        ensure!(
            canonical.is_dir() && canonical.starts_with(fs::canonicalize(workspace)?),
            "Session directory is outside the project checkout"
        );
        Ok(Self { cwd, canonical })
    }

    // Return one slash-relative spelling on every host. Do not canonicalize away
    // a parent traversal, a symlink, a Windows drive prefix or a file-tab fragment.
    fn relative(&self, input: &str) -> Option<String> {
        let path = Path::new(input);
        let path = if path.is_absolute() {
            path.strip_prefix(&self.cwd)
                .or_else(|_| path.strip_prefix(&self.canonical))
                .ok()?
        } else {
            path
        };
        let mut result = String::new();
        for part in path.components() {
            let name = match part {
                Component::CurDir => continue,
                Component::Normal(name) => name.to_str()?,
                _ => return None,
            };
            if name.starts_with('.')
                || name == "~"
                || name.trim() != name
                || name.ends_with('.')
                || name.contains([':', '\\'])
                || name.contains("#L")
                || name.chars().any(char::is_control)
                || name.len() > 255
            {
                return None;
            }
            let lower = name.to_ascii_lowercase();
            if matches!(lower.as_str(), "node_modules" | "vendor" | "__pycache__")
                || lower.split(['.', '-', '_']).any(|s| {
                    matches!(
                        s,
                        "credential"
                            | "credentials"
                            | "secret"
                            | "secrets"
                            | "password"
                            | "passwords"
                            | "token"
                            | "tokens"
                            | "apikey"
                            | "auth"
                            | "cookie"
                            | "cookies"
                            | "keychain"
                    )
                })
            {
                return None;
            }
            if !result.is_empty() {
                result.push('/');
            }
            result.push_str(name);
            if result.len() > MAX_PATH {
                return None;
            }
        }
        (!result.is_empty()).then_some(result)
    }

    fn checked(&self, relative: &str) -> Result<PathBuf> {
        let mut path = self.canonical.clone();
        for name in relative.split('/') {
            path.push(name);
            let meta = fs::symlink_metadata(&path)?;
            ensure!(!meta.is_symlink(), "Linked paths are not results");
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                ensure!(
                    meta.file_attributes() & 0x400 == 0,
                    "Linked paths are not results"
                );
            }
        }
        ensure!(
            fs::canonicalize(&path)?.starts_with(&self.canonical),
            "Result outside checkout"
        );
        Ok(path)
    }

    fn inspect(&self, relative: &str) -> Result<Value> {
        let kind = category(relative).context("Unsupported result type")?;
        let path = self.checked(relative)?;
        ensure!(fs::symlink_metadata(&path)?.is_file(), "Not a regular file");
        let file = files::open_no_follow(&path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_BYTES,
            "Result exceeds 2 GB or is not a file"
        );
        let modified = meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis();
        Ok(
            json!({"path":relative, "kind":kind, "size":meta.len(), "modified":modified,
            "revision":files::revision(&file, &meta)?}),
        )
    }
}

fn category(path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next()?;
    let ext = name.rsplit_once('.')?.1;
    Some(match ext {
        "apk" | "aab" | "ipa" | "exe" | "msi" | "deb" | "rpm" | "dmg" | "pkg" | "appimage"
        | "zip" | "tar" | "gz" | "tgz" | "xz" | "7z" | "jar" | "whl" | "zst" => "build",
        "svg" | "mmd" | "mermaid" | "drawio" | "puml" | "plantuml" | "dot" | "excalidraw" => {
            "diagram"
        }
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "avif" | "heic" | "bmp" => "image",
        "log" | "trace" | "jsonl" => "log",
        "html" | "htm" | "csv" | "tsv" => "report",
        "pdf" | "md" | "markdown" | "mdx" | "txt" | "doc" | "docx" | "xlsx" | "pptx" | "odt"
        | "ods" | "rtf" | "json" | "xml" | "rst" | "tex" | "epub" => {
            if [
                "report",
                "coverage",
                "junit",
                "summary",
                "test-results",
                "benchmark",
            ]
            .iter()
            .any(|s| lower.contains(s))
            {
                "report"
            } else {
                "document"
            }
        }
        _ => return None,
    })
}

// Only structured, completed changes establish attribution. Shell output, commands,
// pasted paths and read tools are neither an index nor proof the session wrote a file.
fn writes(root: &Root, page: &Value) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for row in page["rows"].as_array().into_iter().flatten().rev() {
        let item = &row["item"];
        let detail = &item["detail"];
        if item["type"] != "tool_call" || item["status"] != "completed" {
            continue;
        }
        let mut add = |value: &Value| {
            if paths.len() < MAX_WRITES
                && let Some(path) = value.as_str().and_then(|p| root.relative(p))
                && category(&path).is_some()
            {
                paths.insert(path);
            }
        };
        if matches!(text(detail, "type"), Some("write" | "edit")) {
            add(&detail["filePath"]);
            for extra in item["metadata"]["additionalEditPaths"]
                .as_array()
                .into_iter()
                .flatten()
                .take(MAX_WRITES)
            {
                add(extra);
            }
        } else if item["name"] == "apply_patch" && detail["type"] == "unknown" {
            for file in detail["output"]["files"]
                .as_array()
                .into_iter()
                .flatten()
                .take(MAX_WRITES)
            {
                if file["kind"] != "delete" {
                    add(&file["path"]);
                }
            }
        }
        if paths.len() >= MAX_WRITES {
            break;
        }
    }
    paths
}

// Never descend from the project root into arbitrary source or dependency trees.
const OUTPUTS: &[&str] = &[
    "artifacts",
    "screenshots",
    "reports",
    "diagrams",
    "logs",
    "results",
    "output",
    "outputs",
    "out",
    "dist",
    "build/outputs",
    "app/build/outputs",
    "android/app/build/outputs",
    "test-results",
    "playwright-report",
    "coverage",
    "target/release",
    "build",
    "",
];

fn outputs(root: &Root, entries: &mut BTreeMap<String, Value>) -> bool {
    let mut dirs: VecDeque<_> = OUTPUTS.iter().map(|d| (d.to_string(), 0)).collect();
    let mut budget = 2048usize;
    let mut found = 0;
    let mut partial = false;
    while let Some((dir, depth)) = dirs.pop_front() {
        let path = if dir.is_empty() {
            root.canonical.clone()
        } else if let Ok(path) = root.checked(&dir) {
            path
        } else {
            continue;
        };
        let Ok(children) = fs::read_dir(path) else {
            continue;
        };
        for child in children {
            if budget == 0 || found == MAX_OUTPUTS {
                return true;
            }
            budget -= 1;
            let Ok(child) = child else { continue };
            let Some(relative) = child.path().to_str().and_then(|s| root.relative(s)) else {
                continue;
            };
            let Ok(ty) = child.file_type() else { continue };
            let shallow = matches!(dir.as_str(), "" | "target/release" | "build");
            if ty.is_dir() && !shallow {
                if depth < 4 && dirs.len() < 96 {
                    dirs.push_back((relative, depth + 1));
                } else {
                    partial = true;
                }
                continue;
            }
            if !ty.is_file() || entries.contains_key(&relative) {
                continue;
            }
            let Some(kind) = category(&relative) else {
                continue;
            };
            if dir.is_empty() {
                let lower = relative.to_ascii_lowercase();
                if lower == "index.html"
                    || (kind == "document"
                        && !matches!(
                            lower.rsplit('.').next(),
                            Some("pdf" | "doc" | "docx" | "xlsx" | "pptx" | "odt" | "ods" | "epub")
                        ))
                {
                    continue;
                }
            }
            if let Ok(row) = root.inspect(&relative) {
                entries.insert(relative, row);
                found += 1;
            }
        }
    }
    partial
}

fn list(root: &Root, pins: &[Pin], session: &str, page: Option<&Value>) -> Value {
    let mut entries = BTreeMap::new();
    for pin in pins {
        if root.relative(&pin.path).as_deref() != Some(pin.path.as_str()) {
            continue;
        }
        let row = entries.entry(pin.path.clone()).or_insert_with(|| {
            root.inspect(&pin.path)
                .unwrap_or_else(|_| json!({"path":pin.path,"missing":true}))
        });
        row["saved"] = json!(true);
        if pin.session == session {
            row["pin"] = json!(pin.id);
            row["session"] = json!(true);
        }
    }
    if let Some(page) = page {
        for path in writes(root, page) {
            if let Some(row) = entries.get_mut(&path) {
                row["session"] = json!(true);
            } else if let Ok(mut row) = root.inspect(&path) {
                row["session"] = json!(true);
                entries.insert(path, row);
            }
        }
    }
    let partial = outputs(root, &mut entries);
    let mut result = json!({"partial":partial, "historyUnavailable":page.is_none()});
    result["items"] = Value::Array(entries.into_values().collect());
    result
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let action = required(input, "action")?;
    let id = required(agent, "id")?;
    let session = hex::encode(Sha256::digest(id.as_bytes()));
    let cwd = PathBuf::from(required(agent, "cwd")?);
    let checkout = PathBuf::from(required(workspace, "cwd")?);
    let root = tokio::task::spawn_blocking(move || Root::new(cwd, &checkout)).await??;
    let key = format!(
        "{}\0{}\0{}",
        required(workspace, "projectId")?,
        required(agent, "workspaceId")?,
        root.canonical.to_str().context("Invalid directory name")?
    );
    let key = hex::encode(Sha256::digest(key.as_bytes()));
    let index = manager
        .app()?
        .home
        .join("agent-artifacts")
        .join(format!("{key}.json"));
    if action == "list" {
        let page = manager
            .observe_timeline(id, &json!({"direction":"tail", "limit":160}))
            .await
            .ok();
        return tokio::task::spawn_blocking(move || {
            let pins = read_pins(&index)?;
            Ok(list(&root, &pins, &session, page.as_ref()))
        })
        .await?;
    }
    ensure!(
        matches!(action, "add" | "remove" | "resolve"),
        "Unknown result library action"
    );
    let path = if action == "remove" {
        None
    } else {
        let input_path = required(input, "path")?;
        ensure!(input_path.len() <= 4096, "Result path is too long");
        let path = root
            .relative(input_path)
            .context("Choose a result inside this directory")?;
        let row = tokio::task::spawn_blocking(move || root.inspect(&path)).await??;
        if action == "resolve" || input.get("revision").is_some() {
            ensure!(
                required(input, "revision")? == required(&row, "revision")?,
                "Result changed. Refresh the library before using it."
            );
        }
        if action == "resolve" {
            return Ok(row);
        }
        Some(required(&row, "path")?.to_owned())
    };
    let _guard = LOCKS.lock(&key).await;
    ensure!(context.is_live(), "Connection closed");
    let source = index.clone();
    let mut pins = tokio::task::spawn_blocking(move || read_pins(&source)).await??;
    if let Some(path) = path {
        if !pins.iter().any(|p| p.path == path && p.session == session) {
            ensure!(
                pins.len() < MAX_PINS,
                "Remove a saved result before adding another"
            );
            pins.push(Pin {
                id: uuid::Uuid::new_v4().to_string(),
                session,
                path,
            });
        } else {
            return Ok(json!({"saved":true}));
        }
    } else {
        let pin = required(input, "pin")?;
        let pos = pins
            .iter()
            .position(|p| p.id == pin && p.session == session)
            .context("Saved result is no longer available")?;
        pins.remove(pos);
    }
    let bytes = serde_json::to_vec(&pins)?;
    ensure!(
        bytes.len() as u64 <= MAX_STORE,
        "Result library is too large"
    );
    storage::atomic_bytes(&index, &bytes).await?;
    Ok(json!({"saved":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_successful_structured_results_belong_to_the_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Root::new(temp.path().into(), temp.path())?;
        let page = json!({"rows":[
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"write","filePath":temp.path().join("report.md")}}},
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"edit","filePath":"a.mmd"},"metadata":{"additionalEditPaths":["b.svg","../outside.png"]}}},
            {"item":{"type":"tool_call","name":"apply_patch","status":"completed","detail":{"type":"unknown","output":{"files":[{"path":"c.pdf"},{"path":"gone.md","kind":"delete"}]}}}},
            {"item":{"type":"tool_call","status":"failed","detail":{"type":"write","filePath":"failed.md"}}},
            {"item":{"type":"tool_call","status":"completed","detail":{"type":"read","filePath":"read.md"}}},
            {"item":{"type":"assistant_message","text":"I wrote claimed.md"}}
        ]});
        assert_eq!(
            writes(&root, &page),
            BTreeSet::from([
                "a.mmd".into(),
                "b.svg".into(),
                "c.pdf".into(),
                "report.md".into()
            ])
        );
        Ok(())
    }

    #[test]
    fn project_results_exclude_sources_and_other_sessions_cannot_remove_a_pin() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path();
        let root = Root::new(cwd.into(), cwd)?;
        fs::create_dir_all(cwd.join("artifacts/native"))?;
        fs::create_dir(cwd.join("src"))?;
        for path in [
            "artifacts/native/test.APK",
            "src/design.svg",
            "README.md",
            "secrets.json",
        ] {
            fs::write(cwd.join(path), b"body")?;
        }
        let pins = [Pin {
            id: "pin".into(),
            session: "other".into(),
            path: "src/design.svg".into(),
        }];
        let catalog = list(&root, &pins, "active", None);
        let rows = catalog["items"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["kind"], "build");
        assert_eq!(rows[1]["saved"], true);
        assert!(rows[1]["pin"].is_null() && rows[1]["session"].is_null());
        assert!(!catalog.to_string().contains("body"));
        assert!(root.relative("secrets.json").is_none());
        assert!(root.relative(".env.json").is_none());
        assert!(root.relative("a/../../b.log").is_none());
        assert!(root.relative("~/outside.log").is_none());
        assert!(root.relative("a.md#L1").is_none());
        Ok(())
    }

    #[test]
    fn deleted_saved_results_remain_removable_and_large_files_are_not_offered() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = Root::new(temp.path().into(), temp.path())?;
        fs::File::create(temp.path().join("huge.zip"))?.set_len(MAX_BYTES + 1)?;
        let pins = [Pin {
            id: "pin".into(),
            session: "active".into(),
            path: "gone.log".into(),
        }];
        let catalog = list(&root, &pins, "active", None);
        assert_eq!(catalog["items"].as_array().unwrap().len(), 1);
        assert_eq!(catalog["items"][0]["missing"], true);
        assert_eq!(catalog["items"][0]["pin"], "pin");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn result_discovery_never_follows_leaf_or_directory_links() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let root = Root::new(temp.path().into(), temp.path())?;
        let other = outside.path().join("private.png");
        fs::write(&other, b"private")?;
        std::os::unix::fs::symlink(outside.path(), temp.path().join("reports"))?;
        std::os::unix::fs::symlink(&other, temp.path().join("leaf.png"))?;
        assert!(root.relative(other.to_str().unwrap()).is_none());
        assert!(root.inspect("reports/private.png").is_err());
        assert!(root.inspect("leaf.png").is_err());
        assert_eq!(list(&root, &[], "active", None)["items"], json!([]));
        Ok(())
    }
}
