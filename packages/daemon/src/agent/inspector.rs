//! A read-only view over retained rows. Usage, permission edges and tool starts do
//! not survive timeline projection, so retain a small numeric journal alongside it.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{AgentManager, required};

const TURNS: usize = 24;
const ROWS: usize = 192;
const TOP: usize = 8;
const KEY: &str = "inspectorSamples";
const COUNTERS: [&str; 5] = [
    "inputTokens",
    "outputTokens",
    "cachedInputTokens",
    "contextWindowUsedTokens",
    "contextWindowMaxTokens",
];

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn push_bounded(list: &mut Value, sample: Value) {
    if !list.is_array() {
        *list = json!([]);
    }
    let list = list.as_array_mut().expect("inspector sample array");
    if list.len() >= TURNS {
        list.drain(..=list.len() - TURNS);
    }
    list.push(sample);
}

fn samples(list: &Value) -> &[Value] {
    let list = array(list);
    &list[list.len().saturating_sub(TURNS)..]
}

fn timestamp(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|t| t.timestamp_millis())
}

// Codex and Claude can emit integer token counts as JSON doubles.
fn counters(usage: &Value) -> Value {
    let mut result = json!({});
    for field in COUNTERS {
        if let Some(n) = usage[field].as_u64().or_else(|| {
            usage[field]
                .as_f64()
                .filter(|n| *n >= 0.0 && *n < u64::MAX as f64 && n.fract() == 0.0)
                .map(|n| n as u64)
        }) {
            result[field] = json!(n);
        }
    }
    result
}

fn is_build(command: &str) -> bool {
    let mut words = command[..command.floor_char_boundary(4096)].split_ascii_whitespace();
    let tool = words
        .next()
        .and_then(|word| word.rsplit(['/', '\\']).next());
    let action = words.next();
    match tool {
        Some("cargo") => matches!(
            action,
            Some("build" | "test" | "check" | "clippy" | "xtask")
        ),
        Some("make" | "ninja" | "gradle" | "gradlew" | "xcodebuild" | "mvn" | "pytest") => true,
        Some("cmake") => action == Some("--build"),
        Some("go" | "dotnet" | "bazel") => matches!(action, Some("build" | "test")),
        Some("npm" | "pnpm" | "yarn" | "bun") => {
            let script = if action == Some("run") {
                words.next()
            } else {
                action
            };
            matches!(
                script,
                Some("build" | "test" | "check" | "lint" | "typecheck")
            )
        }
        _ => false,
    }
}

// Disjoint wall time, not the sum of overlapping call durations. Approval
// blocks take precedence over builds, then other tools, then response time.
fn advance(turn: &mut Value, now: i64) {
    let previous = turn["at"].as_i64().or_else(|| turn["startMs"].as_i64());
    let Some(previous) = previous else { return };
    if now < previous {
        turn["partial"] = json!(true);
        return;
    }
    let open = turn["open"].as_object();
    let field = if turn["waiting"] == true {
        "approvalMs"
    } else if open.is_some_and(|calls| calls.values().any(|build| build == true)) {
        "buildMs"
    } else if open.is_some_and(|calls| !calls.is_empty()) {
        "toolMs"
    } else {
        "responseMs"
    };
    turn[field] = json!(turn[field].as_i64().unwrap_or(0) + now - previous);
    turn["at"] = json!(now);
}

// Notices and messages use tool cards for presentation, not tool execution.
fn tool_call(item: &Value) -> bool {
    item["type"] == "tool_call"
        && item["metadata"]["synthetic"] != true
        && !item["agentMessage"].is_object()
}

pub(super) fn record(snapshot: &mut Value, event: &Value) {
    let kind = event["type"].as_str().unwrap_or_default();
    if kind == "timeline" && !tool_call(&event["item"]) {
        if event["item"]["type"] == "compaction" && event["item"]["status"] == "completed" {
            // Preserve readings for the inspector's before/after comparison, but
            // never project a pre-compaction growth rate into the new window.
            snapshot[KEY]["resetMs"] = json!(chrono::Utc::now().timestamp_millis());
            return;
        }
        // Retry notices are evidence, not tool starts. Record them once without
        // adding a new timing interval to an existing turn.
        if event["item"]["metadata"]["synthetic"] == true
            && matches!(
                event["item"]["metadata"]["source"].as_str(),
                Some("omp_auto_retry_start" | "omp_retry_fallback_applied")
            )
            && let Some(id) = event["turnId"]
                .as_str()
                .or_else(|| snapshot["activeTurnId"].as_str())
            && let Some(index) = array(&snapshot[KEY]["turns"])
                .iter()
                .rposition(|t| t["id"] == id)
        {
            super::models::capture(&mut snapshot[KEY]["turns"][index], event);
            return;
        }
        // Most calls are streaming text. An accepted foreground start may
        // precede the first provider lifecycle event.
        if !snapshot["activeTurnId"].is_string()
            || array(&snapshot[KEY]["turns"])
                .last()
                .is_some_and(|turn| turn["id"] == snapshot["activeTurnId"])
        {
            return;
        }
    } else if !matches!(
        kind,
        "timeline"
            | "turn_started"
            | "turn_completed"
            | "turn_failed"
            | "turn_canceled"
            | "usage_updated"
            | "permission_requested"
            | "permission_resolved"
    ) {
        return;
    }
    record_at(snapshot, event, chrono::Utc::now().timestamp_millis());
}

