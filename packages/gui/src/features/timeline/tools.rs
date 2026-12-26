//! Ports of `stream/tool_call_display.dart` (protocol tool-call-display.ts,
//! psess-tool-presentation/*, tool-call icon/file-path utils,
//! tool-calls/presentation.ts) and the data side of `tool_call_details.dart`.

use super::i18n::{t, ta};
use super::images::ImageUri;
use super::json::*;
use crate::features::files::images::WeakImageUri;
use psess_protocol::helpers::psess_tool_leaf_name;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::rc::{Rc, Weak};

// ---- summary-text.ts ----

const MAX_SUMMARY_CHARS: usize = 120;
const SCAN_WINDOW_CHARS: usize = MAX_SUMMARY_CHARS * 4;

/// Collapses whitespace and caps at 120 characters with a trailing ellipsis.
pub fn to_summary_text(value: &str) -> Option<String> {
    let cutoff = value.char_indices().nth(SCAN_WINDOW_CHARS);
    let window = cutoff.map_or(value, |(end, _)| &value[..end]);
    let mut words = window.split_whitespace();
    let mut collapsed = words.next()?.to_owned();
    for word in words {
        collapsed.push(' ');
        collapsed.push_str(word);
    }
    if cutoff.is_some() || collapsed.chars().count() > MAX_SUMMARY_CHARS {
        if let Some((end, _)) = collapsed.char_indices().nth(MAX_SUMMARY_CHARS - 1) {
            collapsed.truncate(collapsed[..end].trim_end().len());
        }
        collapsed.push('…');
    }
    Some(collapsed)
}

/// A running badge follows the last line, including in-place progress. Do
/// not scan or copy a whole log just to measure a collapsed row.
fn shell_progress(output: &str) -> Option<String> {
    let start = output.ceil_char_boundary(output.len().saturating_sub(SCAN_WINDOW_CHARS * 4));
    let line = output[start..].trim_end().rsplit(['\r', '\n']).next()?;
    if line.chars().any(|c| c.is_control() && c != '\t') {
        return None;
    }
    to_summary_text(line)
}

// ---- path-utils.ts ----

pub fn strip_cwd_prefix(file_path: &str, cwd: Option<&str>) -> String {
    psess_protocol::helpers::strip_cwd_prefix(file_path, cwd)
}

pub fn is_psess_tool_name(name: &str) -> bool {
    psess_tool_leaf_name(name).is_some()
}

// ---- psess-tool-presentation/catalog.ts ----

#[derive(Clone, Copy)]
enum Context {
    None,
    Field(&'static [&'static str]),
    TargetAgent,
    FieldOrTargetAgent(&'static str),
    Workspace,
    Viewport,
}

struct PsessEntry {
    context: Context,
    prompt_field: Option<&'static str>,
    input_order: &'static [&'static str],
    output_fields: Option<&'static [&'static str]>,
}

const WORKSPACE_FIELDS: &[&str] = &[
    "title",
    "workspaceId",
    "projectId",
    "isolation",
    "path",
    "mode",
    "worktreeSlug",
    "branchName",
    "baseBranch",
    "branch",
    "prNumber",
    "forge",
];
const AGENT_FIELDS: &[&str] = &[
    "serverId",
    "title",
    "agentId",
    "provider",
    "workspaceId",
    "cwd",
    "sessionMode",
    "modeId",
    "background",
    "notifyOnFinish",
    "internal",
    "settings",
    "labels",
];
const AUTOMATION_FIELDS: &[&str] = &[
    "name",
    "id",
    "cron",
    "timezone",
    "provider",
    "cwd",
    "isolation",
    "maxRuns",
    "expiresIn",
    "clearExpires",
];
const BROWSER_FIELDS: &[&str] = &[
    "browserId",
    "url",
    "ref",
    "sourceRef",
    "targetRef",
    "value",
    "text",
    "key",
    "button",
    "doubleClick",
    "modifiers",
    "filePaths",
    "fullPage",
    "maxEntries",
    "timeoutMs",
    "deltaX",
    "deltaY",
    "width",
    "height",
    "function",
];
const AUTOMATION_OUTPUT: &[&str] = &["id", "status", "nextRunAt", "expiresAt"];

/// A catalogued PSESS tool; its title is `agentStream.paseoTools.<leaf>`.
const fn entry(
    context: Context,
    prompt_field: Option<&'static str>,
    input_order: &'static [&'static str],
    output_fields: Option<&'static [&'static str]>,
) -> PsessEntry {
    PsessEntry {
        context,
        prompt_field,
        input_order,
        output_fields,
    }
}

const fn browser(context: Context) -> PsessEntry {
    entry(context, None, BROWSER_FIELDS, None)
}

fn psess_catalog(leaf: &str) -> Option<PsessEntry> {
    use Context::*;
    Some(match leaf {
        "create_agent" | "create_remote_agent" => entry(
            Field(&["title", "initialPrompt"]),
            Some("initialPrompt"),
            AGENT_FIELDS,
            Some(&["serverId", "agentId", "status", "currentModeId", "cwd"]),
        ),
        "send_agent_prompt" | "send_remote_agent_prompt" => entry(
            Field(&["prompt"]),
            Some("prompt"),
            AGENT_FIELDS,
            Some(&["serverId", "status", "lastMessage", "permission"]),
        ),
        "get_agent_status" | "get_remote_agent_status" => entry(
            TargetAgent,
            Option::None,
            &["serverId", "agentId"],
            Option::None,
        ),
        "get_agent_activity" | "get_remote_agent_activity" => entry(
            TargetAgent,
            Option::None,
            &["serverId", "agentId", "limit"],
            Option::None,
        ),
        "list_agents" | "list_remote_agents" => entry(
            None,
            Option::None,
            &[
                "serverId",
                "cwd",
                "statuses",
                "sinceHours",
                "limit",
                "includeArchived",
            ],
            Option::None,
        ),
        "update_agent" => entry(
            FieldOrTargetAgent("name"),
            Option::None,
            AGENT_FIELDS,
            Option::None,
        ),
        "set_agent_mode" => entry(
            Field(&["modeId"]),
            Option::None,
            &["agentId", "modeId"],
            Option::None,
        ),
        "cancel_agent" => entry(TargetAgent, Option::None, &["agentId"], Option::None),
        "archive_agent" => entry(TargetAgent, Option::None, &["agentId"], Option::None),
        "kill_agent" => entry(TargetAgent, Option::None, &["agentId"], Option::None),
        "list_pending_permissions" => entry(None, Option::None, &[], Option::None),
        "respond_to_permission" => entry(
            TargetAgent,
            Option::None,
            &["agentId", "requestId", "response"],
            Option::None,
        ),
        "create_workspace" => entry(
            Workspace,
            Option::None,
            WORKSPACE_FIELDS,
            Some(&["workspaceId", "projectId"]),
        ),
        "list_hosts" | "list_connected_daemons" => entry(None, Option::None, &[], Option::None),
        "list_remote_models" => entry(
            Field(&["serverId"]),
            Option::None,
            &["serverId", "cwd", "provider", "query", "limit", "cursor"],
            Option::None,
        ),
        "list_workspaces" => entry(None, Option::None, &[], Option::None),
        "rename_workspace" => entry(
            Field(&["title"]),
            Option::None,
            &["title", "workspaceId"],
            Option::None,
        ),
        "archive_workspace" => entry(
            Field(&["workspaceId"]),
            Option::None,
            &["workspaceId"],
            Some(&["workspaceId", "archivedAgentIds", "removedDirectory"]),
        ),
        "list_workspace_scripts" => entry(None, Option::None, &["workspaceId"], Option::None),
        "start_workspace_script" => entry(
            Field(&["scriptName"]),
            Option::None,
            &["workspaceId", "scriptName"],
            Option::None,
        ),
        "stop_workspace_script" => entry(
            Field(&["scriptName"]),
            Option::None,
            &["workspaceId", "scriptName"],
            Option::None,
        ),
        "create_terminal" => entry(
            Field(&["serverId", "name", "command"]),
            Option::None,
            &["serverId", "cwd", "workspaceId", "name", "command"],
            Option::None,
        ),
        "list_terminals" => entry(
            Field(&["serverId"]),
            Option::None,
            &["serverId", "cwd", "all"],
            Option::None,
        ),
        "capture_terminal" => entry(
            Field(&["serverId", "terminalId"]),
            Option::None,
            &["serverId", "terminalId", "query", "start", "end", "lines"],
            Option::None,
        ),
        "send_terminal_keys" => entry(
            Field(&["serverId", "keys"]),
            Option::None,
            &["serverId", "terminalId", "keys", "literal"],
            Option::None,
        ),
        "kill_terminal" => entry(
            Field(&["serverId", "terminalId"]),
            Option::None,
            &["serverId", "terminalId"],
            Option::None,
        ),
        "run_remote_command" => entry(
            Field(&["serverId"]),
            Option::None,
            &["serverId", "cwd", "command", "timeoutSeconds"],
            Option::None,
        ),
        "create_schedule" => entry(
            Field(&["name", "cron"]),
            Some("prompt"),
            AUTOMATION_FIELDS,
            Some(AUTOMATION_OUTPUT),
        ),
        "create_heartbeat" => entry(
            Field(&["name", "cron"]),
            Some("prompt"),
            AUTOMATION_FIELDS,
            Some(AUTOMATION_OUTPUT),
        ),
        "update_schedule" => entry(
            Field(&["name", "id"]),
            Some("prompt"),
            AUTOMATION_FIELDS,
            Option::None,
        ),
        "list_schedules" => entry(None, Option::None, &[], Option::None),
        "inspect_schedule" => entry(Field(&["id"]), Option::None, &["id"], Option::None),
        "schedule_logs" => entry(Field(&["id"]), Option::None, &["id"], Option::None),
        "run_schedule_once" => entry(Field(&["id"]), Option::None, &["id"], Option::None),
        "pause_schedule" => entry(Field(&["id"]), Option::None, &["id"], Option::None),
        "resume_schedule" => entry(Field(&["id"]), Option::None, &["id"], Option::None),
        "delete_schedule" => entry(Field(&["id"]), Option::None, &["id"], Option::None),
        "delete_heartbeat" => entry(Field(&["id"]), Option::None, &["id"], Option::None),
        "list_providers" => entry(None, Option::None, &[], Option::None),
        "list_models" => entry(
            Field(&["provider"]),
            Option::None,
            &["provider"],
            Option::None,
        ),
        "list_profiles" => entry(None, Option::None, &[], Option::None),
        "inspect_provider" => entry(
            Field(&["provider"]),
            Option::None,
            &["provider", "cwd", "settings"],
            Option::None,
        ),
        "browser_list_tabs" => browser(None),
        "browser_new_tab" => browser(Field(&["url"])),
        "browser_close_tab" => browser(Field(&["browserId"])),
        "browser_navigate" => browser(Field(&["url"])),
        "browser_back" => browser(None),
        "browser_forward" => browser(None),
        "browser_reload" => browser(None),
        "browser_snapshot" => browser(None),
        "browser_screenshot" => browser(None),
        "browser_click" => browser(Field(&["ref"])),
        "browser_hover" => browser(Field(&["ref"])),
        "browser_drag" => browser(Field(&["sourceRef"])),
        "browser_fill" => browser(Field(&["ref"])),
        "browser_select" => browser(Field(&["value", "ref"])),
        "browser_type" => browser(Field(&["text"])),
        "browser_keypress" => browser(Field(&["key"])),
        "browser_upload" => browser(Field(&["filePaths"])),
        "browser_wait" => browser(Field(&["text", "url"])),
        "browser_scroll" => browser(None),
        "browser_resize" => browser(Viewport),
        "browser_logs" => browser(None),
        "browser_evaluate" => browser(Field(&["function"])),
        _ => return Option::None,
    })
}

fn is_present(value: &Value) -> bool {
    match value {
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Number(_) => true,
        _ => false,
    }
}

