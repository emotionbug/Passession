//! OMP 19.5 authored skills. Do not launch OMP for discovery: that would also
//! load project extensions. Only SKILL.md crosses this boundary, never a package.
mod files;

use super::{AgentManager, required, text};
use crate::{
    providers::pi_omp::{config_root, lexical_path, session_profile_flag},
    transport::RequestContext,
};
use anyhow::{Context, Result, bail, ensure};
use files::Directory;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

const FILE: &str = "SKILL.md";
const LIMIT: usize = 64 * 1024;
const SCAN_LIMIT: usize = 512;
const MAX_HEADER: usize = 8192;
static MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Project,
    Global,
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    List,
    Inspect,
    Import,
    Preview,
    Install,
    Save,
    Enable,
    Disable,
    Uninstall,
}

impl Action {
    fn writes(self) -> bool {
        !matches!(
            self,
            Self::List | Self::Inspect | Self::Import | Self::Preview
        )
    }
}

pub(super) async fn execute(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
    input: &Value,
) -> Result<Value> {
    let action: Action = serde_json::from_value(input["action"].clone())?;
    let scope: Scope = serde_json::from_value(input["scope"].clone())?;
    let global = context.allows("daemon.manage");
    let manage = global && context.allows("workspace.write");
    ensure!(
        context.allows("workspace.read") && (scope == Scope::Project || global),
        "Skill access is not permitted"
    );
    ensure!(
        !action.writes() || manage,
        "Managing OMP skills requires daemon.manage and workspace.write"
    );
    ensure!(
        !action.writes() || input["confirmed"] == true,
        "Confirm this skill change first"
    );
    ensure!(
        text(input, "content").is_none_or(|s| s.len() <= LIMIT),
        "SKILL.md exceeds 64 KiB"
    );

    let mutation = if action.writes() {
        Some(MUTATION.lock().await)
    } else {
        None
    };
    let app = manager.app()?;
    let spec = &app.providers.entry(required(agent, "provider")?)?.spec;
    ensure!(
        spec.family == "omp",
        "Open an OMP session to manage OMP skills"
    );
    let cwd = PathBuf::from(required(agent, "cwd")?);
    ensure!(cwd.is_absolute(), "A session directory is required");
    // Use the actual launch environment (including private provider homes), not
    // the GUI's home. Never return command lines, environment or session metadata.
    let live = manager
        .session(required(agent, "id")?)
        .await?
        .and_then(|session| session.usage_session());
    let (env, command) = if let Some(live) = &live {
        (
            BTreeMap::deserialize(&live["env"])?,
            Vec::deserialize(&live["command"])?,
        )
    } else {
        let mut env = app.config.environment();
        env.extend(spec.env.clone());
        env.extend(super::memory::prompt::instruction_env(
            &agent["config"]["env"],
        ));
        (env, spec.command.clone())
    };
    let journal = live
        .as_ref()
        .and_then(|s| text(s, "sessionFile"))
        .or_else(|| text(&agent["persistence"], "nativeHandle"));
    let home = env
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .context("OMP home is unavailable")?;
    let roots = roots(scope, &cwd, &home, &env, &command, journal)?;
    if mutation.is_some() {
        super::desk::reauthorize(manager, context, agent, workspace).await?;
    }
    let cancel = context.cancellation();
    let input = input.clone();
    tokio::task::spawn_blocking(move || {
        // Keep the writer lock through the blocking operation even if the client disconnects.
        let _mutation = mutation;
        ensure!(!cancel.is_cancelled(), "Session tool not permitted");
        let mut result = operate(&cwd, &roots, action, &input)?;
        if action == Action::List {
            result["canManage"] = json!(manage);
            result["canGlobal"] = json!(global);
        }
        Ok(result)
    })
    .await?
}