fn record_at(snapshot: &mut Value, event: &Value, now: i64) {
    let kind = event["type"].as_str().unwrap_or_default();
    let finished = matches!(kind, "turn_completed" | "turn_failed" | "turn_canceled");
    let usage = event["usage"]
        .is_object()
        .then(|| counters(&event["usage"]));
    if let Some(used) = usage
        .as_ref()
        .and_then(|u| u["contextWindowUsedTokens"].as_u64())
    {
        let limit = usage
            .as_ref()
            .and_then(|u| u["contextWindowMaxTokens"].as_u64());
        push_bounded(&mut snapshot[KEY]["windows"], json!([now, used, limit]));
    }
    let Some(id) = event["turnId"]
        .as_str()
        .or_else(|| snapshot["activeTurnId"].as_str())
        .filter(|id| !id.is_empty() && id.len() <= 256)
    else {
        return;
    };
    let turns = array(&snapshot[KEY]["turns"]);
    let index = match turns.iter().rposition(|t| t["id"] == id) {
        Some(index) => index,
        None => {
            let start = timestamp(&snapshot["activeTurn"]["startedAt"])
                .filter(|_| snapshot["activeTurnId"] == id)
                .or_else(|| (kind == "turn_started").then_some(now));
            if start.is_none() && !finished {
                return;
            }
            let model = snapshot["runtimeInfo"]["model"]
                .as_str()
                .or_else(|| snapshot["config"]["model"].as_str())
                .filter(|name| name.len() <= 256);
            let sample = json!({"id":id,"model":model,"startMs":start});
            let index = turns.len().min(TURNS - 1);
            push_bounded(&mut snapshot[KEY]["turns"], sample);
            index
        }
    };
    let waiting = !array(&snapshot["pendingPermissions"]).is_empty();
    let turn = &mut snapshot[KEY]["turns"][index];
    super::models::capture(turn, event);
    if let Some(usage) = usage {
        turn["usage"] = usage;
    }
    // OMP polls session stats after settlement. Do not extend the turn to
    // include the poll, nor reassign a late sample to a newer foreground turn.
    if turn["endMs"].is_number() {
        return;
    }
    let item = &event["item"];
    if tool_call(item) {
        let Some(call) = item["callId"]
            .as_str()
            .filter(|v| !v.is_empty() && v.len() <= 1024)
        else {
            turn["partial"] = json!(true);
            return;
        };
        let mut key = [0; 24];
        hex::encode_to_slice(&Sha256::digest(call.as_bytes())[..12], &mut key)
            .expect("two hex digits per byte");
        let key = std::str::from_utf8(&key).expect("ASCII hex");
        if item["status"] == "running" {
            let build = item["detail"]["type"] == "shell"
                && item["detail"]["command"].as_str().is_some_and(is_build);
            // Streaming output often replaces a running card many times. It
            // doesn't change the interval or consume another concurrent slot.
            let previous = turn["open"][key].as_bool();
            if previous == Some(build) && turn["waiting"] == waiting {
                return;
            }
            advance(turn, now);
            if previous.is_none()
                && turn["open"]
                    .as_object()
                    .is_some_and(|calls| calls.len() >= 32)
            {
                turn["partial"] = json!(true);
            } else {
                turn["open"][key] = json!(build);
            }
        } else {
            advance(turn, now);
            if turn["open"]
                .as_object_mut()
                .and_then(|calls| calls.remove(key))
                .is_none()
            {
                turn["partial"] = json!(true);
            }
        }
    } else {
        advance(turn, now);
    }
    if finished {
        if turn["open"]
            .as_object()
            .is_some_and(|calls| !calls.is_empty())
        {
            turn["partial"] = json!(true);
        }
        let fields = turn.as_object_mut().expect("turn sample");
        for key in ["open", "waiting", "at"] {
            fields.remove(key);
        }
        turn["endMs"] = json!(now);
        turn["outcome"] = json!(kind);
    } else {
        turn["waiting"] = json!(waiting);
    }
}

