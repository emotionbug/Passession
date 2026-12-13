//! The owner's work home follows the project across sessions and devices. Only
//! preferences are durable: the current directory supplies all status and actions.
use super::{AgentManager, desk, required, storage};
use crate::transport::RequestContext;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

const MAX_BYTES: usize = 16 * 1024;
const INVALID: &str = "Invalid work home settings";
const STALE: &str = "Work home changed; reload before saving";
const SECTIONS: [&str; 5] = ["pins", "quick", "summary", "usage", "sessions"];
static LOCKS: LazyLock<storage::KeyLocks> = LazyLock::new(storage::KeyLocks::default);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    name: String,
    directory: bool,
    status: String,
    query: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preferences {
    pins: Vec<String>,
    sections: Vec<String>,
    filters: Vec<Filter>,
    active: Option<usize>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            pins: vec!["missions".into(), "briefing".into()],
            sections: SECTIONS.into_iter().map(String::from).collect(),
            filters: Vec::new(),
            active: None,
        }
    }
}

fn line(text: &str, bytes: usize) -> bool {
    text.len() <= bytes
        && text.trim() == text
        && !text.chars().any(|c| {
            c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

impl Preferences {
    fn valid(&self) -> bool {
        // Tool keys are opaque to the daemon, not an executable catalog. An older
        // client must be able to keep or remove a newer client's unavailable pin.
        self.pins.len() <= 8
            && self.pins.iter().enumerate().all(|(i, pin)| {
                (1..=48).contains(&pin.len())
                    && pin != "workhome"
                    && pin
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                    && !self.pins[..i].contains(pin)
            })
            && (1..=SECTIONS.len()).contains(&self.sections.len())
            && self.sections.iter().enumerate().all(|(i, section)| {
                SECTIONS.contains(&section.as_str()) && !self.sections[..i].contains(section)
            })
            && self.filters.len() <= 8
            && self.active.is_none_or(|index| index < self.filters.len())
            && self.filters.iter().enumerate().all(|(i, filter)| {
                !filter.name.is_empty()
                    && line(&filter.name, 96)
                    && line(&filter.query, 256)
                    && matches!(
                        filter.status.as_str(),
                        "all" | "input" | "failed" | "review" | "running" | "idle" | "background"
                    )
                    && !self.filters[..i]
                        .iter()
                        .any(|other| other.name == filter.name)
            })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    nonce: Uuid,
    preferences: Preferences,
}

struct Home {
    path: PathBuf,
    revision: String,
    preferences: Option<Preferences>,
}

fn location(home: &Path, owner: &str, project: &str) -> PathBuf {
    let key = Sha256::digest(json!([owner, project]).to_string());
    home.join("work-home")
        .join(format!("{}.json", hex::encode(key)))
}

// Include the scope even for a first save. Reconnecting as another owner must
// not transplant an edit into that owner's as-yet empty profile.
fn revision(path: &Path, content: Option<&[u8]>) -> String {
    let mut hash = Sha256::new();
    hash.update(path.as_os_str().as_encoded_bytes());
    if let Some(bytes) = content {
        hash.update([1]);
        hash.update(bytes);
    }
    hex::encode(hash.finalize())
}

impl Home {
    async fn load(path: PathBuf) -> Result<Self> {
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    revision: revision(&path, None),
                    path,
                    preferences: Some(Preferences::default()),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= MAX_BYTES, "Work home settings are too large");
        // Keep the exact damaged revision for an explicitly confirmed reset.
        let preferences = serde_json::from_slice::<Saved>(&bytes)
            .ok()
            .map(|row| row.preferences)
            .filter(Preferences::valid);
        Ok(Self {
            revision: revision(&path, Some(&bytes)),
            path,
            preferences,
        })
    }

    fn change(&self, input: &Value) -> Result<Preferences> {
        ensure!(input["revision"] == self.revision, STALE);
        if input["action"] == "reset" {
            ensure!(input["confirmed"] == true, INVALID);
            return Ok(Preferences::default());
        }
        ensure!(
            input["action"] == "save" && self.preferences.is_some(),
            INVALID
        );
        let prefs = Preferences::deserialize(&input["preferences"]).context(INVALID)?;
        ensure!(prefs.valid(), INVALID);
        Ok(prefs)
    }

    async fn store(self, preferences: Preferences) -> Result<Self> {
        let saved = Saved {
            nonce: Uuid::new_v4(),
            preferences,
        };
        let bytes = serde_json::to_vec(&saved)?;
        ensure!(bytes.len() <= MAX_BYTES, INVALID);
        storage::atomic_bytes(&self.path, &bytes).await?;
        Ok(Self {
            revision: revision(&self.path, Some(&bytes)),
            path: self.path,
            preferences: Some(saved.preferences),
        })
    }
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let project = required(workspace, "projectId")?;
    let owner = required(context.principal(), "id")?;
    ensure!(
        input["projectId"] == project
            && input["root"] == required(workspace, "cwd")?
            && input["createdAt"] == required(agent, "createdAt")?
            && workspace["archivingAt"].is_null(),
        "Session moved or was archived; reopen session tools"
    );
    let path = location(&manager.app()?.home, owner, project);
    let _guard = LOCKS.lock(&path.to_string_lossy()).await;
    let mut home = Home::load(path).await?;
    match required(input, "action")? {
        "load" => (),
        "save" | "reset" => {
            let change = home.change(input)?;
            desk::reauthorize(manager, context, agent, workspace).await?;
            ensure!(
                context.allows("automation.manage"),
                "Session tool not permitted"
            );
            home = home.store(change).await?;
        }
        _ => bail!(INVALID),
    }
    ensure!(
        context.is_live()
            && context.allows("workspace.read")
            && context.allows("workspace.write")
            && context.allows("automation.manage")
            && context.allows("daemon.manage"),
        "Session tool not permitted"
    );
    Ok(json!({"projectId":project,"revision":home.revision,"preferences":home.preferences}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn workhome_selection_survives_reload_but_not_owner_project_or_stale_edits() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let path = location(temp.path(), "one", "../repo");
        let home = Home::load(path.clone()).await?;
        let edit = json!({"action":"save", "revision":home.revision,"preferences":{
            "pins":["checks", "futureTool"], "sections":["sessions","pins"], "active":0,
            "filters":[{"name":"검토", "status":"review", "query":"한글", "directory":true}]
        }});
        for foreign in [
            location(temp.path(), "two", "../repo"),
            location(temp.path(), "one", "repo"),
        ] {
            assert!(Home::load(foreign).await?.change(&edit).is_err());
        }
        let change = home.change(&edit)?;
        home.store(change).await?;
        let loaded = Home::load(path).await?;
        assert_eq!(json!(loaded.preferences), edit["preferences"]);
        assert!(loaded.change(&edit).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_settings_never_activate_tools_or_silently_replace_damaged_storage()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = location(temp.path(), "one", "repo");
        let home = Home::load(path.clone()).await?;
        let mut edit =
            json!({"action":"save", "revision":home.revision,"preferences":home.preferences});
        for pins in [
            json!(["workhome"]),
            json!(["../checks"]),
            json!(["checks", "checks"]),
        ] {
            edit["preferences"]["pins"] = pins;
            assert!(home.change(&edit).is_err());
        }
        edit["preferences"]["pins"] = json!([]);
        edit["preferences"]["active"] = json!(0);
        assert!(home.change(&edit).is_err());
        storage::atomic_bytes(&path, b"{").await?;
        let damaged = Home::load(path).await?;
        assert!(damaged.preferences.is_none());
        let mut reset = json!({"action":"reset","revision":damaged.revision});
        assert!(damaged.change(&reset).is_err());
        reset["confirmed"] = json!(true);
        let change = damaged.change(&reset)?;
        let restored = damaged.store(change).await?;
        assert!(restored.preferences.is_some());
        assert!(restored.change(&reset).is_err());
        Ok(())
    }
}
