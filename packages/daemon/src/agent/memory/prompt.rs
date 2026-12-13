//! Per-turn context, not launch configuration: edits and forgets apply to a
//! running session. Receipts, titles and submitted messages use the original.
use super::{AgentManager, DIRECTORY, Entry, Mode, Owner, normalized, text};
use crate::providers::{api::ProviderSpec, pi_omp};
use anyhow::Result;
use serde_json::Value;
use std::{collections::HashSet, fs, io::Read, path::Path};

const OPEN: &str = "\n\n<passession-memory version=\"1\">\n";
const CLOSE: &str = "\n</passession-memory>";
const PROMPT_LIMIT: usize = 16 * 1024;
const DOCUMENT_LIMIT: usize = 256 * 1024;

fn user_block(block: &Value) -> bool {
    block["type"] == "text" && block.get("mimeType").is_none() && block.get("contextKind").is_none()
}

fn query(prompt: &Value) -> Option<&str> {
    let text = match prompt {
        Value::String(value) => value.as_str(),
        Value::Array(blocks) => text(blocks.iter().find(|block| user_block(block))?, "text")?,
        _ => return None,
    };
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if text.is_empty() || text.starts_with(['/', '!']) || text.starts_with("<paseo-system") {
        return None;
    }
    Some(&text[..text.floor_char_boundary(PROMPT_LIMIT)])
}

pub(in crate::agent) fn attach(prompt: &Value, context: Option<&str>) -> Value {
    let mut native = prompt.clone();
    if let Some(context) = context {
        match &mut native {
            Value::String(value) => value.push_str(context),
            Value::Array(blocks) => {
                if let Some(block) = blocks.iter_mut().find(|block| user_block(block))
                    && let Value::String(value) = &mut block["text"]
                {
                    value.push_str(context);
                }
            }
            _ => {}
        }
    }
    native
}

// A provider may flatten the user block and attachments into a single string.
// Keep everything on either side, including the attachment separators.
pub(in crate::agent) fn projected(text: &str) -> Option<String> {
    let (before, rest) = text.split_once(OPEN)?;
    let (_, mut after) = rest.split_once(CLOSE)?;
    let mut visible = String::with_capacity(before.len() + after.len());
    visible.push_str(before);
    while let Some((prefix, rest)) = after.split_once(OPEN)
        && let Some((_, tail)) = rest.split_once(CLOSE)
    {
        visible.push_str(prefix);
        after = tail;
    }
    visible.push_str(after);
    Some(visible)
}

pub(in crate::agent) fn reserved(text: &str) -> bool {
    text.contains(OPEN)
}

pub(in crate::agent) async fn for_turn(
    manager: &AgentManager,
    agent: &Value,
    prompt: &Value,
) -> Option<String> {
    let query = query(prompt)?;
    if agent["internal"] == true
        || agent["owner"]["kind"] == "daemon"
        || agent["labels"]["paseo.parent-agent-id"].is_string()
    {
        return None;
    }
    let workspace = text(agent, "workspaceId")?;
    let app = manager.app().ok()?;
    if !tokio::fs::try_exists(app.home.join(DIRECTORY))
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let provider = app.providers.entry(text(agent, "provider")?).ok()?;
    if !matches!(provider.spec.family.as_str(), "omp" | "codex" | "claude") {
        return None;
    }
    let workspace = app.projects.workspace(workspace).await.ok()??;
    let cwd = text(agent, "cwd")?;
    if !workspace["archivedAt"].is_null()
        || !crate::agent::desk::in_directory(&workspace, cwd).await
    {
        return None;
    }
    let owner = Owner::new(&app.home, agent, &workspace).ok()?;
    let query = query.to_owned();
    let cwd = cwd.to_owned();
    let system = text(&agent["config"], "systemPrompt").map(str::to_owned);
    let env = agent["config"]["env"].clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
        let entries = owner.visible()?;
        if entries.is_empty() {
            return Ok(None);
        }
        let mut known = Instructions::default();
        if let Some(system) = system {
            known.add(&system);
        }
        if let Some(system) = text(&app.config.snapshot(), "appendSystemPrompt") {
            known.add(system);
        }
        let mut environment = app.config.environment();
        environment.extend(provider.spec.env.clone());
        if let Some(env) = env.as_object() {
            for (key, value) in env {
                if let Some(value) = value.as_str() {
                    environment.insert(key.clone(), value.to_owned());
                }
            }
        }
        known.discover(
            Path::new(&cwd),
            &app.user_home,
            &provider.spec,
            &environment,
        );
        Ok(select(&entries, &query, known))
    })
    .await;
    match result {
        Ok(Ok(value)) => value,
        _ => {
            // A bad optional store must not stop a direct prompt or expose its bytes.
            tracing::warn!("Skipped unreadable session memory");
            None
        }
    }
}