fn profile_flag(command: &[String]) -> Result<Option<&str>> {
    let mut args = command.iter().skip(1).map(String::as_str);
    let mut profile = None;
    while let Some(arg) = args.next() {
        match arg {
            "--" => break,
            "--profile" => profile = Some(args.next().context("Missing OMP profile")?),
            "--system-prompt"
            | "--append-system-prompt"
            | "--system-prompt-template"
            | "--session-dir" => {
                args.next();
            }
            _ if arg.starts_with("--profile=") => profile = arg.strip_prefix("--profile="),
            _ => {}
        }
    }
    Ok(profile)
}

// `getAgentDir()` is profile-scoped even when OMP has migrated its *data*
// to XDG. Skills stay under the config root, unlike journals and agent.db.
pub(super) fn agent_dir(
    cwd: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    command: &[String],
    journal: Option<&str>,
) -> Result<PathBuf> {
    let root = config_root(env, cwd, home);
    let inherited = env.get("OMP_PROFILE").or_else(|| env.get("PI_PROFILE"));
    let inferred = journal.and_then(|s| session_profile_flag(s, env, cwd, home));
    let profile = profile_flag(command)?
        .or_else(|| inferred.as_deref()?.strip_prefix("--profile="))
        .or_else(|| inherited.map(String::as_str))
        .unwrap_or("")
        .trim();
    if !matches!(profile, "" | "default") {
        ensure!(
            safe_name(profile)
                && profile.len() <= 64
                && !profile.bytes().any(|c| c.is_ascii_uppercase()),
            "Invalid OMP profile"
        );
        return Ok(root.join("profiles").join(profile).join("agent"));
    }
    if let Some(dir) = env.get("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        let derived = ["OMP_PROFILE", "PI_PROFILE"]
            .iter()
            .filter_map(|key| env.get(*key))
            .any(|p| safe_name(p) && root.join("profiles").join(p).join("agent") == Path::new(dir));
        if !derived {
            return Ok(lexical_path(&cwd.join(dir)));
        }
    }
    Ok(root.join("agent"))
}

struct Root {
    source: &'static str,
    path: PathBuf,
}

fn roots(
    scope: Scope,
    cwd: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    command: &[String],
    journal: Option<&str>,
) -> Result<Vec<Root>> {
    let mut roots = Vec::new();
    let mut add = |source, path| roots.push(Root { source, path });
    let base = match scope {
        Scope::Project => {
            ensure!(
                cwd != home && cwd.parent().is_some() && cwd != std::env::temp_dir(),
                "OMP does not discover project skills at this directory; choose global scope"
            );
            add("omp", cwd.join(".omp/skills"));
            for source in [".claude", ".codex", ".opencode"] {
                add(source, cwd.join(source).join("skills"));
            }
            cwd
        }
        Scope::Global => {
            let agent = agent_dir(cwd, home, env, command, journal)?;
            add("omp", agent.join("skills"));
            add("managed-skills", agent.join("managed-skills"));
            home
        }
    };
    for source in [".agents", ".agent"] {
        add(source, base.join(source).join("skills"));
    }
    Ok(roots)
}

fn safe_name(name: &str) -> bool {
    if name.len() > 96
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || name.ends_with('.')
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
}

#[derive(Deserialize)]
struct Header {
    name: Option<String>,
    description: Option<String>,
    enabled: Option<bool>,
    hide: Option<bool>,
    #[serde(rename = "disable-model-invocation", alias = "disableModelInvocation")]
    manual: Option<bool>,
}

// Never include YAML parser errors (which can quote untrusted input) or return
// credential-looking documents, even via a description in the list response.
fn check_content(content: &str) -> Result<()> {
    static CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?ix)-----BEGIN[\w\x20]*PRIVATE\x20KEY-----|(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-)[a-z0-9_-]{16,}|(?:api[_-]?key|password|secret|token|authorization)["']?\s*[:=]\s*["']?[a-z0-9_+/.=-]{6,}|\bbearer\s+[a-z0-9_+/.=-]{8,}|https?://[^/\s:@]+:[^/\s@]+@"#
    ).unwrap()
    });
    ensure!(
        content.len() <= LIMIT && !content.contains('\0'),
        "Expected UTF-8 Markdown up to 64 KiB"
    );
    ensure!(
        !CREDENTIAL.is_match(content),
        "Remove credentials from SKILL.md before managing it"
    );
    Ok(())
}

