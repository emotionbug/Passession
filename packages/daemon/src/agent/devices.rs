//! Device QA is owner-only and independent of the session's model provider. A
//! preview is a one-shot capability for one connection, device and staged build.
mod artifact;
mod tools;

use super::{AgentManager, desk, required, storage};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use artifact::Staged;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) use artifact::png_reader;
pub(super) use artifact::read_png;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PACKAGE: &str = "sh.paseo.sessions";
const MAX_PNG: u64 = 16 << 20;
const MAX_LOG: u64 = 512 << 10;
const MAX_EVENTS: usize = 100;
const CASES: &[&str] = &["connect", "stream", "resume", "layout", "notifications"];
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);
static PREVIEWS: LazyLock<Mutex<Previews>> = LazyLock::new(Mutex::default);
static RUNNING: LazyLock<Mutex<HashMap<String, CancellationToken>>> = LazyLock::new(Mutex::default);

struct Running(String);
impl Drop for Running {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{feff}')
}

#[derive(Serialize, Deserialize)]
struct Device {
    platform: String,
    id: String,
    name: String,
    state: String,
    simulator: bool,
    transport: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Build {
    package: String,
    path: String,
    version: String,
    code: String,
    sha256: String,
    bytes: u64,
}

struct Picture {
    metadata: Value,
    bytes: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    at: String,
    device: Device,
    build: Build,
    kind: String,
    status: String,
    note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<Value>,
}

#[derive(Default, Serialize, Deserialize)]
struct History {
    revision: String,
    entries: VecDeque<Entry>,
}

impl History {
    async fn load(dir: &Path) -> Result<Self> {
        let file = match tokio::fs::File::open(dir.join("history.json")).await {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let mut data = Vec::new();
        file.take(MAX_LOG + 1).read_to_end(&mut data).await?;
        ensure!(data.len() as u64 <= MAX_LOG, "devices.invalidLog");
        let history: Self = serde_json::from_slice(&data).context("devices.invalidLog")?;
        ensure!(history.entries.len() <= MAX_EVENTS, "devices.invalidLog");
        Ok(history)
    }

    async fn save(&mut self, dir: &Path) -> Result<()> {
        self.revision = Uuid::new_v4().to_string();
        self.entries.truncate(MAX_EVENTS);
        let data = serde_json::to_vec(self)?;
        ensure!(data.len() as u64 <= MAX_LOG, "devices.invalidLog");
        storage::atomic_bytes(&dir.join("history.json"), &data).await
    }

    fn check_receipt(&self, device: &Device, build: &Build, receipt: &str) -> bool {
        if device.platform == "android" {
            return receipt == build.sha256;
        }
        self.entries
            .iter()
            .find(|e| {
                e.device.platform == device.platform
                    && e.device.id == device.id
                    && e.kind == "install"
            })
            .is_some_and(|e| {
                e.status == "pass"
                    && e.build.sha256 == build.sha256
                    && e.receipt.as_deref() == Some(receipt)
            })
    }
}

#[derive(Default)]
struct Previews(HashMap<String, Preview>);
struct Preview {
    token: String,
    created: Instant,
    plan: Value,
}

impl Previews {
    fn issue(&mut self, owner: String, plan: Value) -> Result<String> {
        self.0
            .retain(|_, p| p.created.elapsed() < Duration::from_secs(120));
        ensure!(
            self.0.len() < 64 || self.0.contains_key(&owner),
            "devices.busy"
        );
        let token = Uuid::new_v4().to_string();
        self.0.insert(
            owner,
            Preview {
                token: token.clone(),
                created: Instant::now(),
                plan,
            },
        );
        Ok(token)
    }
    fn consume(&mut self, owner: &str, token: &str) -> Result<Value> {
        ensure!(self.0.get(owner).is_some_and(|p|p.token==token && p.created.elapsed()<Duration::from_secs(120)),"devices.expired");
        Ok(self.0.remove(owner).context("devices.expired")?.plan)
    }
}

fn previews() -> std::sync::MutexGuard<'static, Previews> {
    PREVIEWS.lock().unwrap_or_else(|e| e.into_inner())
}

fn project_dir(home: &Path, project: &str) -> PathBuf {
    home.join("device-qa").join(digest(project.as_bytes()))
}

/// Only the owner-selected comparison may return downscaled previews. Never
/// trust the display path stored in an entry or accept an arbitrary content ID.
pub(super) struct Screens {
    dir: PathBuf,
    history: History,
}

impl Screens {
    pub(super) async fn load(home: &Path, project: &str) -> Result<Self> {
        let dir = project_dir(home, project);
        let history = History::load(&dir).await.context("devices.invalidLog")?;
        Ok(Self { dir, history })
    }