fn apply_context(context: Context, input: &Value, target: Option<&str>) -> Option<String> {
    match context {
        Context::None => None,
        Context::Field(keys) => keys
            .iter()
            .map(|k| get(input, k))
            .find(|v| is_present(v))
            .and_then(format_context),
        Context::TargetAgent => target.and_then(to_summary_text),
        Context::FieldOrTargetAgent(key) => {
            let value = get(input, key);
            if is_present(value) {
                format_context(value)
            } else {
                target.and_then(to_summary_text)
            }
        }
        Context::Workspace => {
            if let Some(title) = ["title", "branchName", "branch"]
                .into_iter()
                .map(|key| get(input, key))
                .find(|v| is_present(v))
            {
                return format_context(title);
            }
            get(input, "path")
                .as_str()?
                .rsplit(['\\', '/'])
                .find(|s| !s.is_empty())
                .and_then(to_summary_text)
        }
        Context::Viewport => match (get(input, "width"), get(input, "height")) {
            (Value::Number(w), Value::Number(h)) => {
                Some(format!("{}×{}", num_text(w), num_text(h)))
            }
            _ => None,
        },
    }
}

fn num_text(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else {
        n.to_string()
    }
}

fn read_tool_input(detail: &Value) -> &Value {
    if get(detail, "type") == "unknown" {
        get(detail, "input")
    } else {
        &Value::Null
    }
}

fn read_string(value: &Value) -> Option<String> {
    non_empty_str(value).map(str::to_owned)
}

fn format_context(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => to_summary_text(s),
        Value::Number(n) => Some(num_text(n)),
        Value::Array(items) if !items.is_empty() => {
            let head = items[0].as_str().and_then(to_summary_text)?;
            Some(if items.len() > 1 {
                format!("{head} +{}", items.len() - 1)
            } else {
                head
            })
        }
        _ => None,
    }
}

fn capitalize(sentence: &str) -> String {
    let mut chars = sentence.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn split_separators(value: &str) -> String {
    value
        .split(['.', '_', '-'])
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn humanize_leaf_name(leaf: &str) -> String {
    capitalize(split_separators(leaf).trim().to_lowercase().as_str())
}

/// The agent a PSESS call acts on, so callers can resolve its title.
pub fn psess_tool_target_agent_id(tool_name: &str, detail: &Value) -> Option<String> {
    psess_tool_leaf_name(tool_name)?;
    read_string(get(read_tool_input(detail), "agentId"))
}

fn psess_tool_display(
    tool_name: &str,
    detail: &Value,
    target_agent_title: Option<&str>,
) -> Option<(String, Option<String>)> {
    let leaf = psess_tool_leaf_name(tool_name)?;
    let Some(entry) = psess_catalog(&leaf) else {
        return Some((humanize_leaf_name(&leaf), None));
    };
    let input = read_tool_input(detail);
    let target = target_agent_title.or_else(|| non_empty_str(get(input, "agentId")));
    let summary = apply_context(entry.context, input, target);
    Some((t(&format!("agentStream.paseoTools.{leaf}")), summary))
}

// ---- psess-tool-presentation/agent-message.ts ----

pub fn build_agent_message_display(message: &Value) -> (String, Option<String>, Value) {
    let sender = get(message, "sender");
    let sender_id = str_of(get(sender, "id"));
    let event = match str_of(get(message, "event")) {
        "finished" => "finished",
        "errored" => "errored",
        "permission-required" => "permissionRequired",
        "closed" => "closed",
        _ => "message",
    };
    let display = t(&format!("agentStream.agentMessage.{event}"));
    let title = str_or(get(sender, "title"), sender_id);
    (
        display,
        to_summary_text(title),
        json!({
            "type": "plain_text",
            "text": format!("{}\n\n{}", ta("agentStream.agentMessage.from", &[("agent", sender_id)]), str_of(get(message, "text"))),
        }),
    )
}

struct AgentWrite<'a> {
    path: &'a str,
    recipient: &'a str,
    content: &'a str,
    reply: Option<&'a str>,
}

fn agent_write<'a>(name: Option<&str>, detail: &'a Value) -> Option<AgentWrite<'a>> {
    let (path, input) = match detail["type"].as_str()? {
        "unknown" if name?.eq_ignore_ascii_case("write") => {
            let input = &detail["input"];
            (input["path"].as_str()?, input)
        }
        // COMPAT(ompAgentWrite): added in v0.13.84, remove after 2027-06-26
        // once hosts no longer project pending/failed sends as file writes.
        "write" => (detail["filePath"].as_str()?, detail),
        _ => return None,
    };
    let (scheme, target) = path.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("agent") {
        return None;
    }
    let output = &detail["output"];
    Some(AgentWrite {
        path,
        recipient: str_or(&output["recipient"], target),
        content: str_of(&input["content"]),
        reply: non_empty_str(&output["text"]),
    })
}

// ---- psess-tool-presentation/detail-sections.ts ----

#[derive(Clone, Debug, PartialEq)]
pub struct PsessDetailSection {
    pub title: String,
    pub text: Option<String>,
    pub fields: Vec<(String, String)>,
}

/// Field names with a catalogued label (`agentStream.toolFields.<name>`).
const LABELLED_FIELDS: &[&str] = &[
    "agentId",
    "archivedAgentIds",
    "baseBranch",
    "branchName",
    "browserId",
    "clearExpires",
    "command",
    "currentModeId",
    "cwd",
    "deltaX",
    "deltaY",
    "doubleClick",
    "exitCode",
    "expiresIn",
    "expiresAt",
    "filePaths",
    "fullPage",
    "initialPrompt",
    "id",
    "lastMessage",
    "maxEntries",
    "maxRuns",
    "modeId",
    "newMode",
    "nextRunAt",
    "notifyOnFinish",
    "internal",
    "prNumber",
    "projectId",
    "removedDirectory",
    "requestId",
    "scriptName",
    "serverId",
    "sessionMode",
    "sinceHours",
    "stderr",
    "stderrTruncated",
    "stdout",
    "stdoutTruncated",
    "sourceRef",
    "targetRef",
    "terminalId",
    "thinkingOptionId",
    "timeoutMs",
    "timeoutSeconds",
    "timedOut",
    "updateCount",
    "workspaceId",
    "worktreeSlug",
];

fn field_label(key: &str) -> Option<String> {
    LABELLED_FIELDS
        .contains(&key)
        .then(|| t(&format!("agentStream.toolFields.{key}")))
}

fn humanize_key(key: &str) -> String {
    if let Some(known) = field_label(key) {
        return known;
    }
    let mut spaced = String::with_capacity(key.len() + 4);
    let chars: Vec<char> = key.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if i > 0
            && c.is_ascii_uppercase()
            && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit())
        {
            spaced.push(' ');
        }
        spaced.push(*c);
    }
    let sentence = spaced
        .split(['.', '_', '-', ' '])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    capitalize(&sentence)
}

fn indent(value: &str, spaces: usize) -> String {
    value.replace('\n', &format!("\n{}", " ".repeat(spaces)))
}

fn format_value(value: &Value) -> String {
    match value {
        Value::Null => t("agentStream.toolValues.none"),
        Value::Bool(b) => t(if *b {
            "agentStream.toolValues.yes"
        } else {
            "agentStream.toolValues.no"
        }),
        Value::String(s) => s.clone(),
        Value::Number(n) => num_text(n),
        Value::Array(items) => {
            if items.is_empty() {
                return t("agentStream.toolValues.none");
            }
            items
                .iter()
                .map(|item| format!("• {}", indent(&format_value(item), 2)))
                .collect::<Vec<_>>()
                .join("\n")
        }
        Value::Object(map) => {
            if map.is_empty() {
                return t("agentStream.toolValues.none");
            }
            map.iter()
                .map(|(k, v)| format!("{}: {}", humanize_key(k), indent(&format_value(v), 2)))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

fn fields_from_value(
    value: &Value,
    order: &[&str],
    omitted: Option<&str>,
    included: Option<&[&str]>,
) -> Vec<(String, String)> {
    if value.is_null() {
        return Vec::new();
    }
    let Some(object) = value.as_object() else {
        let formatted = format_value(value);
        return if formatted.is_empty() {
            Vec::new()
        } else {
            vec![(t("agentStream.toolValues.value"), formatted)]
        };
    };
    let mut keys: Vec<&String> = object
        .keys()
        .filter(|k| {
            Some(k.as_str()) != omitted && included.is_none_or(|inc| inc.contains(&k.as_str()))
        })
        .collect();
    let rank: BTreeMap<&str, usize> = order.iter().enumerate().map(|(i, k)| (*k, i)).collect();
    keys.sort_by(|a, b| {
        let ra = rank.get(a.as_str()).copied().unwrap_or(1 << 30);
        let rb = rank.get(b.as_str()).copied().unwrap_or(1 << 30);
        ra.cmp(&rb).then_with(|| a.cmp(b))
    });
    keys.into_iter()
        .map(|k| (humanize_key(k), format_value(&object[k])))
        .collect()
}

fn unwrap_mcp_result(output: &Value) -> Value {
    let Some(map) = output.as_object() else {
        return output.clone();
    };
    if map.get("structuredContent").is_some_and(|v| !v.is_null()) {
        return map["structuredContent"].clone();
    }
    if let Some(content) = map.get("content").and_then(Value::as_array)
        && content.len() == 1
    {
        let item = &content[0];
        if get(item, "type") == "text" {
            let text = get(item, "text");
            if let Some(text) = text.as_str() {
                return serde_json::from_str(text).unwrap_or_else(|_| json!(text));
            }
            return text.clone();
        }
    }
    output.clone()
}

/// Prompt/Details/Result sections for PSESS MCP tools; None for other tools.
pub fn build_psess_tool_detail_sections(
    tool_name: &str,
    input: &Value,
    output: &Value,
) -> Option<Vec<PsessDetailSection>> {
    let leaf = psess_tool_leaf_name(tool_name)?;
    let spec = psess_catalog(&leaf);
    let mut sections = Vec::new();
    let prompt_field = spec.as_ref().and_then(|s| s.prompt_field);
    if let (Some(field), true) = (prompt_field, input.is_object())
        && let Some(prompt) = non_empty_str(get(input, field))
    {
        sections.push(PsessDetailSection {
            title: t("agentStream.toolSections.prompt"),
            text: Some(prompt.to_owned()),
            fields: Vec::new(),
        });
    }
    let input_fields = fields_from_value(
        input,
        spec.as_ref().map(|s| s.input_order).unwrap_or(&[]),
        prompt_field,
        None,
    );
    if !input_fields.is_empty() {
        sections.push(PsessDetailSection {
            title: t("agentStream.toolSections.details"),
            text: None,
            fields: input_fields,
        });
    }
    let outputs = spec.as_ref().and_then(|s| s.output_fields);
    let output_fields = fields_from_value(
        &unwrap_mcp_result(output),
        outputs.unwrap_or(&[]),
        None,
        outputs,
    );
    if !output_fields.is_empty() {
        sections.push(PsessDetailSection {
            title: t("agentStream.toolSections.result"),
            text: None,
            fields: output_fields,
        });
    }
    Some(sections)
}

// ---- tool-call-display.ts ----

pub fn humanize_tool_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return name.to_owned();
    }
    if trimmed.contains([':', '.', '/']) || trimmed.contains("__") {
        return trimmed.to_owned();
    }
    capitalize(&split_separators(trimmed).to_lowercase())
}

fn additional_edit_paths(metadata: &Value) -> impl Iterator<Item = &str> {
    list(get(metadata, "additionalEditPaths"))
        .iter()
        .filter_map(non_empty_str)
}

fn edit_label(metadata: &Value) -> String {
    if non_empty_str(&metadata["ompSourcePath"]).is_some() {
        return t("toolCallDetails.moveFile");
    }
    match str_of(&metadata["ompFileOp"]) {
        "create" => t("toolCallDetails.createFile"),
        "delete" => t("toolCallDetails.deleteFile"),
        _ => "Edit".into(),
    }
}

fn file_title(card: &Value, cwd: Option<&str>) -> String {
    let (label, paths) = canonical_display(&card["detail"], &card["metadata"], cwd);
    format!("{label} {}", paths.unwrap_or_default())
}

fn changes_omitted(metadata: &Value) -> Option<String> {
    let count = metadata["ompChangesOmitted"].as_u64().filter(|n| *n > 0)?;
    Some(ta(
        "toolCallDetails.changesOmitted",
        &[("count", &count.to_string())],
    ))
}

fn file_summary(metadata: &Value, cwd: Option<&str>) -> Option<String> {
    let changes = list(&metadata["ompFileChanges"]);
    let Some(first) = changes.first() else {
        return changes_omitted(metadata);
    };
    let mut text = file_title(first, cwd);
    if changes.len() > 1 {
        text.push_str(&format!(" +{}", changes.len() - 1));
    }
    Some(text)
}

fn tool_failed(status: &str, metadata: &Value) -> bool {
    status == "failed" || metadata["ompWaitFailed"] == true || metadata["ompPartialFailure"] == true
}

fn canonical_display(
    detail: &Value,
    metadata: &Value,
    cwd: Option<&str>,
) -> (String, Option<String>) {
    let s = |key: &str| Some(str_of(get(detail, key)).to_owned());
    match str_of(get(detail, "type")) {
        "shell" => ("Shell".into(), s("command")),
        "read" => {
            let mut path = strip_cwd_prefix(str_of(get(detail, "filePath")), cwd);
            if let Some(rev) = non_empty_str(get(metadata, "readRevision")) {
                path.push_str(" @ ");
                path.push_str(rev);
            }
            ("Read".into(), Some(path))
        }
        "edit" => {
            let mut paths = strip_cwd_prefix(str_of(get(detail, "filePath")), cwd);
            if let Some(from) = non_empty_str(&metadata["ompSourcePath"]) {
                paths = format!("{} → {paths}", strip_cwd_prefix(from, cwd));
            }
            for path in additional_edit_paths(metadata) {
                paths.push_str(", ");
                paths.push_str(&strip_cwd_prefix(path, cwd));
            }
            (edit_label(metadata), Some(paths))
        }
        "write" => (
            "Write".into(),
            Some(strip_cwd_prefix(str_of(get(detail, "filePath")), cwd)),
        ),
        "search" => ("Search".into(), s("query")),
        "fetch" => ("Fetch".into(), s("url")),
        "worktree_setup" => ("Worktree setup".into(), s("branchName")),
        "sub_agent" => (
            read_string(get(detail, "subAgentType")).unwrap_or_else(|| "Task".into()),
            read_string(get(detail, "description")),
        ),
        "plain_text" => (String::new(), s("label")),
        "plan" => ("Plan".into(), None),
        _ => (String::new(), None),
    }
}

/// A tool row glyph (utils/tool-call-icon-name.ts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolGlyph {
    SquareTerminal,
    Eye,
    Pencil,
    Search,
    Bot,
    Sparkles,
    Brain,
    MicVocal,
    Psess,
    Wrench,
    Plus,
    CircleDot,
    Check,
    CheckSquare,
    /// A folded turn's summary row.
    Summary,
}