pub(super) fn context_readings(snapshot: &Value) -> (Value, &[Value], &[Value], i64) {
    let journal = &snapshot[KEY];
    (
        counters(&snapshot["lastUsage"]),
        samples(&journal["windows"]),
        samples(&journal["turns"]),
        journal["resetMs"].as_i64().unwrap_or(i64::MIN),
    )
}

pub(super) fn active_tool(snapshot: &Value) -> Option<&'static str> {
    let turn = samples(&snapshot[KEY]["turns"]).last()?;
    if turn["id"] != snapshot["activeTurnId"] {
        return None;
    }
    let calls = turn["open"].as_object().filter(|calls| !calls.is_empty())?;
    Some(if calls.values().any(|build| build == true) {
        "build"
    } else {
        "tool"
    })
}

// UTF-8 byte estimates intentionally avoid tokenizing or retaining the text.
// Bound traversal of arbitrary structured tool results, including nested data.
fn bytes(value: &Value) -> u64 {
    fn visit(value: &Value, remaining: &mut usize, depth: usize) -> u64 {
        *remaining -= 1;
        match value {
            Value::String(s) => s.len() as u64,
            Value::Array(_) | Value::Object(_) if depth == 1 => 0,
            Value::Array(items) => {
                let mut size = 0;
                for item in items {
                    if *remaining == 0 {
                        break;
                    }
                    size += visit(item, remaining, depth - 1) + 1;
                }
                size
            }
            Value::Object(fields) => {
                let mut size = 0;
                for (name, item) in fields {
                    if *remaining == 0 {
                        break;
                    }
                    size += name.len() as u64 + 4 + visit(item, remaining, depth - 1);
                }
                size
            }
            Value::Null => 0,
            _ => 4,
        }
    }
    visit(value, &mut 8192, 16)
}

fn tokens(size: u64) -> u64 {
    size.div_ceil(4)
}

#[derive(Default)]
struct Content {
    text: u64,
    tools: u64,
    attachments: u64,
    images: usize,
    files: usize,
}

impl Content {
    fn add(&mut self, item: &Value) -> u64 {
        let before = self.text + self.tools + self.attachments;
        match item["type"].as_str() {
            Some("user_message" | "assistant_message" | "reasoning") => {
                if !crate::activity::usage_only(item) {
                    self.text += bytes(&item["text"]);
                }
                self.images += array(&item["images"]).len();
                for attachment in array(&item["attachments"]).iter().take(128) {
                    if attachment["type"] == "image" {
                        self.images += 1;
                    } else {
                        self.files += 1;
                        self.attachments += if attachment["type"] == "text" {
                            bytes(&attachment["text"])
                        } else {
                            bytes(attachment)
                        };
                    }
                }
            }
            Some("tool_call") if !tool_call(item) => {
                self.text += bytes(&item["detail"]["text"]);
            }
            Some("tool_call") => {
                let detail = &item["detail"];
                let output = match detail["type"].as_str() {
                    Some("read" | "search") => &detail["content"],
                    Some("plain_text") => &detail["text"],
                    Some("fetch") => &detail["result"],
                    _ => &detail["output"],
                };
                self.tools += if output.is_null() {
                    bytes(&item["error"])
                } else {
                    bytes(output)
                };
            }
            _ => {}
        }
        self.text + self.tools + self.attachments - before
    }
}

#[derive(Default)]
struct Group<'a> {
    id: Option<&'a str>,
    seq: u64,
    first: Option<i64>,
    last: Option<i64>,
    size: u64,
}

impl Group<'_> {
    fn span(&self) -> Option<i64> {
        self.last?.checked_sub(self.first?).filter(|ms| *ms > 0)
    }
}