    pub(super) fn revision(&self) -> &str {
        &self.history.revision
    }

    fn captures(&self) -> impl Iterator<Item = (&Entry, &Value)> {
        self.history.entries.iter().filter_map(|entry| {
            let image = entry.image.as_ref()?;
            (entry.status == "pass" && matches!(entry.kind.as_str(), "capture" | "import"))
                .then_some((entry, image))
        })
    }

    pub(super) fn catalog(&self) -> Value {
        let captures: Vec<_> = self
            .captures()
            .map(|(entry, image)| {
                json!({
                    "at":entry.at, "kind":entry.kind, "platform":entry.device.platform,
                    "name":entry.device.name, "id":entry.device.id, "version":entry.build.version,
                    "code":entry.build.code, "width":image["width"], "height":image["height"],
                    "sha256":image["sha256"],
                })
            })
            .collect();
        json!({"revision":self.history.revision, "captures":captures})
    }

    pub(super) fn read(&self, revision: &str, index: usize, sha256: &str) -> Result<Vec<u8>> {
        ensure!(
            !revision.is_empty()
                && revision == self.history.revision
                && sha256.len() == 64
                && sha256.bytes().all(|b| b.is_ascii_hexdigit())
                && self
                    .captures()
                    .nth(index)
                    .is_some_and(|(_, image)| image["sha256"] == sha256),
            "devices.stale"
        );
        ensure!(self.dir.symlink_metadata()?.is_dir(), "devices.invalidPath");
        let bytes = read_png(&self.dir.canonicalize()?, &format!("screens/{sha256}.png"))
            .context("devices.buildChanged")?;
        ensure!(digest(&bytes) == sha256, "devices.buildChanged");
        Ok(bytes)
    }
}

async fn store_image(dir: &Path, mut picture: Picture) -> Result<Value> {
    let images = dir.join("screens");
    tokio::fs::create_dir_all(&images).await?;
    ensure!(
        tokio::fs::symlink_metadata(&images).await?.is_dir(),
        "devices.invalidPath"
    );
    let path = images.join(format!("{}.png", required(&picture.metadata, "sha256")?));
    let mut contents = tokio::fs::read_dir(&images).await?;
    let mut size = picture.bytes.len() as u64;
    let mut count = 0;
    while let Some(entry) = contents.next_entry().await? {
        count += 1;
        if entry.path() != path {
            size = size.saturating_add(entry.metadata().await?.len());
        }
        ensure!(size <= 512 << 20 && count < 1024, "devices.quota");
    }
    storage::atomic_bytes(&path, &picture.bytes).await?;
    picture.metadata["path"] = json!(path);
    Ok(picture.metadata)
}

struct Lab<'a> {
    manager: &'a AgentManager,
    context: &'a RequestContext,
    agent: &'a Value,
    workspace: &'a Value,
    project: &'a str,
    root: PathBuf,
    dir: PathBuf,
    tools: tools::Tools,
    cancel: CancellationToken,
}