fn icon_by_name(name: &str) -> ToolGlyph {
    match name {
        "square_terminal" => ToolGlyph::SquareTerminal,
        "eye" => ToolGlyph::Eye,
        "pencil" => ToolGlyph::Pencil,
        "search" => ToolGlyph::Search,
        "bot" => ToolGlyph::Bot,
        "sparkles" => ToolGlyph::Sparkles,
        "brain" => ToolGlyph::Brain,
        "mic_vocal" => ToolGlyph::MicVocal,
        "psess" => ToolGlyph::Psess,
        _ => ToolGlyph::Wrench,
    }
}

pub fn resolve_tool_call_icon(
    tool_name: &str,
    detail: Option<&Value>,
    agent_message: bool,
) -> ToolGlyph {
    if agent_message {
        return ToolGlyph::Psess;
    }
    if detail.is_some_and(|d| agent_write(Some(tool_name), d).is_some()) {
        return ToolGlyph::Bot;
    }
    let lower = tool_name.trim().to_lowercase();
    if let Some(detail) = detail
        && get(detail, "type") == "plain_text"
        && let Some(icon) = get(detail, "icon").as_str()
    {
        return icon_by_name(icon);
    }
    if lower == "thinking" && detail.is_none_or(|d| get(d, "type") == "unknown") {
        return ToolGlyph::Brain;
    }
    if lower == "speak" {
        return ToolGlyph::MicVocal;
    }
    if is_psess_tool_name(&lower) {
        return ToolGlyph::Psess;
    }
    if lower == "task" {
        return ToolGlyph::Bot;
    }
    let Some(detail) = detail else {
        return ToolGlyph::Wrench;
    };
    match str_of(get(detail, "type")) {
        "shell" | "worktree_setup" => ToolGlyph::SquareTerminal,
        "read" => ToolGlyph::Eye,
        "edit" | "write" => ToolGlyph::Pencil,
        "search" | "fetch" => ToolGlyph::Search,
        "sub_agent" => ToolGlyph::Bot,
        "plan" => ToolGlyph::Brain,
        _ => ToolGlyph::Wrench,
    }
}

// ---- utils/extract-tool-call-file-path.ts ----

const SHELL_FILE_COMMANDS: &[&str] = &[
    "cat",
    "bat",
    "less",
    "more",
    "head",
    "tail",
    "wc",
    "nl",
    "tac",
    "od",
    "xxd",
    "file",
    "stat",
    "column",
    "md5",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "shasum",
];

fn path_from_shell_command(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains(['|', '>', '<', '&', ';', '`', '$', '(', ')']) {
        return None;
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() < 2 || !SHELL_FILE_COMMANDS.contains(&tokens[0]) {
        return None;
    }
    let last = *tokens.last()?;
    if last.starts_with('-') {
        return None;
    }
    if tokens.len() > 2 {
        let previous = tokens[tokens.len() - 2];
        if !previous.starts_with('-') {
            let before = tokens[tokens.len() - 3];
            let short_flag = before.len() == 2
                && before.starts_with('-')
                && before.as_bytes()[1].is_ascii_alphabetic();
            if !short_flag {
                return None;
            }
        }
    }
    Some(last.to_owned())
}

fn extract_tool_call_file_path(detail: &Value, metadata: &Value) -> Option<String> {
    match str_of(get(detail, "type")) {
        "read" if non_empty_str(get(metadata, "readRevision")).is_some() => None,
        "edit"
            if metadata["ompFileOp"] == "delete"
                || additional_edit_paths(metadata).next().is_some() =>
        {
            None
        }
        "shell" if !list(&metadata["ompFileChanges"]).is_empty() => None,
        "read" => read_image_path(detail, metadata)
            .map(str::to_owned)
            .or_else(|| read_string(get(detail, "filePath"))),
        "edit" | "write" => read_string(get(detail, "filePath")),
        "shell" => path_from_shell_command(str_of(get(detail, "command"))),
        _ => None,
    }
}

// ---- tool-call-detail-state.ts ----

fn meaningful_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Number(_) | Value::Bool(_) => true,
        Value::Array(items) => items.iter().any(meaningful_value),
        Value::Object(map) => map.values().any(meaningful_value),
    }
}

fn present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

pub fn has_meaningful_tool_call_detail(detail: &Value) -> bool {
    let d = |k: &str| get(detail, k);
    match str_of(d("type")) {
        "shell" => true,
        "read" | "write" => present(d("filePath")) || present(d("content")),
        "edit" => {
            present(d("filePath"))
                || present(d("unifiedDiff"))
                || present(d("oldString"))
                || present(d("newString"))
        }
        "search" => {
            !str_of(d("query")).trim().is_empty()
                || present(d("content"))
                || !list(d("filePaths")).is_empty()
                || !list(d("webResults")).is_empty()
                || !list(d("annotations")).is_empty()
        }
        "fetch" => present(d("url")) || present(d("result")) || present(d("codeText")),
        "sub_agent" => present(d("subAgentType")) || present(d("description")) || present(d("log")),
        "plain_text" => present(d("label")) || present(d("text")),
        "plan" => !str_of(d("text")).trim().is_empty(),
        "unknown" => meaningful_value(d("input")) || meaningful_value(d("output")),
        _ => false,
    }
}

pub fn is_pending_tool_call_detail(detail: &Value, status: &str, error: &Value) -> bool {
    get(detail, "type") != "worktree_setup"
        && (status == "running" || status == "executing")
        && error.is_null()
        && !has_meaningful_tool_call_detail(detail)
}

/// protocol tool-call-display.ts formatErrorText (failed calls only).
pub fn tool_call_error_text(status: &str, error: &Value) -> Option<String> {
    if status != "failed" || error.is_null() {
        return None;
    }
    if let Some(s) = error.as_str() {
        return Some(s.to_owned());
    }
    if let Some(content) = get(error, "content").as_str() {
        return Some(content.to_owned());
    }
    Some(pretty(error))
}

fn non_empty_error(error: &Value) -> bool {
    !(error.is_null() || error == &Value::Bool(false) || error == "" || error.as_i64() == Some(0))
}

// ---- tool-calls/presentation.ts ----

#[derive(Clone, Debug)]
pub struct ToolCallPresentation<'a> {
    metadata: &'a Value,
    pub tool_name: String,
    pub detail: Cow<'a, Value>,
    pub display_name: String,
    pub summary: Option<String>,
    pub error_text: Option<String>,
    pub icon: ToolGlyph,
    pub status: String,
    pub is_loading_details: bool,
    pub can_open_details: bool,
    pub(super) is_agent_write: bool,
    pub open_file_path: Option<String>,
    /// plan-card.tsx PlanOutcome: pending / approved / rejected / canceled.
    pub plan_outcome: Option<&'static str>,
}

/// OMP's resolved path is literal. Only the call argument can carry selectors.
/// This is a host file read, never a Markdown URL, network share or PDF frame.
fn read_image_path<'a>(detail: &'a Value, metadata: &'a Value) -> Option<&'a str> {
    if detail["type"] != "read" || non_empty_str(&metadata["readRevision"]).is_some() {
        return None;
    }
    let path = if let Some(path) = non_empty_str(&metadata["ompReadMediaPath"]) {
        path
    } else {
        let arg = detail["filePath"].as_str()?.trim();
        let path = arg.split(['?', '#']).next()?;
        path.strip_suffix(":img")
            .or_else(|| path.strip_suffix(":raw"))
            .unwrap_or(path)
    };
    let bytes = path.as_bytes();
    let drive = matches!(bytes, [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic());
    let rest = if drive { &path[2..] } else { path };
    if path.len() > 32_768
        || rest.starts_with(['/', '\\']) && rest[1..].starts_with(['/', '\\'])
        || rest.contains([':', '\0', '\n', '\r'])
        || rest.split(['/', '\\']).any(|part| part == "..")
    {
        return None;
    }
    let (_, ext) = rest.rsplit(['/', '\\']).next()?.rsplit_once('.')?;
    [
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "svg", "svgz",
    ]
    .iter()
    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
    .then_some(path)
}

#[derive(Clone, Copy, Debug)]
pub struct ReadMedia<'a> {
    pub path: Option<&'a str>,
    pub images: &'a [Value],
}

impl<'a> ReadMedia<'a> {
    pub(super) fn from_item(item: &'a Value) -> Option<Self> {
        Self::new(
            &item["detail"],
            &item["metadata"],
            str_or(&item["status"], "completed"),
        )
    }

    fn new(detail: &'a Value, metadata: &'a Value, status: &str) -> Option<Self> {
        if status != "completed" {
            return None;
        }
        let path = read_image_path(detail, metadata);
        let images = list(&metadata["ompReadImages"]);
        (path.is_some() || !images.is_empty()).then_some(Self { path, images })
    }
}