fn timing(samples: &[Value], groups: &[Group<'_>]) -> Value {
    let mut totals = [0_i64; 4];
    let mut measured = 0;
    let mut incomplete = false;
    let mut idle = None;
    let mut previous = None;
    for turn in samples {
        let pair = turn["startMs"].as_i64().zip(turn["endMs"].as_i64());
        let Some((start, end)) = pair.filter(|(s, e)| s <= e) else {
            previous = None;
            incomplete = true;
            continue;
        };
        if let Some(last) = previous.filter(|last| *last <= start) {
            *idle.get_or_insert(0) += start - last;
        }
        previous = Some(end);
        incomplete |= turn["partial"] == true;
        measured += 1;
        for (total, field) in
            totals
                .iter_mut()
                .zip(["responseMs", "toolMs", "buildMs", "approvalMs"])
        {
            *total += turn[field].as_i64().unwrap_or(0);
        }
    }
    let observed: i64 = groups.iter().filter_map(Group::span).sum();
    json!({"measured":measured,"partial":incomplete,"idle":idle,
        "observed":(observed > 0).then_some(observed),
        "response":totals[0],"tool":totals[1],"build":totals[2],"approval":totals[3]})
}

fn compactions(markers: &[&Value], windows: &[Value]) -> Vec<Value> {
    markers
        .iter()
        .enumerate()
        .rev()
        .take(TOP)
        .map(|(i, row)| {
            let item = &row["item"];
            let time = timestamp(&row["timestamp"]);
            let adjacent =
                |index: usize| markers.get(index).and_then(|r| timestamp(&r["timestamp"]));
            let previous = i.checked_sub(1).and_then(adjacent);
            let next = adjacent(i + 1);
            let earlier = time.and_then(|at| {
                windows.iter().rev().find(|s| {
                    s[0].as_i64()
                        .is_some_and(|ms| ms < at && (i == 0 || previous.is_some_and(|t| ms > t)))
                })
            });
            let later = time.and_then(|at| {
                windows.iter().find(|s| {
                    s[0].as_i64().is_some_and(|ms| {
                        ms > at && (i + 1 == markers.len() || next.is_some_and(|t| ms < t))
                    })
                })
            });
            let completed = item["status"] == "completed";
            let status = match item["status"].as_str() {
                Some("failed") => "failed",
                Some("skipped") => "skipped",
                Some("loading") => "loading",
                _ if completed => match item["trigger"].as_str() {
                    Some("manual") => "manual",
                    Some("auto") => "auto",
                    Some("handoff") => "handoff",
                    Some("clear") => "clear",
                    _ => "completed",
                },
                _ => "unknown",
            };
            json!({"seq":row["seqStart"].as_u64(),"time":time,"status":status,
            "before":item["preTokens"].as_u64(),"after":item["postTokens"].as_u64(),
            "prior":earlier.and_then(|s| s[1].as_u64()),
            "next":later.filter(|_| completed).and_then(|s| s[1].as_u64())})
        })
        .collect()
}

fn path_key<'a>(path: &'a str, cwd: &str) -> Option<&'a str> {
    if path.len() > 4096 || path.contains("://") {
        return None;
    }
    let path = Path::new(path);
    let relative = if path.is_absolute() {
        path.strip_prefix(cwd).ok()?
    } else {
        path
    };
    if relative
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return None;
    }
    let relative = relative.strip_prefix(".").unwrap_or(relative).to_str()?;
    let relative = relative.strip_suffix(":raw").unwrap_or(relative);
    let file = relative
        .rsplit_once(':')
        .filter(|(_, suffix)| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"-,+".contains(&b))
        })
        .map_or(relative, |(file, _)| file);
    let file = file.strip_suffix(":raw").unwrap_or(file);
    (!file.is_empty()).then_some(file)
}

fn file_label(path: &str) -> Option<&str> {
    // Keep the full key only in the aggregation map. Avoid directories,
    // dotfiles, URLs and opaque names in the wire result.
    let name = Path::new(path).file_name()?.to_str()?;
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty()
        || stem.len() > 48
        || extension.len() > 10
        || name.starts_with('.')
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
        || super::memory::sensitive(name)
    {
        return None;
    }
    Some(name)
}