fn frontmatter(content: &str) -> Result<(&str, &str)> {
    let (_, rest) = content
        .split_once('\n')
        .filter(|(line, _)| line.trim_end() == "---")
        .context("Start SKILL.md with YAML frontmatter between --- lines")?;
    let mut len = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Ok((&rest[..len], &rest[len + line.len()..]));
        }
        len += line.len();
        ensure!(len <= MAX_HEADER, "Skill frontmatter exceeds 8 KiB");
    }
    bail!("Missing closing --- in SKILL.md")
}

fn parse(content: &str, fallback: Option<&str>, authored: bool) -> Result<Header> {
    check_content(content)?;
    let (yaml, body) = frontmatter(content)?;
    let mut head: Header = serde_yaml::from_str(yaml)
        .map_err(|_| anyhow::anyhow!("Invalid skill frontmatter; check YAML and boolean fields"))?;
    if head.name.is_none() {
        head.name = fallback.map(str::to_owned);
    }
    // YAML escape sequences and folded lines can form credentials not present
    // literally in the source. Check the decoded strings before projecting them.
    if let Some(description) = &head.description {
        check_content(description)?;
    }
    if let Some(name) = &head.name {
        check_content(name)?;
    }
    ensure!(
        head.name.as_deref().is_some_and(safe_name),
        "Use a name starting with a letter or digit, with only letters, digits, dots, underscores and hyphens"
    );
    if authored {
        ensure!(
            head.description
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            "Add a description to SKILL.md frontmatter"
        );
        ensure!(
            !body.trim().is_empty(),
            "Add instructions below the frontmatter"
        );
    }
    Ok(head)
}

// Preserve comments, unknown metadata, Markdown and line endings. If enabled is
// encoded in a complex YAML expression, require an explicit edit instead.
fn toggle(content: &str, dir: &str, enabled: bool) -> Result<String> {
    static FLAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^enabled[ \t]*:[ \t]*(?i:true|false)\b").unwrap());
    let (yaml, _) = frontmatter(content)?;
    let mut changed = content.to_owned();
    let start = content.find('\n').unwrap() + 1;
    if let Some(m) = FLAG.find(yaml) {
        let from = start + m.start() + m.as_str().find(':').unwrap() + 1;
        changed.replace_range(
            from..start + m.end(),
            if enabled { " true" } else { " false" },
        );
    } else {
        let newline = if content.starts_with("---\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        changed.insert_str(start, &format!("enabled: {enabled}{newline}"));
    }
    ensure!(
        parse(&changed, Some(dir), true)?.enabled == Some(enabled),
        "Edit the enabled field in SKILL.md directly"
    );
    Ok(changed)
}

fn summary(head: &Header, source: &str, dir: &str) -> Value {
    let description = head
        .description
        .as_deref()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect::<String>();
    json!({"source":source, "dir":dir, "name":head.name, "description":description,
        "enabled":head.enabled.unwrap_or(true), "manual":head.hide == Some(true) || head.manual == Some(true)})
}

fn list(roots: &[Root]) -> Result<Value> {
    let mut skills = Vec::new();
    let mut skipped = 0;
    let mut scanned = 0;
    let mut limited = false;
    'roots: for root in roots {
        let dir = match Directory::open(&root.path, false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) if root.source == "omp" => return Err(err.into()),
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        // Directory entries supply names only; all reads reopen via the pinned root.
        for entry in std::fs::read_dir(&root.path)? {
            if scanned >= SCAN_LIMIT {
                limited = true;
                break 'roots;
            }
            scanned += 1;
            let name = entry?.file_name();
            let Some(name) = name.to_str().filter(|name| safe_name(name)) else {
                skipped += 1;
                continue;
            };
            let result = (|| -> Result<Header> {
                let content = dir.child(name.as_ref())?.read()?;
                parse(&content, Some(name), root.source == "omp")
            })();
            match result {
                Ok(head) => skills.push(summary(&head, root.source, name)),
                Err(_) => skipped += 1,
            }
        }
    }
    skills.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(json!({"root": roots[0].path, "skills":skills, "skipped":skipped, "limited":limited}))
}