impl ToolCallPresentation<'_> {
    pub(super) fn read_media(&self) -> Option<ReadMedia<'_>> {
        ReadMedia::new(&self.detail, self.metadata, &self.status)
    }
    pub fn is_plan(&self) -> bool {
        get(&self.detail, "type") == "plan"
    }
    pub fn is_loading(&self) -> bool {
        self.status == "running" || self.status == "executing"
    }
    pub fn is_error(&self) -> bool {
        tool_failed(&self.status, self.metadata)
    }

    /// Only expanded rows and detail sheets materialize source and diff text.
    pub fn blocks(&self) -> Vec<DetailBlock<'_>> {
        let mut blocks = detail_blocks(&self.detail, Some(&self.tool_name), None, &t);
        if let Some(media) = self.read_media() {
            blocks.insert(0, DetailBlock::ReadMedia(media));
        }
        if self.detail["type"] == "edit"
            && (self.metadata["ompSourcePath"].is_string()
                || matches!(
                    self.metadata["ompFileOp"].as_str(),
                    Some("create" | "delete")
                )
                || self.metadata["ompDiffOmitted"] == true)
        {
            let (label, paths) = canonical_display(&self.detail, self.metadata, None);
            blocks.insert(
                0,
                DetailBlock::GroupHeader(format!("{label} {}", paths.unwrap_or_default())),
            );
            if self.metadata["ompDiffOmitted"] == true {
                blocks.push(DetailBlock::PlainText(t("toolCallDetails.diffOmitted")));
            }
        }
        for card in list(&self.metadata["ompFileChanges"]) {
            blocks.push(DetailBlock::GroupHeader(file_title(card, None)));
            if card["metadata"]["ompDiffOmitted"] == true {
                blocks.push(DetailBlock::PlainText(t("toolCallDetails.diffOmitted")));
            } else {
                blocks.extend(detail_blocks(
                    &card["detail"],
                    card["name"].as_str(),
                    None,
                    &t,
                ));
            }
        }
        if let Some(omitted) = changes_omitted(self.metadata) {
            blocks.push(DetailBlock::PlainText(omitted));
        }
        if let Some(error) = self.error_text.as_ref().filter(|e| !e.is_empty()) {
            blocks.push(DetailBlock::Error(error.clone()));
        }
        blocks
    }
    /// Why a failed call failed, in a few words: a command's exit status when the provider
    /// reports one, else nothing (the row's colour already says it failed).
    pub fn failure_note(&self) -> Option<String> {
        if self.status == "canceled" {
            return Some(t("toolCallDetails.canceled"));
        }
        if !self.is_error() || get(&self.detail, "type") != "shell" {
            return None;
        }
        let code = get(&self.detail, "exitCode")
            .as_i64()
            .filter(|code| *code != 0)?;
        Some(ta(
            "toolCallDetails.exitCode",
            &[("code", &code.to_string())],
        ))
    }
}

pub fn build_tool_call_presentation<'a>(
    item: &'a Value,
    cwd: Option<&str>,
    target_agent_title: Option<&str>,
) -> ToolCallPresentation<'a> {
    let name = str_of(get(item, "name")).to_owned();
    let status = str_or(get(item, "status"), "completed").to_owned();
    let error = get(item, "error");
    let metadata = get(item, "metadata");
    // Measuring even a collapsed badge must not clone the full command
    // output, file contents or edit payload.
    let raw = get(item, "detail");
    let raw_detail = if raw.is_object() {
        Cow::Borrowed(raw)
    } else {
        Cow::Owned(json!({"type": "unknown", "input": null, "output": null}))
    };
    let agent_message = get(item, "agentMessage");
    let error_text = tool_call_error_text(&status, error);
    let (psess, detail) = if agent_message.is_object() {
        let (display, summary, detail) = build_agent_message_display(agent_message);
        (Some((display, summary)), Cow::Owned(detail))
    } else {
        let display = psess_tool_display(&name, &raw_detail, target_agent_title);
        (display, raw_detail)
    };
    let message = agent_write(Some(&name), &detail);
    let is_agent_write = message.is_some();
    let (display_name, mut summary) = match (message, psess) {
        (Some(message), _) => (
            format!("Write → {}", message.recipient),
            to_summary_text(message.content),
        ),
        (_, Some(p)) => p,
        // Operator input already appears in the command receipt above this
        // card. Keep the native heading and do not repeat the question.
        _ if super::layout::side_answer(item) => (name.clone(), None),
        _ => {
            let (canonical_name, canonical_summary) = canonical_display(&detail, metadata, cwd);
            let lower = name.trim().to_lowercase();
            let unknown = get(&detail, "type") == "unknown";
            let (override_name, override_summary): (Option<&str>, Option<String>) =
                if unknown && lower == "task" {
                    (Some("Task"), read_string(get(metadata, "subAgentActivity")))
                } else if unknown && lower == "thinking" {
                    (Some("Thinking"), None)
                } else if unknown && lower == "eval" {
                    (
                        Some("Eval"),
                        get(get(&detail, "input"), "title")
                            .as_str()
                            .and_then(to_summary_text),
                    )
                } else if lower == "terminal" {
                    let label = if get(&detail, "type") == "plain_text" {
                        read_string(get(&detail, "label"))
                    } else {
                        None
                    };
                    (Some("Terminal"), label)
                } else {
                    (None, None)
                };
            let display = override_name
                .map(|label| {
                    if label == "Thinking" {
                        super::i18n::t("agentStream.thinking")
                    } else {
                        label.to_owned()
                    }
                })
                .unwrap_or_else(|| {
                    if canonical_name.is_empty() {
                        humanize_tool_name(&name)
                    } else {
                        canonical_name
                    }
                });
            let summary = if override_name.is_some() {
                override_summary
            } else {
                canonical_summary
            };
            (display, summary)
        }
    };
    if summary.as_deref() == Some("") {
        summary = None;
    }
    if !is_agent_write && matches!(status.as_str(), "running" | "executing") {
        if let Some(progress) = get(metadata, "progressMessage")
            .as_str()
            .and_then(to_summary_text)
        {
            summary = Some(progress);
        } else if get(&detail, "type") == "shell"
            && let Some(output) = get(&detail, "output").as_str()
            && let Some(line) = shell_progress(output)
        {
            summary = Some(line);
        }
    }
    let changes = file_summary(metadata, cwd);
    let loading_details = changes.is_none() && is_pending_tool_call_detail(&detail, &status, error);
    let has_details = super::tool_detail::deferred(item)
        || changes.is_some()
        || non_empty_error(error)
        || has_meaningful_tool_call_detail(&detail)
        || !list(&metadata["ompReadImages"]).is_empty();
    if let Some(changes) = changes {
        summary = Some(match summary {
            Some(title) => format!("{changes} · {title}"),
            None => changes,
        });
    }
    let plan_outcome = if get(raw, "type") != "plan" {
        None
    } else if status == "canceled" {
        Some("canceled")
    } else if get(metadata, "approved") == &Value::Bool(false) {
        Some("rejected")
    } else if get(metadata, "approved") == &Value::Bool(true) {
        Some("approved")
    } else if status == "running" || status == "executing" {
        Some("pending")
    } else {
        None
    };
    ToolCallPresentation {
        metadata,
        icon: resolve_tool_call_icon(&name, Some(&detail), agent_message.is_object()),
        is_agent_write,
        open_file_path: if is_agent_write {
            None
        } else {
            extract_tool_call_file_path(&detail, metadata)
        },
        tool_name: name,
        detail,
        display_name,
        summary,
        error_text,
        status,
        is_loading_details: loading_details,
        can_open_details: has_details || loading_details,
        plan_outcome,
    }
}

// ---- tool-calls/detail-level/overview/model.ts ----

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OverviewSummary {
    pub wait_count: usize,
    pub failed: bool,
    pub canceled: bool,
    pub edited_file_count: usize,
    pub command_count: usize,
    pub read_file_count: usize,
    pub search_count: usize,
    pub other_tool_count: usize,
    pub psess_call_count: usize,
}

fn is_search_tool_name(normalized: &str) -> bool {
    for suffix in ["web_search", "llm_context"] {
        if let Some(prefix) = normalized.strip_suffix(suffix)
            && (prefix.is_empty() || prefix.ends_with(['_', '.', ':', '/']))
        {
            return true;
        }
    }
    false
}

pub fn build_overview_summary<'a>(
    calls: impl IntoIterator<Item = &'a std::rc::Rc<Value>>,
) -> (OverviewSummary, bool) {
    let mut edited = std::collections::HashSet::new();
    let mut read = std::collections::HashSet::new();
    let mut summary = OverviewSummary::default();
    let mut loading = false;
    for call in calls {
        let item = get(call, "item");
        let name = str_of(get(item, "name"));
        let normalized = name.trim().to_lowercase();
        let detail = get(item, "detail");
        let status = str_of(get(item, "status"));
        loading = loading || status == "running" || status == "executing";
        let kind = str_of(get(detail, "type"));
        summary.failed |= tool_failed(status, &item["metadata"]);
        summary.canceled |= status == "canceled";
        for card in list(&item["metadata"]["ompFileChanges"]) {
            if let Some(from) = non_empty_str(&card["metadata"]["ompSourcePath"]) {
                edited.remove(from);
            }
            if let Some(path) = non_empty_str(&card["detail"]["filePath"]) {
                edited.insert(path);
            }
            edited.extend(additional_edit_paths(&card["metadata"]));
        }
        if name == "wait" && kind == "plain_text" {
            summary.wait_count += 1;
        } else if summary.wait_count > 0 && item["metadata"]["customType"] == "async-notify" {
            continue;
        } else if is_psess_tool_name(name) || normalized.starts_with("psess_") {
            summary.psess_call_count += 1;
        } else if kind == "edit" || (kind == "write" && agent_write(None, detail).is_none()) {
            if let Some(from) = non_empty_str(&item["metadata"]["ompSourcePath"]) {
                edited.remove(from);
            }
            edited.insert(str_of(get(detail, "filePath")));
            if kind == "edit" {
                edited.extend(additional_edit_paths(get(item, "metadata")));
            }
        } else if kind == "shell" {
            summary.command_count += 1;
        } else if kind == "read" {
            read.insert(str_of(get(detail, "filePath")));
        } else if kind == "search" || is_search_tool_name(&normalized) {
            summary.search_count += 1;
        } else {
            summary.other_tool_count += 1;
        }
    }
    summary.edited_file_count = edited.len();
    summary.read_file_count = read.len();
    (summary, loading)
}

// ---- tool_call_details.dart (data) ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Context,
    Header,
    Add,
    Remove,
}

fn split_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_owned).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// tool-call-parsers.ts parseUnifiedDiff.
pub fn parse_unified_diff(text: &str) -> Vec<(DiffKind, String)> {
    let mut out = Vec::new();
    for line in split_lines(text) {
        if line.is_empty() {
            out.push((DiffKind::Context, line));
        } else if line.starts_with("@@") {
            out.push((DiffKind::Header, line));
        } else if line.starts_with('+') {
            if !line.starts_with("+++") {
                out.push((DiffKind::Add, line));
            }
        } else if line.starts_with('-') {
            if !line.starts_with("---") {
                out.push((DiffKind::Remove, line));
            }
        } else if line.starts_with("diff --git") || line.starts_with("index ") {
            continue;
        } else if line.starts_with("\\ No newline") {
            out.push((DiffKind::Header, line));
        } else {
            out.push((DiffKind::Context, line));
        }
    }
    out
}

/// tool-call-parsers.ts buildLineDiff (LCS line diff).
pub fn build_line_diff(original: &str, updated: &str) -> Vec<(DiffKind, String)> {
    let a = split_lines(original);
    let b = split_lines(updated);
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    let (m, n) = (a.len(), b.len());
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if a[i] == b[j] {
            out.push((DiffKind::Context, format!(" {}", a[i])));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push((DiffKind::Remove, format!("-{}", a[i])));
            i += 1;
        } else {
            out.push((DiffKind::Add, format!("+{}", b[j])));
            j += 1;
        }
    }
    while i < m {
        out.push((DiffKind::Remove, format!("-{}", a[i])));
        i += 1;
    }
    while j < n {
        out.push((DiffKind::Add, format!("+{}", b[j])));
        j += 1;
    }
    out
}