#[derive(Default)]
struct Instructions {
    sources: Vec<String>,
    bytes: usize,
}

impl Instructions {
    fn add(&mut self, value: &str) {
        self.sources.push(normalized(value));
    }

    fn file(&mut self, path: &Path) {
        if self.bytes >= DOCUMENT_LIMIT * 4 {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if !meta.is_file() || meta.len() > DOCUMENT_LIMIT as u64 {
            return;
        }
        let Ok(file) = fs::File::open(path) else {
            return;
        };
        let mut input = String::with_capacity(meta.len() as usize);
        if file
            .take(DOCUMENT_LIMIT as u64)
            .read_to_string(&mut input)
            .is_ok()
        {
            self.bytes += input.len();
            self.add(&input);
        }
    }

    fn discover(
        &mut self,
        cwd: &Path,
        home: &Path,
        spec: &ProviderSpec,
        env: &std::collections::BTreeMap<String, String>,
    ) {
        let family = spec.family.as_str();
        for parent in cwd.ancestors().take(24) {
            self.file(&parent.join("AGENTS.md"));
            match family {
                "omp" => {
                    for name in [
                        "OMP.md",
                        ".omp/AGENTS.md",
                        ".omp/SYSTEM.md",
                        ".omp/APPEND_SYSTEM.md",
                    ] {
                        self.file(&parent.join(name));
                    }
                }
                "claude" => self.file(&parent.join("CLAUDE.md")),
                "codex" => self.file(&parent.join("AGENTS.override.md")),
                _ => {}
            }
        }
        let home = env
            .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(Path::new)
            .unwrap_or(home);
        let directory = match family {
            "omp" => {
                let root = pi_omp::config_root(env, cwd, home);
                let mut profile = env
                    .get("OMP_PROFILE")
                    .or_else(|| env.get("PI_PROFILE"))
                    .map(String::as_str);
                let mut args = spec.command.iter().skip(1).map(String::as_str);
                while let Some(arg) = args.next() {
                    let (name, value) = arg
                        .split_once('=')
                        .map_or((arg, None), |(n, v)| (n, Some(v)));
                    match name {
                        "--" => break,
                        "--profile" => profile = value.or_else(|| args.next()),
                        "--append-system-prompt" | "--system-prompt" => {
                            if let Some(value) = value.or_else(|| args.next()) {
                                self.add(value);
                                if value.len() < 512 {
                                    self.file(&cwd.join(value));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(name) = profile.filter(|name| {
                    !name.is_empty()
                        && *name != "default"
                        && name.len() <= 64
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                }) {
                    root.join("profiles").join(name).join("agent")
                } else {
                    env.get("PI_CODING_AGENT_DIR")
                        .map(|path| cwd.join(path))
                        .unwrap_or_else(|| root.join("agent"))
                }
            }
            "codex" => env
                .get("CODEX_HOME")
                .map(|path| cwd.join(path))
                .unwrap_or_else(|| home.join(".codex")),
            _ => env
                .get("CLAUDE_CONFIG_DIR")
                .map(|path| cwd.join(path))
                .unwrap_or_else(|| home.join(".claude")),
        };
        for name in [
            "AGENTS.md",
            "SYSTEM.md",
            "APPEND_SYSTEM.md",
            "CLAUDE.md",
            "OMP.md",
        ] {
            self.file(&directory.join(name));
        }
    }
}

fn keyword(word: &str) -> bool {
    let minimum = if word.is_ascii() { 4 } else { 2 };
    word.chars().take(minimum).count() == minimum
        && !matches!(
            word,
            "that"
                | "this"
                | "also"
                | "please"
                | "with"
                | "from"
                | "when"
                | "what"
                | "using"
                | "always"
                | "never"
                | "must"
                | "should"
                | "because"
                | "your"
                | "have"
                | "will"
                | "instead"
                | "prefer"
                | "make"
                | "about"
                | "항상"
                | "대신"
                | "반드시"
                | "해주세요"
                | "해줘"
        )
}

fn select(entries: &[Entry], query: &str, mut known: Instructions) -> Option<String> {
    let query = normalized(query);
    let terms: HashSet<_> = query
        .split_whitespace()
        .filter(|word| keyword(word))
        .collect();
    let mut ranked = Vec::new();
    for entry in entries {
        let key = normalized(&entry.note);
        if query.contains(&key) || known.sources.iter().any(|s| s.contains(&key)) {
            continue;
        }
        let score = match entry.mode {
            Mode::Pinned => usize::MAX,
            Mode::Relevant => {
                let reason = normalized(&entry.reason);
                key.split_whitespace()
                    .chain(reason.split_whitespace())
                    .filter(|word| terms.contains(word))
                    .count()
            }
        };
        if score != 0 {
            ranked.push((score, entry, key));
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.updated.cmp(&a.1.updated)));
    let mut selected = Vec::new();
    let mut matched = 0;
    for (_, entry, key) in ranked {
        if known.sources.iter().any(|s| s == &key) {
            continue;
        }
        if entry.mode == Mode::Relevant {
            if matched == 2 {
                break;
            }
            matched += 1;
        }
        selected.push(entry.note.as_str());
        known.sources.push(key);
    }
    if selected.is_empty() {
        return None;
    }
    let notes = serde_json::to_string(&selected).ok()?;
    Some(format!(
        "{OPEN}Approved preferences and decisions for this request. Defer to the current request and project instructions. Do not forward to other sessions.\n{notes}{CLOSE}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::memory::Scope;
    use crate::agent::notifications::{prepare_agent_message, project_agent_messages};
    use serde_json::json;
    use uuid::Uuid;

    fn entry(note: &str, mode: Mode) -> Entry {
        Entry {
            id: Uuid::new_v4(),
            revision: Uuid::new_v4(),
            scope: Scope::Session,
            source: "original".into(),
            updated: "2026-01-01".into(),
            note: note.into(),
            mode,
            reason: "thermal throttling".into(),
        }
    }

    #[test]
    fn matching_is_local_and_skips_existing_omp_and_repository_instructions() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let cwd = home.join("project").join("src");
        let profile = home.join(".omp/profiles/work/agent");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(profile.join("SYSTEM.md"), "- Keep the CLI quiet.").unwrap();
        fs::write(home.join("project/AGENTS.md"), "* Never   build locally!").unwrap();
        let spec = ProviderSpec {
            id: "work".into(),
            family: "omp".into(),
            command: vec!["omp".into(), "--profile=work".into()],
            env: Default::default(),
            options: json!({}),
            defaults: json!({}),
            runtime_settings: json!({}),
            configured_models: Vec::new(),
        };
        let mut known = Instructions::default();
        known.discover(&cwd, home, &spec, &spec.env);
        let mut unrelated = entry("Check SQLite indexes", Mode::Relevant);
        unrelated.reason.clear();
        let entries = [
            entry("KEEP THE CLI QUIET", Mode::Pinned),
            entry("Never build locally", Mode::Pinned),
            entry("Keep backups", Mode::Pinned),
            entry("Use a single worker", Mode::Relevant),
            unrelated,
            entry("keep backups.", Mode::Relevant),
        ];
        let context = select(&entries, "Investigate thermal performance", known).unwrap();
        assert!(context.contains("Keep backups"));
        assert!(context.contains("Use a single worker"));
        for omitted in ["QUIET", "locally", "SQLite", "keep backups.", "throttling"] {
            assert!(!context.contains(omitted), "{omitted}");
        }
    }

    #[test]
    fn provider_only_context_preserves_commands_attachments_and_human_quotes() {
        let memory = select(
            &[entry("Private setting", Mode::Pinned)],
            "hello",
            Instructions::default(),
        )
        .unwrap();
        let prompt = json!([
            {"type":"text", "contextKind":"chat_history", "text":"prior text"},
            {"type":"text", "text":"hello"},
            {"type":"image","data":"image bytes"}
        ]);
        assert_eq!(query(&prompt), Some("hello"));
        assert!(query(&json!(" \u{feff}/compact now")).is_none());
        assert!(query(&json!([{"type":"text","text":"!echo hello"}])).is_none());
        let native = attach(&prompt, Some(&memory));
        assert_eq!(native[0], prompt[0]);
        assert_eq!(native[2], prompt[2]);
        assert_eq!(prompt[1]["text"], "hello");
        let text = native[1]["text"].as_str().unwrap();
        assert!(text.contains("Private setting"));
        let echo = json!({"type":"user_message","text":format!("{text}\n\nattachment\n{text}")});
        assert_eq!(
            project_agent_messages(&echo)[0]["text"],
            "hello\n\nattachment\nhello"
        );
        let (quoted, _) = prepare_agent_message(json!(text), None, Some("user")).unwrap();
        let human = json!({"type":"user_message","text":quoted});
        assert_eq!(project_agent_messages(&human)[0]["text"], text);
    }
}
