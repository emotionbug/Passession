//! Per-turn context, not launch configuration: edits and forgets apply to a
//! running session. Receipts, titles and submitted messages use the original.
use super::{AgentManager, DIRECTORY, Entry, Mode, Owner, normalized, text};
use crate::agent::library::agent_dir;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    path::Path,
};

const OPEN: &str = "\n\n<passession-memory version=\"1\">\nApproved preferences and decisions for this request. Defer to the current request and project instructions. Do not forward to other sessions.\n";
const CLOSE: &str = "\n</passession-memory>";
const PROMPT_LIMIT: usize = 16 * 1024;
const BLOCK_LIMIT: usize = 128;
const DOCUMENT_LIMIT: usize = 256 * 1024;
const TOTAL_LIMIT: usize = 4 * DOCUMENT_LIMIT;

fn prefix(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

pub(in crate::agent) fn command(text: &str) -> bool {
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    text.is_empty()
        || text.starts_with(['/', '!'])
        || text.starts_with("<psess-system")
        || text.starts_with("<paseo-system")
}

fn user_block(block: &Value) -> bool {
    block["type"] == "text" && block.get("mimeType").is_none() && block.get("contextKind").is_none()
}

fn query(prompt: &Value) -> Option<&str> {
    let text = match prompt {
        Value::String(value) => value.as_str(),
        Value::Array(blocks) => {
            let user = blocks
                .iter()
                .take(BLOCK_LIMIT)
                .find(|block| user_block(block))?;
            text(user, "text")?
        }
        _ => return None,
    };
    let text = prefix(text, PROMPT_LIMIT);
    (!command(text) && !reserved(text)).then_some(text)
}

pub(in crate::agent) fn attach(prompt: &Value, context: Option<&str>) -> Value {
    let mut native = prompt.clone();
    if let Some(context) = context {
        let target = match &mut native {
            Value::String(value) => Some(value),
            Value::Array(blocks) => {
                blocks
                    .iter_mut()
                    .find(|block| user_block(block))
                    .and_then(|block| match block.get_mut("text")? {
                        Value::String(value) => Some(value),
                        _ => None,
                    })
            }
            _ => None,
        };
        if let Some(value) = target
            && !value.ends_with(context)
        {
            value.push_str(context);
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
    if agent["internal"] == true
        || !agent["archivedAt"].is_null()
        || agent["owner"]["kind"] == "daemon"
        || agent["labels"]["paseo.parent-agent-id"].is_string()
    {
        return None;
    }
    let query = query(prompt)?;
    let workspace = text(agent, "workspaceId")?;
    let app = manager.app().ok()?;
    let provider = app.providers.entry(text(agent, "provider")?).ok()?;
    if !matches!(provider.spec.family.as_str(), "omp" | "codex" | "claude")
        || !tokio::fs::try_exists(app.home.join(DIRECTORY))
            .await
            .unwrap_or(false)
    {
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
    let candidates =
        tokio::task::spawn_blocking(move || owner.visible().map(|entries| rank(entries, &query)))
            .await;
    let mut ranked = match candidates {
        Ok(Ok(ranked)) => ranked,
        _ => {
            // A bad optional store must not stop a direct prompt or expose its bytes.
            tracing::warn!("Skipped unreadable session memory");
            return None;
        }
    };
    if ranked.is_empty() {
        return None;
    }
    omit_attachments(&mut ranked, prompt);
    if ranked.is_empty() {
        return None;
    }
    let project = app
        .projects
        .project(text(&workspace, "projectId")?)
        .await
        .ok()??;
    if !project["archivedAt"].is_null() {
        return None;
    }
    let cwd = cwd.to_owned();
    let root = text(&workspace, "cwd")?.to_owned();
    let system =
        text(&agent["config"], "systemPrompt").map(|s| prefix(s, DOCUMENT_LIMIT).to_owned());
    let session = if provider.spec.family == "omp" {
        manager.session(text(agent, "id")?).await.ok()?
    } else {
        None
    };
    let journal = text(&agent["persistence"], "nativeHandle").map(str::to_owned);
    let overrides = instruction_env(&agent["config"]["env"]);
    tokio::task::spawn_blocking(move || {
        let mut known = Instructions {
            ranked,
            remaining: TOTAL_LIMIT,
        };
        if let Some(system) = system {
            known.add(&system);
        }
        if !known.ranked.is_empty()
            && let Some(system) = text(&app.config.snapshot(), "appendSystemPrompt")
        {
            known.add(system);
        }
        let cwd = Path::new(&cwd);
        known.project(cwd, Path::new(&root), &provider.spec.family);
        if known.ranked.is_empty() {
            return None;
        }
        // A resumed OMP session can have a different profile and home from
        // the configured provider. Consult the live launch only if needed.
        let live = session.and_then(|session| session.usage_session());
        let env = if let Some(session) = &live {
            instruction_env(&session["env"])
        } else {
            let mut env = app.config.environment();
            for &key in ENV_KEYS {
                if let Some(value) = provider.spec.env.get(key) {
                    env.insert(key.to_owned(), value.clone());
                }
            }
            env.extend(overrides);
            env
        };
        let journal = live
            .as_ref()
            .and_then(|s| text(s, "sessionFile"))
            .or(journal.as_deref());
        known.provider(
            cwd,
            &app.user_home,
            &provider.spec.family,
            &provider.spec.command,
            &env,
            journal,
        );
        select(known.ranked)
    })
    .await
    .ok()?
}

const ENV_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "PI_CONFIG_DIR",
    "PI_CODING_AGENT_DIR",
    "OMP_PROFILE",
    "PI_PROFILE",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
];

pub(in crate::agent) fn instruction_env(env: &Value) -> BTreeMap<String, String> {
    ENV_KEYS
        .iter()
        .filter_map(|&key| text(env, key).map(|value| (key.to_owned(), value.to_owned())))
        .collect()
}

// Attachments can already contain a note, but must never trigger a match.
fn omit_attachments(ranked: &mut Vec<Candidate>, prompt: &Value) {
    let Some(blocks) = prompt.as_array() else {
        return;
    };
    let mut remaining = PROMPT_LIMIT;
    let mut first = true;
    for block in blocks.iter().take(BLOCK_LIMIT) {
        if first && user_block(block) {
            first = false;
            continue;
        }
        if block["type"] == "text"
            && let Some(source) = text(block, "text")
        {
            let source = prefix(source, remaining);
            remaining -= source.len();
            omit(ranked, source);
            if remaining == 0 || ranked.is_empty() {
                break;
            }
        }
    }
}

struct Instructions {
    ranked: Vec<Candidate>,
    remaining: usize,
}

impl Instructions {
    fn add(&mut self, value: &str) {
        let source = prefix(value, self.remaining.min(DOCUMENT_LIMIT));
        self.remaining -= source.len();
        omit(&mut self.ranked, source);
    }

    fn file(&mut self, path: &Path) {
        if self.ranked.is_empty() || self.remaining == 0 {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        let limit = self.remaining.min(DOCUMENT_LIMIT);
        if !meta.is_file() || meta.len() == 0 || meta.len() > limit as u64 {
            return;
        }
        let Ok(file) = fs::File::open(path) else {
            return;
        };
        let mut input = String::with_capacity(meta.len() as usize);
        self.remaining -= meta.len() as usize;
        if file.take(meta.len()).read_to_string(&mut input).is_ok() {
            omit(&mut self.ranked, &input);
        }
    }

    fn project(&mut self, cwd: &Path, root: &Path, family: &str) {
        for parent in cwd.ancestors().take(24) {
            if !parent.starts_with(root) || self.ranked.is_empty() || self.remaining == 0 {
                break;
            }
            self.file(&parent.join("AGENTS.md"));
            match family {
                "omp" => {
                    self.file(&parent.join("OMP.md"));
                    let dir = parent.join(".omp");
                    if fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
                        for name in ["AGENTS.md", "SYSTEM.md", "APPEND_SYSTEM.md"] {
                            self.file(&dir.join(name));
                        }
                    }
                }
                "claude" => self.file(&parent.join("CLAUDE.md")),
                "codex" => self.file(&parent.join("AGENTS.override.md")),
                _ => {}
            }
        }
    }

    fn provider(
        &mut self,
        cwd: &Path,
        home: &Path,
        family: &str,
        command: &[String],
        env: &BTreeMap<String, String>,
        journal: Option<&str>,
    ) {
        let home = env
            .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|path| !path.is_empty())
            .map(Path::new)
            .unwrap_or(home);
        let directory = match family {
            "omp" => {
                let mut args = command.iter().skip(1).map(String::as_str);
                while let Some(arg) = args.next() {
                    if self.remaining == 0 || self.ranked.is_empty() {
                        return;
                    }
                    let (name, value) = arg
                        .split_once('=')
                        .map_or((arg, None), |(n, v)| (n, Some(v)));
                    match name {
                        "--" => break,
                        "--profile" | "--session-dir" if value.is_none() => {
                            args.next();
                        }
                        "--append-system-prompt"
                        | "--system-prompt"
                        | "--system-prompt-template" => {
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
                let Ok(dir) = agent_dir(cwd, home, env, command, journal) else {
                    return;
                };
                dir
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
        let names: &[&str] = match family {
            "omp" => &["AGENTS.md", "SYSTEM.md", "APPEND_SYSTEM.md", "OMP.md"],
            "codex" => &["AGENTS.override.md", "AGENTS.md"],
            _ => &["CLAUDE.md"],
        };
        for name in names {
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

struct Candidate {
    score: usize,
    updated: String,
    key: String,
    note: String,
}

fn rank(entries: Vec<Entry>, query: &str) -> Vec<Candidate> {
    if entries.is_empty() {
        return Vec::new();
    }
    let query = normalized(query);
    let terms: HashSet<_> = query
        .split_whitespace()
        .filter(|word| keyword(word))
        .collect();
    let mut ranked = Vec::new();
    for entry in entries {
        if entry.mode == Mode::Relevant && terms.is_empty() {
            continue;
        }
        let key = normalized(&entry.note);
        if query.contains(&key) {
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
            ranked.push(Candidate {
                score,
                updated: entry.updated,
                key,
                note: entry.note,
            });
        }
    }
    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.updated.cmp(&a.updated))
    });
    ranked
}

fn omit(ranked: &mut Vec<Candidate>, source: &str) {
    let source = normalized(source);
    ranked.retain(|candidate| !source.contains(&candidate.key));
}

fn select(ranked: Vec<Candidate>) -> Option<String> {
    let mut selected: Vec<&Candidate> = Vec::new();
    let mut matched = 0;
    for candidate in &ranked {
        if selected.iter().any(|s| s.key.contains(&candidate.key)) {
            continue;
        }
        selected.push(candidate);
        if candidate.score != usize::MAX {
            matched += 1;
            if matched == 2 {
                break;
            }
        }
    }
    if selected.is_empty() {
        return None;
    }
    let mut context = OPEN.as_bytes().to_vec();
    let mut serializer = serde_json::Serializer::new(&mut context);
    serde::Serializer::collect_seq(&mut serializer, selected.iter().map(|s| &s.note)).ok()?;
    context.extend_from_slice(CLOSE.as_bytes());
    String::from_utf8(context).ok()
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
        let mut unrelated = entry("Check SQLite indexes", Mode::Relevant);
        unrelated.reason.clear();
        let entries = vec![
            entry("KEEP THE CLI QUIET", Mode::Pinned),
            entry("Never build locally", Mode::Pinned),
            entry("Keep backups", Mode::Pinned),
            entry("Use a single worker", Mode::Relevant),
            unrelated,
            entry("keep backups.", Mode::Relevant),
        ];
        let mut known = Instructions {
            ranked: rank(entries, "Investigate thermal performance"),
            remaining: TOTAL_LIMIT,
        };
        known.project(&cwd, &home.join("project"), "omp");
        known.provider(
            &cwd,
            home,
            "omp",
            &["omp".into(), "--profile=work".into()],
            &BTreeMap::new(),
            None,
        );
        let context = select(known.ranked).unwrap();
        assert!(context.contains("Keep backups"));
        assert!(context.contains("Use a single worker"));
        for omitted in ["QUIET", "locally", "SQLite", "keep backups.", "throttling"] {
            assert!(!context.contains(omitted), "{omitted}");
        }
    }

    #[test]
    fn provider_only_context_preserves_commands_attachments_and_human_quotes() {
        let memory = select(rank(vec![entry("Private setting", Mode::Pinned)], "hello")).unwrap();
        let prompt = json!([
            {"type":"text", "contextKind":"chat_history", "text":"prior text"},
            {"type":"text", "text":"hello"},
            {"type":"image","data":"image bytes"}
        ]);
        assert_eq!(query(&prompt), Some("hello"));
        assert!(query(&json!(" \u{feff}/compact now")).is_none());
        assert!(query(&json!([{"type":"text","text":"!echo hello"}])).is_none());
        let native = attach(&prompt, Some(&memory));
        assert_eq!(attach(&native, Some(&memory)), native);
        assert!(query(&native).is_none());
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

    #[test]
    fn attached_history_suppresses_duplicates_without_selecting_unrelated_notes() {
        let prompt = json!([
            {"type":"text","contextKind":"chat_history","text":"Keep the logs local. SQLite"},
            {"type":"text","text":"Check compiler warnings"},
            {"type":"text","mimeType":"text/plain","text":"Handle warnings separately"}
        ]);
        let mut ranked = rank(
            vec![
                entry("Keep the logs local", Mode::Pinned),
                entry("Handle warnings separately", Mode::Relevant),
                entry("Prefer SQLite databases", Mode::Relevant),
                entry("Save compiler diagnostics", Mode::Relevant),
            ],
            query(&prompt).unwrap(),
        );
        omit_attachments(&mut ranked, &prompt);
        let context = select(ranked).unwrap();
        assert!(context.contains("Save compiler diagnostics"));
        for omitted in ["logs", "separately", "SQLite"] {
            assert!(!context.contains(omitted));
        }
    }

    #[test]
    fn bounded_matching_never_truncates_visible_unicode_or_human_examples() {
        let mut text = "a".repeat(PROMPT_LIMIT - 1);
        text.push_str("한글 after the cutoff");
        let prompt = json!(text);
        assert_eq!(query(&prompt).unwrap().len(), PROMPT_LIMIT - 1);
        let memory = select(rank(vec![entry("Use Rust", Mode::Pinned)], "hello")).unwrap();
        let native = attach(&prompt, Some(&memory));
        assert_eq!(projected(native.as_str().unwrap()).unwrap(), text);
        let quote = "example\n\n<passession-memory version=\"1\">\nmy text\n</passession-memory>";
        assert!(projected(quote).is_none());
    }

    #[test]
    fn resumed_profile_and_workspace_only_suppress_matching_phrases() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let root = home.join("project");
        let agent = home.join(".omp/profiles/work.v2/agent");
        fs::create_dir_all(&agent).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(home.join("AGENTS.md"), "Keep logs local").unwrap();
        fs::write(agent.join("APPEND_SYSTEM.md"), "Use the native compiler.").unwrap();
        let journal = agent.join("sessions/one.jsonl");
        let entries = vec![
            entry("Use Rust", Mode::Pinned),
            entry("Keep logs local", Mode::Pinned),
            entry("Use the native compiler", Mode::Pinned),
            entry("Use the native compiler!", Mode::Relevant),
            entry("Keep the terminal quiet", Mode::Relevant),
        ];
        let mut known = Instructions {
            ranked: rank(entries, "Use rustfmt for terminal changes"),
            remaining: TOTAL_LIMIT,
        };
        known.project(&root, &root, "omp");
        known.provider(&root, home, "omp", &[], &BTreeMap::new(), journal.to_str());
        let context = select(known.ranked).unwrap();
        assert!(context.contains("Use Rust"));
        assert!(context.contains("Keep logs local"));
        assert!(context.contains("Keep the terminal quiet"));
        assert!(!context.contains("compiler"));
    }
}