/// Eval publishes images separately during execution and in `content` on
/// completion. The final sequence is authoritative, including repeated images.
#[derive(Clone, Copy)]
pub(super) struct EvalOutput<'a> {
    content: &'a [Value],
    live: &'a [Value],
}

impl<'a> EvalOutput<'a> {
    pub fn from_detail(name: &str, detail: &'a Value) -> Option<Self> {
        if !name.trim().eq_ignore_ascii_case("eval") || detail["type"] != "unknown" {
            return None;
        }
        let output = &detail["output"];
        let content = list(&output["content"]);
        let mut live = list(&output["details"]["images"]);
        if !live.is_empty() && content.iter().any(|part| part["type"] == "image") {
            live = &[];
        }
        (!content.is_empty() || !live.is_empty()).then_some(Self { content, live })
    }

    pub fn images(self) -> impl Iterator<Item = &'a Value> + Clone {
        self.content
            .iter()
            .filter(|part| part["type"] == "image")
            .chain(self.live)
    }

    // JS print sends one stdout block with a marker at each print site,
    // followed by the images. Only substitute an exact, ordered match.
    fn printed_images(self, blocks: &mut Vec<DetailBlock<'a>>) -> bool {
        let [stdout, images @ ..] = self.content else {
            return false;
        };
        if images.is_empty()
            || stdout["type"] != "text"
            || images.iter().any(|p| p["type"] != "image")
        {
            return false;
        }
        let text = str_of(&stdout["text"]);
        let mut offset = 0;
        let markers = text.split_inclusive('\n').filter_map(move |line| {
            let start = offset;
            offset += line.len();
            let mime = line
                .trim_end_matches(['\r', '\n'])
                .strip_prefix("<image ")?
                .strip_suffix('>')?;
            Some((start, offset, mime))
        });
        if !markers
            .clone()
            .map(|(_, _, mime)| Some(mime))
            .eq(images.iter().map(|p| p["mimeType"].as_str()))
        {
            return false;
        }
        let mut pos = 0;
        for ((start, end, _), image) in markers.zip(images) {
            let before = text[pos..start].trim_end_matches(['\r', '\n']);
            if !before.is_empty() {
                blocks.push(DetailBlock::Code(before.to_owned()));
            }
            blocks.push(DetailBlock::Image(image));
            pos = end;
        }
        if pos < text.len() {
            blocks.push(DetailBlock::Code(text[pos..].to_owned()));
        }
        true
    }

    fn append_content(self, detail: &Value, blocks: &mut Vec<DetailBlock<'a>>) {
        if (detail["input"]["language"] == "js" || detail["output"]["details"]["language"] == "js")
            && self.printed_images(blocks)
        {
            return;
        }
        for part in self.content {
            match str_of(&part["type"]) {
                "image" => blocks.push(DetailBlock::Image(part)),
                "text" if part["text"].is_string() => {
                    let text = str_of(&part["text"]);
                    if !text.is_empty() {
                        blocks.push(DetailBlock::Code(text.to_owned()));
                    }
                }
                _ => blocks.push(DetailBlock::JsonBox(serialize(part))),
            }
        }
        blocks.extend(self.live.iter().map(DetailBlock::Image));
    }

    fn append(self, detail: &Value, blocks: &mut Vec<DetailBlock<'a>>) {
        self.append_content(detail, blocks);
        // Keep execution facts and unfamiliar provider fields, but never
        // format a second copy of the image payload for display or clipboard.
        let output = &detail["output"];
        let mut rest: BTreeMap<_, _> = map(output)
            .iter()
            .filter(|(key, _)| *key != "content")
            .map(|(key, value)| (key.as_str(), value))
            .collect();
        let facts;
        if let Some(details) = output["details"].as_object()
            && (details.contains_key("images") || details.contains_key("cells"))
        {
            let mut filtered = JsonMap::new();
            for (key, value) in details {
                let value = match (key.as_str(), value) {
                    ("images", _) => continue,
                    ("cells", Value::Array(cells)) => Value::Array(
                        cells
                            .iter()
                            .map(|cell| self.cell_facts(cell, &detail["input"]))
                            .collect(),
                    ),
                    _ => value.clone(),
                };
                filtered.insert(key.clone(), value);
            }
            if filtered.is_empty() {
                rest.remove("details");
            } else {
                facts = Value::Object(filtered);
                rest.insert("details", &facts);
            }
        }
        if !rest.is_empty() {
            blocks.push(DetailBlock::JsonBox(
                serde_json::to_string_pretty(&rest).unwrap_or_default(),
            ));
        }
    }

    // Don't repeat the request and stdout in the cell diagnostics. A truncated
    // result can still have distinct cell output that the reader needs.
    fn cell_facts(self, cell: &Value, input: &Value) -> Value {
        let Some(fields) = cell.as_object() else {
            return cell.clone();
        };
        let mut facts = JsonMap::new();
        for (key, value) in fields {
            match key.as_str() {
                "code" if value == &input["code"] => continue,
                "output"
                    if self
                        .content
                        .iter()
                        .any(|p| p["type"] == "text" && &p["text"] == value) =>
                {
                    continue;
                }
                _ => {
                    facts.insert(key.clone(), value.clone());
                }
            }
        }
        Value::Object(facts)
    }
}

/// JSON entries are immutable while shared. The weak owner keeps an old
/// allocation's identity distinct from replacements, without retaining a row.
/// A part's address is only meaningful within that owner's lifetime.
struct EvalEntry {
    owner: Weak<Value>,
    id: u64,
    last_used: u64,
    shared: WeakImageUri,
    retained: Option<ImageUri>,
}

#[derive(Debug, PartialEq)]
pub(super) enum EvalImageError {
    Unavailable,
    TooLarge,
}

#[derive(Default)]
struct EvalImages {
    entries: HashMap<*const Value, EvalEntry>,
    bytes: usize,
    clock: u64,
}

impl EvalImages {
    fn get(&mut self, entry: &Rc<Value>, part: &Value) -> Result<ImageUri, EvalImageError> {
        const MAX_BYTES: usize = 64 << 20;
        const MAX_ENTRIES: usize = 500;
        self.clock += 1;
        let key = std::ptr::from_ref(part);
        let mut id = self.clock;
        if let Some(slot) = self.entries.get_mut(&key)
            && slot.owner.as_ptr() == Rc::as_ptr(entry)
        {
            slot.last_used = self.clock;
            if let Some(uri) = slot.shared.upgrade() {
                return Ok(uri);
            }
            id = slot.id;
        }
        let uri = ImageUri::eval(eval_image_source(part)?.into_owned(), id);
        self.entries.retain(|&ptr, slot| {
            if ptr == key || slot.owner.strong_count() == 0 {
                self.bytes -= slot.retained.as_ref().map_or(0, |uri| uri.len());
                return false;
            }
            true
        });
        if self.entries.len() >= MAX_ENTRIES {
            let oldest = self.entries.iter().min_by_key(|(_, slot)| slot.last_used);
            if let Some((&oldest, _)) = oldest
                && let Some(uri) = self.entries.remove(&oldest).unwrap().retained
            {
                self.bytes -= uri.len();
            }
        }
        // Evict the extra strong reference, not the identity: a running
        // worker, a visible hit or a lightbox may still hold these bytes.
        while self.bytes + uri.len() > MAX_BYTES {
            let oldest = self
                .entries
                .values_mut()
                .filter(|slot| slot.retained.is_some())
                .min_by_key(|slot| slot.last_used)
                .unwrap();
            self.bytes -= oldest.retained.take().unwrap().len();
        }
        self.bytes += uri.len();
        self.entries.insert(
            key,
            EvalEntry {
                owner: Rc::downgrade(entry),
                id,
                last_used: self.clock,
                shared: uri.downgrade(),
                retained: Some(uri.clone()),
            },
        );
        Ok(uri)
    }
}

pub(super) fn eval_image(entry: &Rc<Value>, part: &Value) -> Result<ImageUri, EvalImageError> {
    thread_local! {
        static IMAGES: std::cell::RefCell<EvalImages> = std::cell::RefCell::default();
    }
    IMAGES.with(|images| images.borrow_mut().get(entry, part))
}

/// Prefer the bytes Eval returned, never a provider's optional remote URL.
/// Older timeline entries may still carry the inline base64 instead of a file.
fn eval_image_source(part: &Value) -> Result<Cow<'_, str>, EvalImageError> {
    use crate::features::files::images::MAX_URI_BYTES;
    let is_inline = |uri: &str| {
        uri.get(.."data:image/".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/"))
    };
    if let Some(data) = non_empty_str(&part["data"]) {
        if data.starts_with("blob:") {
            return Err(EvalImageError::Unavailable);
        }
        if data.len() > MAX_URI_BYTES {
            return Err(EvalImageError::TooLarge);
        }
        if is_inline(data) {
            return Ok(Cow::Borrowed(data));
        }
        let mime = part["mimeType"].as_str().unwrap_or("image/png");
        if mime.len() + data.len() + "data:;base64,".len() > MAX_URI_BYTES {
            return Err(EvalImageError::TooLarge);
        }
        if !mime.starts_with("image/") || mime.contains([';', ',']) {
            return Err(EvalImageError::Unavailable);
        }
        return Ok(Cow::Owned(format!("data:{mime};base64,{data}")));
    }
    let url = non_empty_str(&part["url"])
        .filter(|url| url.starts_with("file:///") || is_inline(url))
        .ok_or(EvalImageError::Unavailable)?;
    if url.len() > MAX_URI_BYTES {
        return Err(EvalImageError::TooLarge);
    }
    Ok(Cow::Borrowed(url))
}

/// One section of ToolCallDetailsContent, rendered by `details::draw_details`.
#[derive(Clone, Debug)]
pub enum DetailBlock<'a> {
    /// Full-bleed surface1 mono block (shell: `$ ` muted prefix).
    Shell {
        command: String,
        output: String,
    },
    SubAgentLog {
        session: Option<String>,
        actions: Vec<(String, Option<String>)>,
        log: String,
        fallback: String,
    },
    Diff(Vec<(DiffKind, String)>),
    /// Read/write content: highlighted by path, gutter when start line known.
    Source {
        content: String,
        path: String,
        start_line: Option<i64>,
    },
    /// Bordered surface2 scroll area with plain code text.
    Code(String),
    /// Bare code text (search file paths, web results, annotations).
    BareCode(String),
    PlainText(String),
    GroupHeader(String),
    JsonBox(String),
    Image(&'a Value),
    ReadMedia(ReadMedia<'a>),
    Psess(PsessDetailSection),
    Error(String),
}

fn serialize(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => pretty(other),
    }
}

fn trim_end_newlines(s: &str) -> &str {
    s.trim_end_matches('\n')
}

fn trim_start_newlines(s: &str) -> &str {
    s.trim_start_matches('\n')
}

fn tool_name_label(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return name.to_owned();
    }
    trimmed
        .split(['.', '_', '-', ' '])
        .filter(|s| !s.is_empty())
        .map(capitalize)
        .collect::<Vec<_>>()
        .join(" ")
}

/// `ToolCallDetailsContent._sections` (+ the trailing error section).
/// `i18n` maps catalog keys (toolCallDetails.input/output/subAgentActivity).
pub fn detail_blocks<'a>(
    detail: &'a Value,
    tool_name: Option<&str>,
    error_text: Option<&str>,
    i18n: &dyn Fn(&str) -> String,
) -> Vec<DetailBlock<'a>> {
    let mut blocks = if let Some(message) = agent_write(tool_name, detail) {
        let mut blocks = vec![DetailBlock::GroupHeader(message.path.to_owned())];
        if !message.content.is_empty() {
            blocks.push(DetailBlock::PlainText(message.content.to_owned()));
        }
        if let Some(reply) = message.reply {
            blocks.push(DetailBlock::GroupHeader(i18n("toolCallDetails.output")));
            blocks.push(DetailBlock::PlainText(reply.to_owned()));
        }
        blocks
    } else {
        tool_detail_body(detail, tool_name, i18n)
    };
    if let Some(error) = error_text.filter(|e| !e.is_empty()) {
        blocks.push(DetailBlock::Error(error.to_owned()));
    }
    blocks
}

