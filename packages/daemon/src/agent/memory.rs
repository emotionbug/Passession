//! Only explicitly approved notes are durable. Conversation suggestions are a
//! read of retained rows, never a provider call or a write to the memory store.
use super::{AgentManager, now, required, storage, text};
use crate::transport::RequestContext;
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use uuid::Uuid;

pub(super) mod prompt;
#[cfg(test)]
mod tests;

const DIRECTORY: &str = "agent-memory";
const MAX_FILE: usize = 192 * 1024;
const MAX_ENTRIES: usize = 48;
const MAX_PINNED: usize = 2;
const MAX_NOTE: usize = 1024;
const MAX_REASON: usize = 512;
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl RequestContext {
    // Owner-shaped MCP calls and connected-host channels do not inherit interactive
    // memory access. Carry provenance on the authenticated actor, not wire input.
    pub(crate) fn prompt_actor(&self) -> Value {
        let mut actor = self.principal().clone();
        actor["directMemoryOwner"] = Value::Bool(direct_owner(self));
        actor
    }
}

fn direct_owner(context: &RequestContext) -> bool {
    context.is_live()
        && !context.is_routed()
        && !context.is_host_channel()
        && context.principal()["kind"] == "owner"
        && context.allows("daemon.manage")
        && context.allows("workspace.write")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Scope {
    Session,
    Project,
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Mode {
    Relevant,
    Pinned,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry {
    id: Uuid,
    revision: Uuid,
    source: String,
    updated: String,
    scope: Scope,
    mode: Mode,
    note: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    List,
    Suggest,
    Save {
        approve: bool,
        project: String,
        scope: Scope,
        mode: Mode,
        note: String,
        reason: String,
        id: Option<Uuid>,
        revision: Option<Uuid>,
    },
    Forget {
        project: String,
        scope: Scope,
        id: Uuid,
        revision: Uuid,
    },
}

struct Owner {
    root: PathBuf,
    project: String,
    session: String,
}

fn legacy_session(root: &Path, id: &str) -> PathBuf {
    let hash = hex::encode(Sha256::digest(id.as_bytes()));
    root.join(format!("session-{hash}.json"))
}

// Old files carry only a session ID. Resolve the original project *before*
// unarchive can reassign that ID, even if memory was never opened in the UI.
pub(super) async fn bind_legacy_session(manager: &AgentManager, agent: &Value) -> Result<()> {
    let app = manager.app()?;
    let old = legacy_session(&app.home.join(DIRECTORY), required(agent, "id")?);
    let _writer = WRITES.lock().await;
    match tokio::fs::symlink_metadata(&old).await {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(meta) => ensure!(meta.is_file(), "Invalid session memory file"),
    }
    let workspace = app
        .projects
        .workspace(required(agent, "workspaceId")?)
        .await?
        .context("Original session memory project is unavailable")?;
    let owner = Owner::new(&app.home, agent, &workspace)?;
    owner.bind_session(&old).await
}

impl Owner {
    fn new(home: &Path, agent: &Value, workspace: &Value) -> Result<Self> {
        let session = required(agent, "id")?;
        let project = required(workspace, "projectId")?;
        let workspace_id = required(workspace, "workspaceId")?;
        ensure!(
            !session.is_empty()
                && session.len() <= 256
                && !project.is_empty()
                && !workspace_id.is_empty()
                && agent["workspaceId"] == workspace_id,
            "Session location changed"
        );
        Ok(Self {
            root: home.join(DIRECTORY),
            project: project.to_owned(),
            session: session.to_owned(),
        })
    }

    fn path(&self, scope: Scope) -> PathBuf {
        // Legacy project identifiers can be paths or remote URLs. Never join them.
        let key = |id: &str| hex::encode(Sha256::digest(id.as_bytes()));
        self.root.join(match scope {
            Scope::Host => "host.json".to_owned(),
            Scope::Project => format!("project-{}.json", key(&self.project)),
            Scope::Session => format!("session-{}-{}.json", key(&self.project), key(&self.session)),
        })
    }

    async fn bind_session(&self, old: &Path) -> Result<()> {
        ensure!(
            tokio::fs::symlink_metadata(&self.root).await?.is_dir(),
            "Invalid memory directory"
        );
        let path = self.path(Scope::Session);
        ensure!(
            !tokio::fs::try_exists(&path).await?,
            "Conflicting session memory files"
        );
        tokio::fs::rename(old, path).await?;
        storage::sync_directory(&self.root).await
    }

    fn read(&self, scope: Scope) -> Result<Vec<Entry>> {
        let mut path = self.path(scope);
        let meta = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound && scope == Scope::Session => {
                path = legacy_session(&self.root, &self.session);
                fs::symlink_metadata(&path)
            }
            result => result,
        };
        let meta = match meta {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            meta.is_file() && meta.len() <= MAX_FILE as u64,
            "Invalid memory file"
        );
        let mut data = Vec::with_capacity(meta.len() as usize);
        fs::File::open(path)?
            .take(MAX_FILE as u64 + 1)
            .read_to_end(&mut data)?;
        ensure!(data.len() <= MAX_FILE, "Memory file too large");
        let entries: Vec<Entry> =
            serde_json::from_slice(&data).context("Unreadable memory store")?;
        ensure!(entries.len() <= MAX_ENTRIES, "Too many memories");
        ensure!(
            entries.iter().filter(|e| e.mode == Mode::Pinned).count() <= MAX_PINNED,
            "Too many pinned memories"
        );
        for entry in &entries {
            ensure!(
                entry.scope == scope
                    && !entry.source.is_empty()
                    && entry.source.len() <= 256
                    && (scope != Scope::Session || entry.source == self.session)
                    && entry.updated.len() <= 40,
                "Invalid memory owner"
            );
            validate(&entry.note, &entry.reason)?;
        }
        Ok(entries)
    }

    fn read_scopes(&self, scopes: &[Scope]) -> Result<Vec<Entry>> {
        match fs::symlink_metadata(&self.root) {
            Ok(meta) => ensure!(meta.is_dir(), "Invalid memory directory"),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        let mut entries = Vec::new();
        for scope in scopes {
            entries.extend(self.read(*scope)?);
        }
        Ok(entries)
    }

    fn visible(&self) -> Result<Vec<Entry>> {
        self.read_scopes(&[Scope::Session, Scope::Project, Scope::Host])
    }

    async fn apply(self, request: Request) -> Result<Value> {
        let scope = match &request {
            Request::List => None,
            Request::Save { project, scope, .. } | Request::Forget { project, scope, .. } => {
                ensure!(project == &self.project, "Project changed; reopen memory");
                Some(*scope)
            }
            Request::Suggest => unreachable!(),
        };
        let (owner, mut entries) = tokio::task::spawn_blocking(move || {
            let entries = self.visible()?;
            Ok::<_, anyhow::Error>((self, entries))
        })
        .await??;
        if let Some(scope) = scope {
            change(&mut entries, &owner.session, request)?;
            let records = entries
                .iter()
                .filter(|entry| entry.scope == scope)
                .collect::<Vec<_>>();
            let bytes = serde_json::to_vec(&records)?;
            ensure!(bytes.len() <= MAX_FILE, "Memory file too large");
            if scope == Scope::Session {
                let old = legacy_session(&owner.root, &owner.session);
                if tokio::fs::try_exists(&old).await? {
                    owner.bind_session(&old).await?;
                }
            }
            storage::atomic_bytes(&owner.path(scope), &bytes).await?;
        }
        entries.sort_unstable_by(|a, b| b.updated.cmp(&a.updated));
        Ok(json!({"project":owner.project,"entries":entries}))
    }
}

// Knowledge never reads host-wide notes or suggestions. Its caller verifies the
// session belongs to the selected project before requesting its private notes.
pub(super) async fn knowledge(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    project: bool,
) -> Result<Vec<Value>> {
    ensure!(direct_owner(context), "Only the host owner can use memory");
    let owner = Owner::new(&manager.app()?.home, agent, workspace)?;
    let scope = if project {
        Scope::Project
    } else {
        Scope::Session
    };
    tokio::task::spawn_blocking(move || {
        Ok(owner
            .read_scopes(&[scope])?
            .into_iter()
            .map(serde_json::to_value)
            .collect::<serde_json::Result<_>>()?)
    })
    .await?
}

fn change(entries: &mut Vec<Entry>, session: &str, request: Request) -> Result<()> {
    let locate = |scope: Scope, id: Uuid, revision: Uuid| {
        entries
            .iter()
            .position(|row| row.scope == scope && row.id == id && row.revision == revision)
            .context("Memory changed; reload before editing or forgetting it")
    };
    match request {
        Request::Forget {
            scope,
            id,
            revision,
            ..
        } => {
            let index = locate(scope, id, revision)?;
            entries.remove(index);
        }
        Request::Save {
            approve,
            scope,
            mode,
            note,
            reason,
            id,
            revision,
            ..
        } => {
            ensure!(approve, "Review and approve this memory first");
            validate(&note, &reason)?;
            let index = match (id, revision) {
                (Some(id), Some(revision)) => Some(locate(scope, id, revision)?),
                (None, None) => None,
                _ => anyhow::bail!("Missing memory identity"),
            };
            let note = note.trim();
            let key = normalized(note);
            let mut existing = 0;
            let mut pinned = 0;
            for entry in entries
                .iter()
                .filter(|e| e.scope == scope && Some(e.id) != id)
            {
                ensure!(
                    normalized(&entry.note) != key,
                    "This memory is already saved"
                );
                existing += 1;
                pinned += usize::from(entry.mode == Mode::Pinned);
            }
            ensure!(
                existing < MAX_ENTRIES,
                "Forget a memory in this scope first"
            );
            ensure!(
                mode != Mode::Pinned || pinned < MAX_PINNED,
                "Only two pins per scope"
            );
            let entry = Entry {
                id: id.unwrap_or_else(Uuid::new_v4),
                revision: Uuid::new_v4(),
                source: index.map_or_else(|| session.to_owned(), |i| entries[i].source.clone()),
                updated: now(),
                scope,
                mode,
                note: note.to_owned(),
                reason: reason.trim().to_owned(),
            };
            if let Some(index) = index {
                entries[index] = entry;
            } else {
                entries.push(entry);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

// Pad both ends so phrase matches never mistake "Rustfmt" for "Rust".
fn normalized(value: &str) -> String {
    let mut result = String::with_capacity(value.len() + 2);
    let mut space = true;
    for c in value.chars() {
        if !c.is_alphanumeric() {
            space = true;
            continue;
        }
        if space {
            result.push(' ');
            space = false;
        }
        result.extend(c.to_lowercase());
    }
    if !result.is_empty() {
        result.push(' ');
    }
    result
}

// Reject the whole draft or message. Redacting one line of a pasted key, URL,
// credential assignment or environment dump could expose the rest as a suggestion.
pub(super) fn sensitive(value: &str) -> bool {
    static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r"(?i)://|@|-----BEGIN|\b(?:bearer|basic)\s+\S+|(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|ASIA|AIza)[a-z0-9_-]{6,}|",
        r"(?:pass(?:word|wd|phrase)|private[ _-]?key|secret|token|api[ _-]?key|access[ _-]?key|authorization|cookie|credential|비밀번호|비밀키|인증키|토큰)|",
        r"\b[A-Z_][A-Z0-9_]*\s*=\s*\S|[A-Z0-9_+/=-]{32,}|\b\d{6,}\b|<[/!]?(?:passession-memory|psess-system|paseo-system)|\$\$SEC\d+\$\$|",
        r"\b(?:otp|pin|pwd|auth|key)\s*[:=]\s*\S|\.env\b|(?:[0-9][ -]?){13,19}"
    )).unwrap()
    });
    PRIVATE.is_match(value)
        || value
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| {
                part.len() >= 16
                    && part.bytes().any(|b| b.is_ascii_digit())
                    && part.bytes().any(|b| b.is_ascii_uppercase())
                    && part.bytes().any(|b| b.is_ascii_lowercase())
            })
        || value.chars().any(|c| {
            (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn validate(note: &str, reason: &str) -> Result<()> {
    ensure!(
        note.len() <= MAX_NOTE
            && reason.len() <= MAX_REASON
            && note.contains(char::is_alphanumeric),
        "Use a short note (1024 bytes) and reason (512 bytes)"
    );
    ensure!(
        !sensitive(note) && !sensitive(reason),
        "Remove private data, links, keys or credentials first"
    );
    Ok(())
}

fn suggestions(page: &Value) -> Vec<Value> {
    static DECISION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)\b(decided|decision|because|instead of|prefer|always|never|remember|avoid|must|chose|agreed)\b|결정|합의|선호|항상|반드시|기억|때문|대신|하지 마"
    ).unwrap()
    });
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in page["rows"].as_array().into_iter().flatten().rev() {
        let item = &row["item"];
        if !matches!(
            text(item, "type"),
            Some("user_message" | "assistant_message")
        ) {
            continue;
        }
        let Some(message) = text(item, "text") else {
            continue;
        };
        if message.len() > 4096
            || prompt::command(message)
            || message.contains("```")
            || sensitive(message)
        {
            continue;
        }
        for line in message.lines().map(str::trim) {
            if !(8..=MAX_NOTE).contains(&line.len())
                || line.starts_with(['/', '!', '<', '>'])
                || !DECISION.is_match(line)
                || !seen.insert(normalized(line))
            {
                continue;
            }
            result.push(json!({"note":line,"assistant":item["type"] == "assistant_message"}));
            if result.len() == 6 {
                return result;
            }
            break;
        }
    }
    result
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(direct_owner(context), "Only the host owner can use memory");
    let request = Request::deserialize(input).context("Invalid memory request")?;
    let app = manager.app()?;
    let owner = Owner::new(&app.home, agent, workspace)?;
    if matches!(request, Request::Suggest) {
        let page = manager
            .observe_timeline(&owner.session, &json!({"direction":"before","limit":80}))
            .await?;
        super::desk::reauthorize(manager, context, agent, workspace).await?;
        return Ok(json!({"suggestions":suggestions(&page)}));
    }
    if matches!(request, Request::List) {
        let data = owner.apply(request).await?;
        super::desk::reauthorize(manager, context, agent, workspace).await?;
        return Ok(data);
    }
    let _writer = WRITES.lock().await;
    super::desk::reauthorize(manager, context, agent, workspace).await?;
    owner.apply(request).await
}