fn import(cwd: &Path, source: &str) -> Result<Value> {
    let path = Path::new(source);
    let relative = path.components().all(|part| {
        matches!(part, Component::Normal(name) if name.to_str().is_some_and(|s| !s.ends_with(['.', ' '])))
    });
    ensure!(
        source.len() <= 1024
            && !source.contains(':')
            && relative
            && path.file_name() == Some(FILE.as_ref()),
        "Use a relative path to a SKILL.md in this workspace"
    );
    let parent = cwd.join(path.parent().context("Missing source directory")?);
    let content = Directory::open(&parent, false)?.read()?;
    check_content(&content)?;
    Ok(json!({"content":content}))
}

fn operate(cwd: &Path, roots: &[Root], action: Action, input: &Value) -> Result<Value> {
    let native = &roots[0].path;
    if action == Action::List {
        return list(roots);
    }
    ensure!(
        native.to_str() == Some(required(input, "root")?),
        "OMP skill root changed; refresh before continuing"
    );
    if action == Action::Import {
        return import(cwd, required(input, "path")?);
    }
    if matches!(action, Action::Install | Action::Preview) {
        let content = required(input, "content")?;
        let edit = text(input, "dir");
        ensure!(edit.is_none_or(safe_name), "Invalid skill directory");
        let head = parse(content, edit, true)?;
        let name = head.name.as_deref().context("Add a name to SKILL.md")?;
        let dir = edit.unwrap_or(name);
        let path = native.join(dir).join(FILE);
        if action == Action::Preview {
            let mut result = summary(&head, "omp", dir);
            result["path"] = json!(path);
            return Ok(result);
        }
        ensure!(
            dir == name && edit.is_some(),
            "Confirm the new skill name first"
        );
        Directory::open(cwd, false)?;
        let root = Directory::open(native, true)?;
        root.mkdir(dir.as_ref())
            .context("Cannot create the skill directory; choose an unused name")?;
        let installed = root
            .child(dir.as_ref())
            .map_err(anyhow::Error::from)
            .and_then(|directory| directory.write(content, true));
        if installed.is_err() {
            root.remove_empty(dir.as_ref());
        }
        installed?;
        return Ok(json!({"path":path}));
    }
    let source = required(input, "source")?;
    ensure!(
        action == Action::Inspect || source == "omp",
        "External skills are read-only"
    );
    let root = roots
        .iter()
        .find(|r| r.source == source)
        .context("Unknown skill source")?;
    let dir = required(input, "dir")?;
    ensure!(safe_name(dir), "Invalid skill directory");
    let parent = Directory::open(&root.path, false)?;
    let directory = parent.child(dir.as_ref())?;
    let content = directory.read_document(action.writes())?;
    let head = parse(&content, Some(dir), source == "omp")?;
    let revision = hex::encode(Sha256::digest(content.as_bytes()));
    if action == Action::Inspect {
        let mut detail = summary(&head, source, dir);
        detail["path"] = json!(root.path.join(dir).join(FILE));
        detail["revision"] = Value::String(revision);
        detail["content"] = Value::String(content);
        return Ok(detail);
    }
    ensure!(
        required(input, "revision")? == revision,
        "SKILL.md changed; reload it before saving"
    );
    match action {
        Action::Save => {
            let update = required(input, "content")?;
            parse(update, Some(dir), true)?;
            directory.write(update, false)?;
        }
        Action::Enable | Action::Disable => {
            let updated = toggle(&content, dir, action == Action::Enable)?;
            directory.write(&updated, false)?;
        }
        Action::Uninstall => {
            directory.delete()?;
            drop(directory);
            // Never remove assets or scripts: even a previously single-file skill
            // may now contain another user's work.
            parent.remove_empty(dir.as_ref());
        }
        _ => unreachable!(),
    }
    Ok(json!({"dir":dir}))
}

#[cfg(test)]
mod tests;