fn tool_detail_body<'a>(
    detail: &'a Value,
    tool_name: Option<&str>,
    i18n: &dyn Fn(&str) -> String,
) -> Vec<DetailBlock<'a>> {
    let d = |k: &str| get(detail, k);
    let mut blocks = Vec::new();
    match str_of(d("type")) {
        "shell" => blocks.push(DetailBlock::Shell {
            command: trim_end_newlines(str_of(d("command"))).to_owned(),
            output: trim_start_newlines(str_of(d("output"))).to_owned(),
        }),
        "sub_agent" => {
            let mut actions = Vec::new();
            let mut remaining = Vec::new();
            for line in trim_start_newlines(str_of(d("log"))).split('\n') {
                let normalized = line.trim();
                if normalized.is_empty() {
                    continue;
                }
                let parsed = normalized.strip_prefix('[').and_then(|rest| {
                    let close = rest.find(']')?;
                    let tool = rest[..close].trim();
                    let after = &rest[close + 1..];
                    if !after.is_empty() && !after.starts_with(char::is_whitespace) {
                        return None;
                    }
                    (!tool.is_empty()).then(|| (tool.to_owned(), after.trim().to_owned()))
                });
                match parsed {
                    Some((tool, summary)) => actions.push((
                        tool_name_label(&tool),
                        (!summary.is_empty()).then_some(summary),
                    )),
                    None => remaining.push(line.to_owned()),
                }
            }
            let log = trim_start_newlines(&remaining.join("\n")).to_owned();
            let ty = str_of(d("subAgentType"));
            let description = str_of(d("description"));
            let fallback = match (ty.is_empty(), description.is_empty()) {
                (false, false) => format!("{ty}: {description}"),
                (false, true) => ty.to_owned(),
                (true, false) => description.to_owned(),
                (true, true) => i18n("toolCallDetails.subAgentActivity"),
            };
            let session = non_empty_str(d("childSessionId")).map(str::to_owned);
            blocks.push(DetailBlock::SubAgentLog {
                session,
                actions,
                log,
                fallback,
            });
        }
        "edit" => {
            let lines = if !d("unifiedDiff").is_null() {
                parse_unified_diff(str_of(d("unifiedDiff")))
            } else {
                build_line_diff(str_of(d("oldString")), str_of(d("newString")))
            };
            if !lines.is_empty() {
                blocks.push(DetailBlock::Diff(lines));
            }
        }
        "write" => {
            if present(d("content")) {
                blocks.push(DetailBlock::Source {
                    content: str_of(d("content")).to_owned(),
                    path: str_of(d("filePath")).to_owned(),
                    start_line: None,
                });
            }
        }
        "read" => {
            if present(d("content")) {
                let start = d("offset").as_f64().map(|v| v as i64).unwrap_or(1);
                blocks.push(DetailBlock::Source {
                    content: str_of(d("content")).to_owned(),
                    path: str_of(d("filePath")).to_owned(),
                    start_line: Some(start),
                });
            }
        }
        "search" => {
            if present(d("content")) {
                blocks.push(DetailBlock::Code(str_of(d("content")).to_owned()));
            }
            if !list(d("filePaths")).is_empty() {
                blocks.push(DetailBlock::BareCode(
                    list(d("filePaths"))
                        .iter()
                        .map(|v| str_of(v).to_owned())
                        .collect::<Vec<_>>()
                        .join("\n"),
                ));
            }
            if !list(d("webResults")).is_empty() {
                blocks.push(DetailBlock::BareCode(
                    list(d("webResults"))
                        .iter()
                        .map(|r| format!("{}\n{}", str_of(get(r, "title")), str_of(get(r, "url"))))
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                ));
            }
            if !list(d("annotations")).is_empty() {
                blocks.push(DetailBlock::BareCode(
                    list(d("annotations"))
                        .iter()
                        .map(|v| str_of(v).to_owned())
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                ));
            }
        }
        "fetch" => {
            let url = str_of(d("url"));
            let result = str_of(d("result"));
            blocks.push(DetailBlock::Code(if result.is_empty() {
                url.to_owned()
            } else {
                format!("{url}\n\n{result}")
            }));
        }
        "plain_text" => {
            let text = str_of(d("text"));
            // Some tools publish their command or wait target only as a label.
            let content = if text.trim().is_empty() {
                str_of(d("label"))
            } else {
                text
            };
            if !content.trim().is_empty() {
                blocks.push(DetailBlock::PlainText(content.to_owned()));
            }
        }
        "unknown" => {
            let input = d("input");
            let output = d("output");
            if let Some(sections) =
                tool_name.and_then(|name| build_psess_tool_detail_sections(name, input, output))
            {
                blocks.extend(sections.into_iter().map(DetailBlock::Psess));
            } else if input.is_string() && output.is_null() {
                blocks.push(DetailBlock::PlainText(str_of(input).to_owned()));
            } else {
                if meaningful_value(input) {
                    blocks.push(DetailBlock::GroupHeader(i18n("toolCallDetails.input")));
                    blocks.push(DetailBlock::JsonBox(serialize(input)));
                }
                if meaningful_value(output) {
                    blocks.push(DetailBlock::GroupHeader(i18n("toolCallDetails.output")));
                    if let Some(eval) =
                        tool_name.and_then(|name| EvalOutput::from_detail(name, detail))
                    {
                        eval.append(detail, &mut blocks);
                    } else {
                        blocks.push(DetailBlock::JsonBox(serialize(output)));
                    }
                }
            }
        }
        _ => {}
    }
    blocks
}

/// Full-bleed detail types sit 8 apart, the rest 16.
pub fn detail_is_full_bleed(detail: &Value) -> bool {
    matches!(str_of(get(detail, "type")), "edit" | "shell" | "write")
        && agent_write(None, detail).is_none()
}