fn report(page: &Value, journal: &Value, cwd: &str) -> Value {
    let rows = array(&page["rows"]);
    let mut groups: Vec<Group<'_>> = Vec::new();
    let mut markers = Vec::new();
    let mut outputs = Vec::new();
    let mut reads = HashMap::new();
    let mut content = Content::default();
    for row in rows {
        let item = &row["item"];
        let seq = row["seqStart"].as_u64().unwrap_or_default();
        if item["type"] == "compaction" {
            if item["status"] != "loading"
                && markers
                    .last()
                    .is_some_and(|r: &&Value| r["item"]["status"] == "loading")
            {
                markers.pop();
            }
            if item["status"] == "completed" {
                content = Content::default();
            }
            markers.push(row);
            continue;
        }
        let size = content.add(item);
        if tool_call(item) {
            let detail = &item["detail"];
            let kind = match detail["type"].as_str() {
                Some("read") => "read",
                Some("shell") if is_build(detail["command"].as_str().unwrap_or_default()) => {
                    "build"
                }
                Some("shell") => "shell",
                Some("search") => "search",
                Some("fetch") => "fetch",
                _ => "tool",
            };
            if size > 0 {
                outputs.push((size, seq, kind));
            }
            if kind == "read"
                && item["status"] == "completed"
                && let Some(file) = detail["filePath"]
                    .as_str()
                    .and_then(|path| path_key(path, cwd))
            {
                let entry = reads.entry(file).or_insert((0_usize, 0_u64, seq));
                entry.0 += 1;
                entry.1 += size;
            }
        } else if !matches!(
            item["type"].as_str(),
            Some("user_message" | "assistant_message" | "reasoning" | "tool_call")
        ) {
            continue;
        }
        let id = row["turnId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256);
        let starts = groups.last().is_none_or(|g| match id {
            Some(id) => g.id != Some(id),
            None => item["type"] == "user_message",
        });
        if starts {
            groups.push(Group {
                id,
                seq,
                ..Group::default()
            });
        }
        let group = groups.last_mut().expect("current group");
        if let Some(at) = timestamp(&row["timestamp"]) {
            group.first = Some(group.first.map_or(at, |t| t.min(at)));
            group.last = Some(group.last.map_or(at, |t| t.max(at)));
        }
        group.size += size;
    }
    let recorded = samples(&journal["turns"]);
    let turns: Vec<_> = groups
        .iter()
        .rev()
        .take(TURNS)
        .map(|group| {
            let sample = group
                .id
                .and_then(|id| recorded.iter().rev().find(|turn| turn["id"] == id));
            let usage = sample
                .filter(|turn| turn["usage"].is_object())
                .map(|turn| &turn["usage"]);
            let used = usage.and_then(|u| u["contextWindowUsedTokens"].as_u64());
            json!({"seq":group.seq,"added":tokens(group.size),"used":used,"span":group.span(),
            "input":usage.and_then(|u| u["inputTokens"].as_u64()),
            "output":usage.and_then(|u| u["outputTokens"].as_u64()),
            "cache":usage.and_then(|u| u["cachedInputTokens"].as_u64())})
        })
        .collect();
    outputs.sort_unstable_by(|a, b| b.cmp(a));
    let outputs: Vec<_> = outputs
        .into_iter()
        .take(TOP)
        .map(|(size, seq, kind)| json!({"seq":seq,"kind":kind,"tokens":tokens(size)}))
        .collect();
    let mut repeated: Vec<_> = reads
        .into_iter()
        .filter(|(_, (count, _, _))| *count > 1)
        .collect();
    repeated.sort_unstable_by_key(|&(_, stats)| std::cmp::Reverse(stats));
    let repeated: Vec<_> = repeated.into_iter().take(TOP).map(|(path, (count, size, seq))| {
        json!({"seq":seq,"file":file_label(path),"count":count,"tokens":tokens(size)})
    }).collect();
    json!({"rows":rows.len(),"older":page["hasOlder"] == true,
        "turns":turns,"time":timing(recorded, &groups),"outputs":outputs,"repeated":repeated,
        "compactions":compactions(&markers, samples(&journal["windows"])),
        "conversation":tokens(content.text),"tools":tokens(content.tools),
        "attachments":tokens(content.attachments),"images":content.images,"files":content.files})
}

pub(super) async fn execute(
    manager: &AgentManager,
    _context: &crate::transport::RequestContext,
    agent: &Value,
    _workspace: &Value,
    input: &Value,
) -> Result<Value> {
    ensure!(input["action"] == "inspect", "Unknown inspector action");
    let id = required(agent, "id")?;
    let cwd = required(agent, "cwd")?;
    let provider = required(agent, "provider")?;
    let app = manager.app()?;
    let entry = app.providers.entry(provider).ok();
    let family = entry.as_ref().map_or(provider, |p| p.spec.family.as_str());
    // Tail pages expand to cover overlapping sequence ranges for sync. This
    // view only needs the most recent projected rows, even for long-lived cards.
    let page = manager
        .observe_timeline(id, &json!({"direction":"before","limit":ROWS}))
        .await?;
    let mut data = report(&page, &agent[KEY], cwd);
    drop(page);
    let daemon = app.config.snapshot();
    let config = &agent["config"];
    let catalog = app.mcp.inspector_catalog(id, &daemon, config).await?;
    let system = bytes(&config["systemPrompt"]) + bytes(&daemon["appendSystemPrompt"]);
    let instructions = if family == "claude" {
        "CLAUDE.md"
    } else {
        "AGENTS.md"
    };
    let project = tokio::fs::symlink_metadata(Path::new(cwd).join(instructions))
        .await
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| tokens(meta.len()));
    let schemas = tokens(bytes(&catalog));
    let mut usage = counters(&agent["lastUsage"]);
    // With only get_state.contextUsage available the Pi/OMP adapter fills
    // missing session counters with zero. Do not advertise those as readings.
    if matches!(family, "omp" | "pi") {
        let fields = usage.as_object_mut().expect("usage counters");
        if COUNTERS[..3]
            .iter()
            .all(|&key| fields.get(key).is_none_or(|v| v == 0))
        {
            for key in &COUNTERS[..3] {
                fields.remove(*key);
            }
        }
        for turn in data["turns"].as_array_mut().expect("turn readings") {
            if turn["input"] == 0 && turn["cache"] == 0 && turn["output"] == 0 {
                for field in ["input", "cache", "output"] {
                    turn[field] = Value::Null;
                }
            }
        }
    }
    data["usage"] = usage;
    data["scope"] = json!(match family {
        "omp" | "pi" => "session",
        "codex" => "request",
        "claude" => "result",
        _ => "latest",
    });
    data["omp"] = json!(family == "omp" && entry.is_some());
    data["unverified"] = json!(agent["historySync"]["status"] != "complete");
    data["system"] = json!(tokens(system));
    data["project"] = json!(project);
    data["instructionFile"] = json!(instructions);
    data["schemas"] = json!(schemas);
    data["schemaCount"] = json!(array(&catalog).len());
    data["overhead"] = json!(tokens(system) + project.unwrap_or(0) + schemas);
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_tools_and_parallel_permissions_do_not_inflate_wall_time() {
        let mut snapshot = json!({"config":{"model":"m"}});
        let tool = |call: &str, command: &str, status: &str| {
            json!({"type":"timeline","turnId":"t","item":{"type":"tool_call","callId":call,
                "status":status,"detail":{"type":"shell","command":command}}})
        };
        record_at(
            &mut snapshot,
            &json!({"type":"turn_started","turnId":"t"}),
            1000,
        );
        record_at(&mut snapshot, &tool("a", "ls", "running"), 1100);
        record_at(&mut snapshot, &tool("b", "cargo test", "running"), 1200);
        snapshot["pendingPermissions"] = json!([{"id":"a"},{"id":"b"}]);
        record_at(
            &mut snapshot,
            &json!({"type":"permission_requested","turnId":"t"}),
            1300,
        );
        snapshot["pendingPermissions"] = json!([{"id":"a"}]);
        record_at(
            &mut snapshot,
            &json!({"type":"permission_resolved","turnId":"t"}),
            1400,
        );
        snapshot["pendingPermissions"] = json!([]);
        record_at(
            &mut snapshot,
            &json!({"type":"permission_resolved","turnId":"t"}),
            1600,
        );
        record_at(&mut snapshot, &tool("a", "ls", "completed"), 1700);
        record_at(&mut snapshot, &tool("b", "cargo test", "completed"), 1800);
        record_at(
            &mut snapshot,
            &json!({"type":"turn_completed","turnId":"t"}),
            2100,
        );
        record_at(
            &mut snapshot,
            &json!({"type":"turn_started","turnId":"new"}),
            3000,
        );
        record_at(
            &mut snapshot,
            &json!({"type":"usage_updated","turnId":"t",
            "usage":{"contextWindowUsedTokens":512.0,"cachedInputTokens":12,"private":"secret"}}),
            3100,
        );
        record_at(
            &mut snapshot,
            &json!({"type":"turn_failed","turnId":"new"}),
            3400,
        );
        let turns = array(&snapshot[KEY]["turns"]);
        assert_eq!(turns[0]["endMs"], 2100);
        assert_eq!(
            turns[0]["usage"],
            json!({"contextWindowUsedTokens":512,"cachedInputTokens":12})
        );
        assert_eq!(turns[1]["outcome"], "turn_failed");
        let time = timing(turns, &[]);
        assert_eq!(time["response"], 800);
        assert_eq!(time["tool"], 100);
        assert_eq!(time["build"], 300);
        assert_eq!(time["approval"], 300);
        assert_eq!(time["idle"], 900);
    }

    #[test]
    fn reduced_window_keeps_prior_evidence_without_exporting_tool_bodies() {
        let page = json!({"hasOlder":true,"rows":[
            {"seqStart":1,"turnId":"a","item":{"type":"user_message","text":"private"}},
            {"seqStart":2,"turnId":"a","item":{"type":"tool_call","status":"completed",
                "detail":{"type":"read","filePath":"./src/lib.rs","content":"abcdefgh"}}},
            {"seqStart":3,"item":{"type":"compaction","status":"loading"}},
            {"seqStart":4,"timestamp":"1970-01-01T00:00:02Z","item":{"type":"compaction","status":"completed","preTokens":900}},
            {"seqStart":5,"turnId":"b","item":{"type":"user_message","text":"한글",
                "attachments":[{"type":"text","text":"secret"}],"images":[{"data":"private"}]}},
            {"seqStart":6,"turnId":"b","item":{"type":"tool_call","status":"completed",
                "detail":{"type":"read","filePath":"src/lib.rs:2-7","content":"abc"}}},
            {"seqStart":7,"turnId":"b","item":{"type":"tool_call","status":"completed",
                "detail":{"type":"write","content":"not a tool output"}}}
        ]});
        let data = report(
            &page,
            &json!({"windows":[[1500,901],[2500,455]],
            "turns":[{"id":"b","usage":{"contextWindowUsedTokens":455}}]}),
            "/repo",
        );
        assert_eq!(data["conversation"], 2);
        assert_eq!(data["tools"], 1);
        assert_eq!(data["images"], 1);
        assert_eq!(data["attachments"], 2);
        assert_eq!(data["turns"][0]["used"], 455);
        assert_eq!(data["outputs"][0]["seq"], 2);
        assert_eq!(data["repeated"][0]["count"], 2);
        assert_eq!(array(&data["compactions"]).len(), 1);
        assert_eq!(data["compactions"][0]["before"], 900);
        assert!(data["compactions"][0]["after"].is_null());
        assert_eq!(data["compactions"][0]["next"], 455);
        assert!(!data.to_string().contains("private"));
        assert!(!data.to_string().contains("secret"));
    }

    #[test]
    fn omp_request_rows_keep_measured_usage_without_inflating_conversation_size() {
        let page = json!({"rows":[
            {"seqStart":1,"turnId":"a","item":{"type":"assistant_message","text":"done","ompRequest":{"totalTokens":10}}},
            {"seqStart":2,"turnId":"a","item":{"type":"reasoning","text":" \n","ompRequest":{"totalTokens":20}}}
        ]});
        let journal = json!({"turns":[{"id":"a","usage":{"contextWindowUsedTokens":55}}]});
        let data = report(&page, &journal, "/repo");
        assert_eq!(data["rows"], 2);
        assert_eq!(data["conversation"], 1);
        assert_eq!(data["turns"][0]["added"], 1);
        assert_eq!(data["turns"][0]["used"], 55);
    }

    #[test]
    fn projected_notices_are_not_tool_runs_or_outputs() {
        let mut snapshot = json!({"activeTurnId":"t"});
        record_at(
            &mut snapshot,
            &json!({"type":"turn_started","turnId":"t"}),
            0,
        );
        let mut rows = Vec::new();
        for item in [
            json!({"type":"tool_call","status":"completed","callId":"notice",
                "metadata":{"synthetic":true},"detail":{"type":"plain_text","text":"notice!!"}}),
            json!({"type":"tool_call","status":"completed","callId":"sender",
                "agentMessage":{"text":"sent"},"detail":{"type":"plain_text","text":"sent"}}),
        ] {
            record_at(&mut snapshot, &json!({"type":"timeline","item":item}), 1);
            rows.push(json!({"turnId":"t","item":item}));
        }
        record_at(
            &mut snapshot,
            &json!({"type":"turn_completed","turnId":"t"}),
            10,
        );
        let data = report(&json!({"rows":rows}), &snapshot[KEY], "/repo");
        assert_eq!(data["conversation"], 3);
        assert_eq!(data["tools"], 0);
        assert_eq!(data["turns"][0]["added"], 3);
        assert!(array(&data["outputs"]).is_empty());
        assert_eq!(data["time"]["partial"], false);
    }

    #[test]
    fn read_ranges_are_local_and_preserve_first_output_attribution() {
        let rows: Vec<_> = [
            "src/lib.rs:raw:1-5",
            "../other/lib.rs",
            "src/lib.rs:8+2:raw",
            "./src/lib.rs",
            "https://example.test/lib.rs",
            "../other/lib.rs",
        ]
        .iter()
        .enumerate()
        .map(|(i, path)| {
            json!({"seqStart":i+1,"item":{"type":"tool_call","status":"completed",
            "detail":{"type":"read","filePath":path,"content":"1234"}}})
        })
        .collect();
        let data = report(&json!({"rows":rows}), &Value::Null, "/repo");
        assert_eq!(
            data["repeated"],
            json!([{"seq":1,"file":"lib.rs","count":3,"tokens":3}])
        );
        assert_eq!(data["tools"], 6);
    }

    #[test]
    fn sensitive_basenames_keep_the_read_counts_but_not_the_name() {
        let rows: Vec<_> = (1..=2)
            .map(|seq| {
                json!({"seqStart":seq,"item":{"type":"tool_call","status":"completed",
                "detail":{"type":"read","filePath":"src/api-key.json","content":"private data"}}})
            })
            .collect();
        let data = report(&json!({"rows":rows}), &Value::Null, "/repo");
        assert_eq!(data["repeated"][0]["count"], 2);
        assert_eq!(data["repeated"][0]["tokens"], 6);
        assert!(data["repeated"][0]["file"].is_null());
        assert!(!data.to_string().contains("api-key"));
    }

    #[test]
    fn depth_cutoff_does_not_count_unvisited_children_as_output() {
        let mut output = Value::Array(vec![Value::Null; 128]);
        for _ in 0..15 {
            output = Value::Array(vec![output]);
        }
        let page = json!({"rows":[{"seqStart":1,"item":{"type":"tool_call",
            "detail":{"type":"unknown","output":output}}}]});
        let data = report(&page, &Value::Null, "/repo");
        assert_eq!(data["tools"], 4);
        assert_eq!(data["outputs"][0]["tokens"], 4);
    }

    #[test]
    fn a_streamed_update_at_capacity_is_not_a_missing_tool() {
        let mut snapshot = json!({"activeTurnId":"t"});
        record_at(
            &mut snapshot,
            &json!({"type":"turn_started","turnId":"t"}),
            0,
        );
        let tool = |i: usize, status: &str| {
            json!({"type":"timeline","item":{"type":"tool_call","callId":i.to_string(),
                "status":status,"detail":{"type":"shell","command":"ls"}}})
        };
        for i in 0..32 {
            record_at(&mut snapshot, &tool(i, "running"), 1);
        }
        record_at(&mut snapshot, &tool(0, "running"), 2);
        for i in 0..32 {
            record_at(&mut snapshot, &tool(i, "completed"), 3);
        }
        record_at(
            &mut snapshot,
            &json!({"type":"turn_completed","turnId":"t"}),
            4,
        );
        let time = timing(samples(&snapshot[KEY]["turns"]), &[]);
        assert_eq!(time["partial"], false);
        assert_eq!(time["tool"], 2);
        assert_eq!(time["response"], 2);
    }

    #[test]
    #[ignore = "explicit inspector streaming timing"]
    fn perf_inspector_running_cards() {
        let mut snapshot = json!({"activeTurnId":"t"});
        record_at(
            &mut snapshot,
            &json!({"type":"turn_started","turnId":"t"}),
            0,
        );
        let mut event = json!({"type":"timeline","item":{"type":"tool_call","status":"running",
            "callId":"one","detail":{"type":"shell","command":"cargo check"}}});
        let start = std::time::Instant::now();
        for at in 1..=2048 {
            record_at(&mut snapshot, &event, at);
        }
        eprintln!("2048 running tool updates: {:?}", start.elapsed());
        event["item"]["status"] = json!("completed");
        record_at(&mut snapshot, &event, 2049);
        record_at(
            &mut snapshot,
            &json!({"type":"turn_completed","turnId":"t"}),
            2050,
        );
        let time = timing(samples(&snapshot[KEY]["turns"]), &[]);
        assert_eq!(time["build"], 2048);
        assert_eq!(time["response"], 2);
        assert_eq!(time["partial"], false);
    }

    #[test]
    fn missing_samples_stay_unknown_and_window_readings_do_not_cross_compactions() {
        let page = json!({"rows":[
            {"seqStart":1,"timestamp":"1970-01-01T00:00:01Z","item":{"type":"compaction","status":"completed"}},
            {"seqStart":2,"timestamp":"1970-01-01T00:00:03Z","item":{"type":"compaction","status":"completed"}},
            {"seqStart":3,"item":{"type":"user_message","text":"hello"}}
        ]});
        let data = report(&page, &json!({"windows":[[4000,800]]}), "/repo");
        assert_eq!(data["time"]["measured"], 0);
        assert!(data["time"]["idle"].is_null());
        assert!(data["turns"][0]["used"].is_null());
        assert!(data["compactions"][1]["next"].is_null());
        assert_eq!(data["compactions"][0]["next"], 800);

        let mut missing_time = page;
        missing_time["rows"][1]["timestamp"] = Value::Null;
        let data = report(&missing_time, &json!({"windows":[[4000,800]]}), "/repo");
        assert!(data["compactions"][1]["next"].is_null());
    }
}