impl Lab<'_> {
    async fn authorize(&self) -> Result<()> {
        desk::reauthorize(self.manager, self.context, self.agent, self.workspace).await?;
        ensure!(
            tokio::fs::canonicalize(required(self.agent, "cwd")?).await? == self.root,
            "devices.changed"
        );
        Ok(())
    }

    async fn list(&self, history: History) -> Result<Value> {
        let root = self.root.clone();
        let (android, ios, simulators, builds) = tokio::join!(
            self.tools.android(),
            tools::ios(),
            tools::simulators(),
            tokio::task::spawn_blocking(move || artifact::candidates(&root))
        );
        let mut view = json!({"projectId":self.project,"revision":history.revision,"entries":history.entries,
            "android":android.is_ok(),"ios":ios.is_ok(),"simulators":simulators.is_ok(),
            "aapt":self.tools.can_inspect_apk(),"builds":builds?,"cases":CASES});
        let mut devices = android.unwrap_or_default();
        devices.extend(ios.unwrap_or_default());
        devices.extend(simulators.unwrap_or_default());
        view["devices"] = serde_json::to_value(devices)?;
        Ok(view)
    }

    async fn run(&self, input: &Value, owner: String) -> Result<Value> {
        let action = required(input, "action")?;
        if action == "list" {
            ensure!(
                input["projectId"].is_null() || input["projectId"] == self.project,
                "devices.changed"
            );
            previews().0.remove(&owner);
            return self.list(History::load(&self.dir).await?).await;
        }
        ensure!(
            matches!(
                action,
                "inspect" | "preview" | "confirm" | "manual" | "check"
            ),
            "devices.invalidAction"
        );
        let confirmed;
        let plan = if action == "confirm" {
            confirmed = previews().consume(&owner, required(input, "token")?)?;
            &confirmed
        } else {
            previews().0.remove(&owner);
            input
        };
        let _project = LOCKS.lock(&self.dir.to_string_lossy()).await;
        let mut history = History::load(&self.dir).await?;
        ensure!(
            input["projectId"] == self.project
                && input["revision"] == history.revision
                && plan["revision"] == history.revision,
            "devices.stale"
        );
        let mut view = json!({"projectId":self.project,"revision":history.revision});
        let device = self.tools.select(&plan["device"]).await?;
        let path = if action == "inspect" {
            required(input, "path")?
        } else {
            required(&plan["build"], "path")?
        };
        let staged =
            Staged::inspect(&self.root, &device, path, &self.tools, self.cancel.clone()).await?;
        if action == "inspect" {
            view["build"] = serde_json::to_value(staged.build)?;
            return Ok(view);
        }
        ensure!(
            serde_json::to_value(&staged.build)? == plan["build"],
            "devices.buildChanged"
        );
        let kind = match action {
            "manual" => {
                let case = required(input, "kind")?;
                ensure!(
                    CASES.contains(&case)
                        && matches!(input["status"].as_str(), Some("pass" | "fail" | "blocked")),
                    "devices.invalidAction"
                );
                case
            }
            "check" => "check",
            _ => {
                let kind = required(plan, "kind")?;
                ensure!(
                    matches!(kind, "launch" | "install" | "import")
                        || (kind == "capture" && device.platform == "android"),
                    "devices.invalidAction"
                );
                kind
            }
        };
        let source = if kind == "import" {
            required(plan, "source")?
        } else {
            ""
        };
        let mut picture = if kind == "import" {
            Some(Picture::read(&self.root, source).await?)
        } else {
            None
        };
        if action == "confirm"
            && let Some(image) = &picture
        {
            ensure!(image.metadata == plan["image"], "devices.buildChanged");
        }
        // Serialize physical actions even for two unrelated projects targeting
        // the same device. Re-enumerate after potentially slow file inspection.
        let _device = LOCKS
            .lock(&format!("{}:{}", device.platform, device.id))
            .await;
        self.tools.select(&plan["device"]).await?;
        self.authorize().await?;
        let mut matched = false;
        if matches!(kind, "launch" | "check" | "capture") {
            matched = self
                .tools
                .installed(&device, &staged.build)
                .await
                .is_ok_and(|r| history.check_receipt(&device, &staged.build, &r));
            ensure!(matched || kind == "check", "devices.mismatch");
        }
        if action == "preview" {
            let plan = json!({"kind":kind,"device":device,"build":staged.build,"source":source,
                "image":picture.as_ref().map(|p|&p.metadata),"revision":history.revision});
            view["token"] = json!(previews().issue(owner, plan.clone())?);
            view["plan"] = plan;
            return Ok(view);
        }
        let mut entry = Entry {
            at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            device,
            build: staged.build,
            kind: kind.into(),
            status: "unknown".into(),
            note: String::new(),
            receipt: None,
            image: None,
        };
        match action {
            "manual" => {
                let note = required(input, "note")?.trim();
                ensure!(
                    note.len() <= 512 && !note.chars().any(unsafe_char),
                    "devices.noteLimit"
                );
                entry.status = required(input, "status")?.into();
                entry.note = note.into();
            }
            "check" => entry.status = if matched { "pass" } else { "fail" }.into(),
            "confirm" if kind == "capture" || kind == "import" => {
                self.authorize().await?;
                let image = match picture.take() {
                    Some(p) => p,
                    None => self.tools.capture(&entry.device).await?,
                };
                self.authorize().await?;
                entry.image = Some(store_image(&self.dir, image).await?);
                entry.status = "pass".into();
            }
            "confirm" => {
                // Persist uncertainty *before* starting a device-changing operation.
                // A cancelled connection or timeout must not implicitly retry it.
                history.entries.push_front(entry);
                history.save(&self.dir).await?;
                self.authorize().await?;
                entry = history.entries.pop_front().context("devices.invalidLog")?;
                if kind == "install" {
                    if self
                        .tools
                        .install(&entry.device, &staged.path)
                        .await
                        .is_ok()
                    {
                        entry.receipt =
                            self.tools.installed(&entry.device, &entry.build).await.ok();
                        if entry.receipt.is_some() {
                            entry.status = "pass".into();
                        }
                    }
                } else if self.tools.launch(&entry.device).await.is_ok() {
                    entry.status = "pass".into();
                }
            }
            _ => bail!("devices.invalidAction"),
        }
        history.entries.push_front(entry);
        history.save(&self.dir).await?;
        view["revision"] = json!(history.revision);
        view["entries"] = serde_json::to_value(history.entries)?;
        Ok(view)
    }
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(
        serde_json::to_vec(input)?.len() <= 8192,
        "devices.invalidAction"
    );
    let app = manager.app()?;
    let project = required(workspace, "projectId")?;
    let dir = project_dir(&app.home, project);
    let owner = digest(&serde_json::to_vec(&json!([
        context.source_id(),
        context.session_id(),
        agent["id"],
        agent["workspaceId"],
        agent["cwd"],
        workspace["cwd"],
        dir
    ]))?);
    let operation =
        Uuid::parse_str(required(input, "operation")?).context("devices.invalidAction")?;
    let key = format!("{owner}:{operation}");
    let cancel = context.cancellation().child_token();
    let _drop = cancel.clone().drop_guard();
    let _running = {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if input["action"] == "cancel" {
            if let Some(token) = running.get(&key) {
                token.cancel();
            }
            if let Some(token) = input["token"].as_str() {
                let _ = previews().consume(&owner, token);
            }
            return Ok(Value::Null);
        }
        ensure!(
            running.len() < 16 && !running.contains_key(&key),
            "devices.busy"
        );
        running.insert(key.clone(), cancel.clone());
        Running(key)
    };
    let work = async {
        let root = tokio::fs::canonicalize(required(agent, "cwd")?).await?;
        let checkout = tokio::fs::canonicalize(required(workspace, "cwd")?).await?;
        ensure!(root.starts_with(&checkout), "devices.invalidPath");
        let tools = tokio::task::spawn_blocking(move || tools::Tools::new(&checkout)).await?;
        Lab {
            manager,
            context,
            agent,
            workspace,
            project,
            root,
            dir,
            tools,
            cancel: cancel.clone(),
        }
        .run(input, owner)
        .await
    };
    tokio::select! {
        _=cancel.cancelled()=>bail!("devices.cancelled"),
        _=app.cancel.cancelled()=>bail!("devices.cancelled"),
        result=tokio::time::timeout(Duration::from_secs(54),work)=>result.context("devices.timeout")?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_cannot_transfer_replay_or_outlive_a_new_preview() {
        let mut pending = Previews::default();
        let first = pending.issue("a".into(), json!({"kind":"launch"})).unwrap();
        assert!(pending.consume("b", &first).is_err());
        let second = pending
            .issue("a".into(), json!({"kind":"install"}))
            .unwrap();
        assert!(pending.consume("a", &first).is_err());
        assert_eq!(pending.consume("a", &second).unwrap()["kind"], "install");
        assert!(pending.consume("a", &second).is_err());
        let stale = pending
            .issue("a".into(), json!({"kind":"install"}))
            .unwrap();
        pending.0.get_mut("a").unwrap().created -= Duration::from_secs(130);
        assert!(pending.consume("a", &stale).is_err());
    }

    #[tokio::test]
    async fn saved_capture_must_match_project_revision_index_and_bytes() {
        let home = tempfile::tempdir().unwrap();
        let dir = project_dir(home.path(), "p");
        let sha = digest(b"original");
        let path = dir.join("screens").join(format!("{sha}.png"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"original").unwrap();
        let entry = json!({
            "at":"now","device":{"platform":"ios","id":"phone","name":"a","state":"ready","simulator":false},
            "build":{"package":PACKAGE,"path":"local.ipa","code":"1","version":"1","sha256":"abc","bytes":10},
            "kind":"import","status":"pass","note":"","image":{"sha256":sha,"path":"/not/authoritative.png"}
        });
        std::fs::write(
            dir.join("history.json"),
            json!({"revision":"r","entries":[entry]}).to_string(),
        )
        .unwrap();
        let screens = Screens::load(home.path(), "p").await.unwrap();
        assert_eq!(screens.read("r", 0, &sha).unwrap(), b"original");
        assert!(screens.read("old", 0, &sha).is_err());
        assert!(screens.read("r", 1, &sha).is_err());
        assert!(
            Screens::load(home.path(), "other")
                .await
                .unwrap()
                .read("r", 0, &sha)
                .is_err()
        );
        std::fs::write(&path, b"tampered").unwrap();
        assert!(screens.read("r", 0, &sha).is_err());
    }

    #[test]
    fn interrupted_install_invalidates_an_older_ios_receipt() {
        let device = || Device {
            platform: "ios".into(),
            id: "phone".into(),
            name: "iPhone".into(),
            state: "ready".into(),
            simulator: false,
            transport: None,
        };
        let build = || Build {
            package: PACKAGE.into(),
            path: "app.ipa".into(),
            version: "1".into(),
            code: "3".into(),
            sha256: "a".into(),
            bytes: 20,
        };
        let event = |status: &str| Entry {
            at: String::new(),
            device: device(),
            build: build(),
            kind: "install".into(),
            status: status.into(),
            note: String::new(),
            receipt: Some("same".into()),
            image: None,
        };
        let mut history = History::default();
        history.entries.push_front(event("pass"));
        assert!(history.check_receipt(&device(), &build(), "same"));
        assert!(!history.check_receipt(
            &device(),
            &Build {
                sha256: "b".into(),
                ..build()
            },
            "same"
        ));
        assert!(!history.check_receipt(
            &Device {
                id: "another".into(),
                ..device()
            },
            &build(),
            "same"
        ));
        assert!(!history.check_receipt(&device(), &build(), "changed"));
        history.entries.push_front(event("unknown"));
        assert!(!history.check_receipt(&device(), &build(), "same"));
    }
}