/// The detail blocks as the text they show, for the sheet's copy action.
pub fn detail_copy_text(blocks: &[DetailBlock<'_>]) -> Option<String> {
    let mut parts = Vec::new();
    for block in blocks {
        let text = match block {
            DetailBlock::Shell { command, output } if output.is_empty() => format!("$ {command}"),
            DetailBlock::Shell { command, output } => format!("$ {command}\n\n{output}"),
            DetailBlock::SubAgentLog {
                session,
                actions,
                log,
                fallback,
            } => {
                let mut lines = Vec::new();
                if let Some(session) = session {
                    lines.push(format!("session {session}"));
                }
                for (tool, summary) in actions {
                    lines.push(match summary {
                        Some(summary) => format!("{tool}  {summary}"),
                        None => tool.clone(),
                    });
                }
                if !log.is_empty() {
                    lines.push(log.clone());
                } else if actions.is_empty() {
                    lines.push(fallback.clone());
                }
                lines.join("\n")
            }
            DetailBlock::Diff(lines) => lines
                .iter()
                .map(|(_, line)| line.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            DetailBlock::Source { content, .. } => content.clone(),
            DetailBlock::Image(_) | DetailBlock::ReadMedia(_) => {
                format!("[{}]", t("toolCallDetails.image"))
            }
            DetailBlock::Code(text)
            | DetailBlock::BareCode(text)
            | DetailBlock::PlainText(text)
            | DetailBlock::GroupHeader(text)
            | DetailBlock::JsonBox(text)
            | DetailBlock::Error(text) => text.clone(),
            DetailBlock::Psess(section) => {
                let mut lines = vec![section.title.clone()];
                lines.extend(section.text.clone());
                lines.extend(
                    section
                        .fields
                        .iter()
                        .map(|(label, value)| format!("{label}: {value}")),
                );
                lines.join("\n")
            }
        };
        if !text.trim().is_empty() {
            parts.push(text);
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

#[cfg(test)]
mod eval_tests {
    use super::*;

    #[test]
    fn long_tool_summaries_cut_on_unicode_boundaries_before_collapsing_whitespace() {
        let title = "한".repeat(120);
        assert_eq!(to_summary_text(&title), Some(title.clone()));
        assert_eq!(
            to_summary_text(&format!("{title}x")),
            Some(format!("{}…", "한".repeat(119)))
        );
        let padded = format!(" \t답\n변{}hidden", " ".repeat(480));
        assert_eq!(to_summary_text(&padded).as_deref(), Some("답 변…"));
        assert_eq!(to_summary_text(&format!("{}hidden", " ".repeat(480))), None);
    }

    #[test]
    fn omp_changes_keep_the_command_move_diff_content_omissions_and_failure_together() {
        let changes = json!([
            {"name":"edit","detail":{"type":"edit","filePath":"/w/b","unifiedDiff":""},
                "metadata":{"ompSourcePath":"/w/a"}},
            {"name":"edit","detail":{"type":"edit","filePath":"/w/b","unifiedDiff":"-old\n+new"}},
            {"name":"write","detail":{"type":"write","filePath":"/w/c","content":"copied text"}},
            {"name":"edit","detail":{"type":"edit","filePath":"/w/d","unifiedDiff":""},
                "metadata":{"ompFileOp":"delete","ompDiffOmitted":true}}
        ]);
        for (name, detail, title) in [
            (
                "bash",
                json!({"type":"shell","command":"run script","output":"script output"}),
                "run script",
            ),
            (
                "eval",
                json!({"type":"unknown","input":{"title":"run cell"},"output":{"text":"script output"}}),
                "run cell",
            ),
        ] {
            let item = json!({"name":name,"status":"failed","error":"script failed","detail":detail,
                "metadata":{"ompFileChanges":changes,"ompChangesOmitted":4}});
            let view = build_tool_call_presentation(&item, Some("/w"), None);
            let summary = view.summary.as_deref().unwrap();
            assert!(summary.contains("a → b") && summary.contains(title));
            let blocks = view.blocks();
            let copy = detail_copy_text(&blocks).unwrap();
            for fragment in [
                title,
                "script output",
                "/w/a → /w/b",
                "-old\n+new",
                "/w/c",
                "copied text",
                "/w/d",
                "4",
                "script failed",
            ] {
                assert!(copy.contains(fragment), "{fragment}: {copy}");
            }
            assert!(matches!(blocks.last(), Some(DetailBlock::Error(_))));
            let more = json!({"name":"write","status":"running","detail":{"type":"write","filePath":"/w/c"}});
            let calls = [item, more].map(|item| std::rc::Rc::new(json!({"item":item})));
            let (summary, loading) = build_overview_summary(&calls);
            assert!(summary.failed && loading);
            assert_eq!(summary.edited_file_count, 3);
        }
    }

    #[test]
    fn omp_only_a_move_destination_can_be_opened() {
        let item = json!({"name":"edit","status":"completed","detail":{"type":"edit","filePath":"/work/to"},
            "metadata":{"ompSourcePath":"/work/from"}});
        let view = build_tool_call_presentation(&item, Some("/work"), None);
        assert_eq!(view.open_file_path.as_deref(), Some("/work/to"));
        assert_eq!(view.summary.as_deref(), Some("from → to"));
        assert!(
            detail_copy_text(&view.blocks())
                .unwrap()
                .contains("/work/from → /work/to")
        );
        let deleted = json!({"name":"edit","status":"completed","detail":{"type":"edit","filePath":"removed"},
            "metadata":{"ompFileOp":"delete"}});
        assert!(
            build_tool_call_presentation(&deleted, None, None)
                .open_file_path
                .is_none()
        );
    }

    #[test]
    fn eval_image_hits_share_the_legacy_uri_until_the_entry_changes() {
        let mut images = EvalImages::default();
        let mut entry = Rc::new(json!({"content":[{"data":"AQIDBA=="}, {"data":"BAUGBw=="}]}));
        let first = images.get(&entry, &entry["content"][0]).unwrap();
        let hit = images.get(&entry, &entry["content"][0]).unwrap();
        assert_eq!(first.as_ptr(), hit.as_ptr());
        assert_eq!(first.inline_key(), hit.inline_key());
        let second = images.get(&entry, &entry["content"][1]).unwrap();
        assert_ne!(first.inline_key(), second.inline_key());
        Rc::make_mut(&mut entry)["content"][0]["data"] = json!("BwgJCg==");
        let replaced = images.get(&entry, &entry["content"][0]).unwrap();
        assert_ne!(first.inline_key(), replaced.inline_key());
        assert_eq!(images.bytes, replaced.len());
        assert_eq!(&*first, "data:image/png;base64,AQIDBA==");
        let prefixed = json!({"data":"DATA:IMAGE/PNG;BASE64,AQIDBA=="});
        assert_eq!(
            eval_image_source(&prefixed).as_deref(),
            Ok("DATA:IMAGE/PNG;BASE64,AQIDBA==")
        );
    }

    #[test]
    fn eval_images_follow_output_order_and_never_copy_payloads() {
        let file = json!({"type":"image","url":"file:///tmp/preview%20one.png"});
        let inline = json!({"type":"image","mimeType":"image/png","data":"AQIDBA==",
            "url":"https://example.invalid/original"});
        let item = json!({"name":"eval","status":"failed","error":"exit 1",
            "detail":{"type":"unknown","output":{
                "content":[{"type":"text","text":"before"}, file, {"type":"text","text":"between"},
                    inline, file, {"type":"text","text":"after"}],
                "details":{"images":[inline],"exitCode":1}}}});
        let view = build_tool_call_presentation(&item, None, None);
        let blocks = view.blocks();
        let [
            DetailBlock::GroupHeader(_),
            DetailBlock::Code(before),
            DetailBlock::Image(first),
            DetailBlock::Code(between),
            DetailBlock::Image(second),
            DetailBlock::Image(third),
            DetailBlock::Code(after),
            DetailBlock::JsonBox(facts),
            DetailBlock::Error(error),
        ] = &blocks[..]
        else {
            panic!("expected text interleaved with three images")
        };
        assert_eq!(
            [before, between, after].map(String::as_str),
            ["before", "between", "after"]
        );
        assert_eq!(
            eval_image_source(first).as_deref(),
            Ok("file:///tmp/preview%20one.png")
        );
        assert_eq!(
            eval_image_source(second).as_deref(),
            Ok("data:image/png;base64,AQIDBA==")
        );
        assert_eq!(third, first);
        assert_eq!(error, "exit 1");
        assert_eq!(
            serde_json::from_str::<Value>(facts).unwrap(),
            json!({"details":{"exitCode":1}})
        );
        let previews: Vec<_> = EvalOutput::from_detail(&view.tool_name, &view.detail)
            .unwrap()
            .images()
            .collect();
        assert_eq!(previews, [&file, &inline, &file]);
        let copy = detail_copy_text(&blocks).unwrap();
        assert!(copy.find("before").unwrap() < copy.find("between").unwrap());
        assert!(copy.find("between").unwrap() < copy.find("after").unwrap());
        for private in ["AQIDBA==", "preview%20one.png", "example.invalid"] {
            assert!(!copy.contains(private));
        }
    }

    #[test]
    fn js_print_images_replace_matching_markers_without_reordering_stdout() {
        let stdout = "start\n<image image/png>\nnext\n<image image/jpeg>\nend";
        let mut detail = json!({"type":"unknown", "input":{"language":"js"}, "output":{"content":[
            {"type":"text","text":stdout},
            {"type":"image","mimeType":"image/png","url":"file:///tmp/a.png"},
            {"type":"image","mimeType":"image/jpeg","url":"file:///tmp/b.jpg"}]}});
        let mut blocks = Vec::new();
        EvalOutput::from_detail("eval", &detail)
            .unwrap()
            .append_content(&detail, &mut blocks);
        let [
            DetailBlock::Code(start),
            DetailBlock::Image(a),
            DetailBlock::Code(next),
            DetailBlock::Image(b),
            DetailBlock::Code(end),
        ] = &blocks[..]
        else {
            panic!("expected each print site to display its own image")
        };
        assert_eq!(
            [start, next, end].map(String::as_str),
            ["start", "next", "end"]
        );
        assert_eq!(a["url"], "file:///tmp/a.png");
        assert_eq!(b["url"], "file:///tmp/b.jpg");
        detail["output"]["content"][2]["mimeType"] = json!("image/png");
        let mut blocks = Vec::new();
        EvalOutput::from_detail("eval", &detail)
            .unwrap()
            .append_content(&detail, &mut blocks);
        assert!(
            matches!(&blocks[..], [DetailBlock::Code(text), DetailBlock::Image(_), DetailBlock::Image(_)] if text == stdout)
        );
    }

    #[test]
    fn eval_live_images_do_not_duplicate_code_or_hide_cell_diagnostics() {
        let detail = json!({"type":"unknown","input":{"code":"make_plot()"},"output":{
            "content":[{"type":"text","text":"progress"}],
            "details":{"images":[{"type":"image","data":"AQID"}],
                "cells":[{"code":"make_plot()","output":"progress","exitCode":0},
                    {"output":"last line","exitCode":3}]}}});
        let blocks = detail_blocks(&detail, Some("eval"), None, &str::to_owned);
        let text = detail_copy_text(&blocks).unwrap();
        assert_eq!(text.matches("make_plot()").count(), 1);
        assert_eq!(text.matches("progress").count(), 1);
        assert!(text.contains("last line") && text.contains("\"exitCode\": 3"));
        assert!(!text.contains("AQID"));
    }

    #[test]
    fn eval_image_only_live_and_unavailable_parts_keep_their_place() {
        let image = json!({"type":"image","mimeType":"image/jpeg","data":"AA=="});
        for output in [
            json!({"details":{"images":[image]}}),
            json!({"content":[image]}),
        ] {
            let detail = json!({"type":"unknown","output":output});
            let blocks = detail_blocks(&detail, Some("Eval"), None, &str::to_owned);
            let [DetailBlock::GroupHeader(_), DetailBlock::Image(part)] = &blocks[..] else {
                panic!("expected a single image")
            };
            assert_eq!(
                eval_image_source(part).as_deref(),
                Ok("data:image/jpeg;base64,AA==")
            );
        }
        let detail = json!({"type":"unknown","output":{"content":[
            {"type":"image","data":"blob:sha256:missing"},
            {"type":"image","url":"https://example.invalid/private"},
            {"type":"text","text":"still visible"}, image]}});
        let blocks = detail_blocks(&detail, Some("eval"), None, &str::to_owned);
        let [
            _,
            DetailBlock::Image(missing),
            DetailBlock::Image(remote),
            DetailBlock::Code(text),
            DetailBlock::Image(last),
        ] = &blocks[..]
        else {
            panic!("lost an output part")
        };
        assert_eq!(eval_image_source(missing), Err(EvalImageError::Unavailable));
        assert_eq!(eval_image_source(remote), Err(EvalImageError::Unavailable));
        assert_eq!(text, "still visible");
        assert_eq!(**last, image);
        assert!(!detail_copy_text(&blocks).unwrap().contains("blob:"));
    }

    #[test]
    fn eval_request_title_and_sections_survive_running_completion_and_failure() {
        let request = json!({"title":"  오류 상태\n집계  ","language":"py",
            "code":"print('결과')","timeout":30});
        let result = json!({"content":[{"type":"text","text":"결과"}],
            "details":{"title":"not the request title"}});
        for status in ["running", "completed", "failed"] {
            let output = if status == "running" {
                Value::Null
            } else {
                result.clone()
            };
            let error = if status == "failed" {
                json!("execution failed")
            } else {
                Value::Null
            };
            let item = json!({"type":"tool_call","name":"eval","status":status,"error":error,
                "detail":{"type":"unknown","input":request,"output":output}});
            let presentation = build_tool_call_presentation(&item, None, None);
            assert_eq!(presentation.display_name, "Eval");
            assert_eq!(presentation.summary.as_deref(), Some("오류 상태 집계"));
            assert!(presentation.can_open_details);
            assert!(!presentation.is_loading_details);
            let blocks = detail_blocks(
                &presentation.detail,
                Some("eval"),
                presentation.error_text.as_deref(),
                &str::to_owned,
            );
            let payloads: Vec<Value> = blocks
                .iter()
                .filter_map(|block| match block {
                    DetailBlock::JsonBox(text) => Some(serde_json::from_str(text).unwrap()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                payloads,
                if status == "running" {
                    vec![request.clone()]
                } else {
                    vec![request.clone(), json!({"details":result["details"]})]
                }
            );
            assert_eq!(
                blocks
                    .iter()
                    .any(|b| matches!(b, DetailBlock::Code(text) if text == "결과")),
                status != "running"
            );
            let errors: Vec<&str> = blocks
                .iter()
                .filter_map(|block| match block {
                    DetailBlock::Error(error) => Some(error.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                errors,
                if status == "failed" {
                    vec!["execution failed"]
                } else {
                    vec![]
                }
            );
        }
        for title in [Value::Null, json!(" \n\t")] {
            let item = json!({"name":"eval","status":"completed",
                "detail":{"type":"unknown","input":{"title":title,"code":"private code"},
                    "output":result}});
            let presentation = build_tool_call_presentation(&item, None, None);
            assert_eq!(presentation.display_name, "Eval");
            assert_eq!(presentation.summary, None);
        }
    }
}

#[test]
fn multi_file_edit_names_each_path_and_counts_distinct_files_across_calls() {
    let edit = json!({"name":"edit","status":"completed","detail":{"type":"edit","filePath":"/work/a.txt"},
        "metadata":{"additionalEditPaths":["/work/b.txt"]}});
    let row = build_tool_call_presentation(&edit, Some("/work"), None);
    assert_eq!(row.summary.as_deref(), Some("a.txt, b.txt"));
    assert_eq!(row.open_file_path, None);
    let write = json!({"name":"write","status":"completed","detail":{"type":"write","filePath":"/work/b.txt"}});
    let single = build_tool_call_presentation(&write, Some("/work"), None);
    assert_eq!(single.open_file_path.as_deref(), Some("/work/b.txt"));
    let calls = [edit, write].map(|item| std::rc::Rc::new(json!({"item":item})));
    assert_eq!(build_overview_summary(&calls).0.edited_file_count, 2);
}

#[test]
fn omp_agent_write_keeps_the_recipient_preview_and_full_message_beside_the_result() {
    let path = "agent://42/Review.Child?progress";
    let content = format!("첫 줄\n  둘째 줄\n{}끝", "가".repeat(180));
    let mut item = json!({"name":"write","status":"running","metadata":{"progressMessage":"Writing..."},
        "detail":{"type":"unknown","input":{"path":path,"content":content},
            "output":{"text":"Writing..."}}});
    let preview = build_tool_call_presentation(&item, None, None);
    assert_eq!(preview.display_name, "Write → 42/Review.Child?progress");
    let summary = preview.summary.unwrap();
    assert!(summary.starts_with("첫 줄 둘째 줄 "));
    assert!(summary.ends_with('…'));

    let reply = "Delivered to 42/Review.Child";
    item["status"] = json!("completed");
    item["detail"]["output"] = json!({"recipient":"Review team","text":reply});
    let sent = build_tool_call_presentation(&item, None, None);
    assert_eq!(sent.display_name, "Write → Review team");
    assert_eq!(sent.summary.as_deref(), Some(summary.as_str()));
    assert_eq!(sent.icon, ToolGlyph::Bot);
    assert!(sent.can_open_details);
    assert!(sent.open_file_path.is_none());
    let blocks = sent.blocks();
    assert!(matches!(&blocks[1], DetailBlock::PlainText(text) if text == &content));
    let copy = detail_copy_text(&blocks).unwrap();
    assert!(copy.starts_with(&format!("{path}\n\n{content}\n\n")));
    assert!(copy.ends_with(reply));
}

#[test]
fn omp_agent_write_failure_keeps_the_body_and_receipt_instead_of_stale_progress() {
    let pending = json!({"name":"write","status":"running",
        "detail":{"type":"unknown","input":{"path":"agent://all","content":"Please review."},
            "output":{"text":"Writing..."}}});
    let failure = json!({"name":"write","status":"failed","error":"Reviewer offline",
        "detail":{"type":"unknown","input":pending["detail"]["input"],
            "output":{"recipient":"all","text":"Delivered to Builder"}}});
    let item = super::fold::merge_tool_call_item(&pending, &failure);
    let view = build_tool_call_presentation(&item, None, None);
    assert_eq!(view.summary.as_deref(), Some("Please review."));
    let copy = detail_copy_text(&view.blocks()).unwrap();
    assert!(copy.contains("Please review."));
    assert!(copy.ends_with("Delivered to Builder\n\nReviewer offline"));
    assert!(!copy.contains("Writing..."));
}

#[test]
fn omp_agent_write_in_saved_file_shaped_rows_is_not_an_edit() {
    let failed = json!({"name":"write","status":"failed","error":"No live recipient",
        "detail":{"type":"write","filePath":"agent://Review.Child","content":"  check\nit"}});
    let view = build_tool_call_presentation(&failed, None, None);
    assert_eq!(view.display_name, "Write → Review.Child");
    assert_eq!(view.summary.as_deref(), Some("check it"));
    assert!(view.open_file_path.is_none());
    assert!(!detail_is_full_bleed(&view.detail));
    assert_eq!(
        detail_copy_text(&view.blocks()).as_deref(),
        Some("agent://Review.Child\n\n  check\nit\n\nNo live recipient")
    );
    let file = json!({"name":"write","status":"completed",
        "detail":{"type":"write","filePath":"./agent://Review.Child","content":"file"}});
    let calls = [failed, file].map(|item| Rc::new(json!({"item":item})));
    let (summary, _) = build_overview_summary(&calls);
    assert_eq!(summary.edited_file_count, 1);
    assert_eq!(summary.other_tool_count, 1);
}

#[test]
fn running_shell_shows_the_latest_line_without_replacing_the_command_or_output() {
    let output = "building\n1/2\r테스트 완료\n\n";
    let mut item = json!({"name":"bash","status":"running",
        "detail":{"type":"shell","command":"build","output":output}});
    let preview = build_tool_call_presentation(&item, None, None);
    assert_eq!(preview.summary.as_deref(), Some("테스트 완료"));
    assert_eq!(preview.detail["command"], "build");
    assert_eq!(preview.detail["output"], output);
    item["metadata"] = json!({"progressMessage":"Checking"});
    let summary = |item: &Value| build_tool_call_presentation(item, None, None).summary;
    assert_eq!(summary(&item).as_deref(), Some("Checking"));
    item["status"] = json!("completed");
    assert_eq!(summary(&item).as_deref(), Some("build"));
    item["status"] = json!("running");
    item["metadata"] = Value::Null;
    for empty in ["", "  \n", "\x1b[2K"] {
        item["detail"]["output"] = json!(empty);
        assert_eq!(summary(&item).as_deref(), Some("build"));
    }
    item["detail"]["output"] = json!("한".repeat(10_000));
    assert_eq!(summary(&item).unwrap().chars().count(), MAX_SUMMARY_CHARS);
}

#[test]
fn tool_progress_only_overrides_running_summary() {
    for status in ["running", "executing", "completed", "failed", "canceled"] {
        let error = (status == "failed").then_some("tool failed");
        let item = json!({"type":"tool_call","name":"remoteTool","status":status,
            "error":error,
            "detail":{"type":"plain_text","label":"Normal title","text":"Actual result"},
            "metadata":{"progressMessage":"Working \n now"}});
        let display = build_tool_call_presentation(&item, None, None);
        let summary = if matches!(status, "running" | "executing") {
            "Working now"
        } else {
            "Normal title"
        };
        assert_eq!(display.summary.as_deref(), Some(summary));
        assert_eq!(display.detail["text"], "Actual result");
        assert_eq!(display.error_text.as_deref(), error);
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;

    #[test]
    fn copied_detail_is_the_text_the_sheet_shows() {
        let copy = |detail: Value, error: Option<&str>| {
            detail_copy_text(&detail_blocks(&detail, Some("tool"), error, &|key| {
                key.to_owned()
            }))
        };
        assert_eq!(
            copy(
                json!({"type":"shell","command":"ls\n","output":"\na\nb"}),
                None
            )
            .as_deref(),
            Some("$ ls\n\na\nb")
        );
        assert_eq!(
            copy(
                json!({"type":"plain_text","text":"Kiro profiles\n\nWork — arn:profile/a"}),
                Some("denied")
            )
            .as_deref(),
            Some("Kiro profiles\n\nWork — arn:profile/a\n\ndenied")
        );
        assert_eq!(
            copy(json!({"type":"unknown","input":"in","output":"out"}), None).as_deref(),
            Some("toolCallDetails.input\n\nin\n\ntoolCallDetails.output\n\nout")
        );
        assert_eq!(copy(json!({"type":"plain_text","text":" "}), None), None);
    }
}

#[cfg(test)]
mod read_image_tests {
    use super::*;

    #[test]
    fn completed_reads_of_image_files_show_the_image() {
        let item = |kind: &str, file: &str, status: &str, metadata: Value| json!({"name":kind,"status":status,"detail":{"type":kind,"filePath":file},"metadata":metadata});
        let path = |file: &str, status: &str| {
            build_tool_call_presentation(&item("read", file, status, Value::Null), None, None)
                .read_media()
                .and_then(|media| media.path.map(str::to_owned))
        };
        assert_eq!(
            path("/tmp/a.PNG", "completed").as_deref(),
            Some("/tmp/a.PNG")
        );
        assert_eq!(
            path("shots/a.png?q=what is shown", "completed").as_deref(),
            Some("shots/a.png")
        );
        assert_eq!(path("/tmp/a.png", "running"), None);
        assert_eq!(path("/tmp/a.png", "failed"), None);
        assert_eq!(path("/tmp/png", "completed"), None);
        assert_eq!(path("/tmp/a.png.txt", "completed"), None);
        let write = item("write", "a.png", "completed", Value::Null);
        assert!(
            build_tool_call_presentation(&write, None, None)
                .read_media()
                .is_none()
        );
        let read = item(
            "read",
            "a.png",
            "completed",
            json!({"readRevision":"HEAD~1"}),
        );
        let historical = build_tool_call_presentation(&read, None, None);
        assert_eq!(historical.summary.as_deref(), Some("a.png @ HEAD~1"));
        assert_eq!(historical.open_file_path, None);
        assert!(historical.read_media().is_none());
    }

    #[test]
    fn read_original_is_literal_and_separate_from_model_pixels_and_source() {
        let item = json!({
            "name":"read","status":"completed",
            "detail":{"type":"read","filePath":"local://art.svg:img?q=what","content":"description"},
            "metadata":{"ompReadMediaPath":"/host/a%20#v1.svg",
                "ompReadImages":[{"type":"image","url":"file:///host/model.png"}]}
        });
        let view = build_tool_call_presentation(&item, None, None);
        assert_eq!(view.open_file_path.as_deref(), Some("/host/a%20#v1.svg"));
        let blocks = view.blocks();
        let [
            DetailBlock::ReadMedia(media),
            DetailBlock::Source { content, .. },
        ] = &blocks[..]
        else {
            panic!("the expanded read must show the picture and its text")
        };
        assert_eq!(media.path, Some("/host/a%20#v1.svg"));
        assert_eq!(media.images[0]["url"], "file:///host/model.png");
        assert_eq!(content, "description");
        let copy = detail_copy_text(&blocks).unwrap();
        assert!(copy.contains("description") && !copy.contains("model.png"));
        let mut historical = item.clone();
        historical["metadata"]["readRevision"] = json!("HEAD");
        let media = ReadMedia::from_item(&historical).unwrap();
        assert!(media.path.is_none());
        assert_eq!(media.images[0]["url"], "file:///host/model.png");
    }

    #[test]
    fn read_image_selectors_do_not_authorize_urls_or_non_files() {
        let image = |path: &str| {
            let detail = json!({"type":"read","filePath":path});
            read_image_path(&detail, &Value::Null).map(str::to_owned)
        };
        assert_eq!(image("plot.svg:img?q=axes").as_deref(), Some("plot.svg"));
        assert_eq!(image("a.SVGZ:raw").as_deref(), Some("a.SVGZ"));
        assert_eq!(image(r"C:\a.png").as_deref(), Some(r"C:\a.png"));
        for path in [
            "http://example.org/x.png",
            "HTTPS://example.org/a.svg",
            "data:image/x.png",
            "file:///etc/x.png",
            "local://1.png",
            "git://show/HEAD:x.png",
            "a.pdf:page1.png",
            "a.svg:3-4",
            "../secret.png",
            "//host/share/x.jpg",
            r"\\host\share\a.svg",
        ] {
            assert_eq!(image(path), None, "{path}");
        }
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    fn catalogs() -> [Value; 2] {
        [
            serde_json::from_str(include_str!("../../../resources/locales/en.json")).unwrap(),
            serde_json::from_str(include_str!("../../../resources/locales/ko.json")).unwrap(),
        ]
    }

    #[test]
    fn every_labelled_field_and_psess_tool_has_both_translations() {
        for catalog in catalogs() {
            let stream = &catalog["agentStream"];
            for field in LABELLED_FIELDS {
                assert!(
                    stream["toolFields"][field].is_string(),
                    "agentStream.toolFields.{field}"
                );
            }
            let tools = stream["paseoTools"].as_object().unwrap();
            for leaf in tools.keys() {
                assert!(
                    psess_catalog(leaf).is_some(),
                    "agentStream.paseoTools.{leaf} has no catalog entry"
                );
            }
            for key in ["agentMessage", "toolSections", "toolValues"] {
                assert!(stream[key].is_object(), "agentStream.{key}");
            }
        }
        let [en, ko] = catalogs();
        let keys = |c: &Value| {
            c["agentStream"]["paseoTools"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&en), keys(&ko));
    }

    #[test]
    fn remote_tool_rows_show_destination_without_shell_payload() {
        let command = "git status --short\nprintf 'done\\n'";
        let input = json!({
            "serverId": "srv_build",
            "cwd": "/srv/checkouts/parser",
            "command": command,
            "keys": "printf 'input\\n'",
            "terminalId": "terminal-1",
            "query": "gpt-5.4",
        });
        let detail = json!({"type": "unknown", "input": &input});

        for leaf in [
            "list_remote_models",
            "run_remote_command",
            "list_terminals",
            "create_terminal",
            "capture_terminal",
            "send_terminal_keys",
            "kill_terminal",
        ] {
            let (title, summary) =
                psess_tool_display(&format!("mcp__psess__{leaf}"), &detail, None).unwrap();
            assert_eq!(title, t(&format!("agentStream.paseoTools.{leaf}")));
            assert_eq!(summary.as_deref(), Some("srv_build"), "{leaf}");
        }

        let sections = build_psess_tool_detail_sections(
            "mcp__psess__run_remote_command",
            &input,
            &json!({"structuredContent": {"exitCode": 0, "stdout": "done\n"}}),
        )
        .unwrap();
        assert_eq!(sections[0].fields[0].1, "srv_build");
        assert!(sections[0].fields.iter().any(|(_, value)| value == command));
        assert!(
            sections[1]
                .fields
                .iter()
                .any(|(_, value)| value == "done\n")
        );
    }

    #[test]
    fn local_terminal_rows_keep_their_local_context() {
        let detail = json!({"type": "unknown", "input": {"terminalId": "terminal-1"}});
        let (_, summary) =
            psess_tool_display("mcp__psess__capture_terminal", &detail, None).unwrap();
        assert_eq!(summary.as_deref(), Some("terminal-1"));
    }
}
