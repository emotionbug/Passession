use super::{array, first, put, string};
use serde_json::{Value, json};

pub fn text(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_owned());
    }
    for key in ["output", "stdout", "text"] {
        if let Some(s) = value[key].as_str()
            && !s.is_empty()
        {
            return Some(s.to_owned());
        }
    }
    let parts: Vec<&str> = array(&value["content"])
        .iter()
        .filter(|p| p["type"] == "text")
        .filter_map(|p| p["text"].as_str())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}
pub fn content_text(content: &Value) -> String {
    content.as_str().map(str::to_owned).unwrap_or_else(|| {
        array(content)
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    })
}
/// The exit status a tool result reports. OMP's `bash` puts it in `details`; its text carries
/// the status only as a notice, `Command exited with code N` before OMP 19.3 and
/// `[exit code N]` since.
fn exit_code(result: &Value) -> Option<&Value> {
    [
        &result["exitCode"],
        &result["code"],
        &result["details"]["exitCode"],
    ]
    .into_iter()
    .find(|code| code.is_number())
}
pub(super) fn failure(name: &str, result: &Value) -> String {
    if let Some(s) = first(&[
        &result["details"]["error"],
        &result["details"]["error"]["message"],
    ]) {
        return s.lines().next().unwrap_or("").chars().take(240).collect();
    }
    if name == "bash"
        && let Some(code) = exit_code(result)
    {
        return format!("Command exited with code {code}");
    }
    if let Some(s) = text(result) {
        // OMP 19.3 ends a failed command's output with `[exit code N]`.
        if name == "bash"
            && let Some(m) = cached_regex!(r"^\[exit code (\d+)\]$")
                .captures(s.trim_end().lines().last().unwrap_or(""))
        {
            return format!("Command exited with code {}", &m[1]);
        }
        if let Some(m) = cached_regex!(r"(?i)(?:Command|Process) exited with code \d+").find(&s) {
            return m.as_str().to_owned();
        }
        if let Some(line) = s.lines().find(|s| !s.trim().is_empty()) {
            return line.trim().chars().take(240).collect();
        }
    }
    if let Some(code) = exit_code(result) {
        return format!("Tool exited with code {code}");
    }
    "Tool call failed".into()
}
pub fn tool_item(
    family: &str,
    call_id: &str,
    name: &str,
    args: &Value,
    status: &str,
    result: &Value,
    error: &Value,
) -> Value {
    if family == "omp" && name == "todo" {
        return Value::Null;
    }
    let mut display_name = name.to_owned();
    if family == "omp" && matches!(name, "read" | "write") {
        if let Some(path) = args["path"].as_str().and_then(|p| p.strip_prefix("xd://")) {
            display_name = path
                .split(['/', '?', '#'])
                .next()
                .unwrap_or(name)
                .to_owned();
        } else if name == "write"
            && result["details"]["xdev"]["mode"] == "execute"
            && let Some(n) = first(&[&result["details"]["xdev"]["tool"]])
        {
            display_name = n.into();
        }
    }
    if family != "omp" && name == "mcp" {
        let details = &result["details"];
        if let (Some(server), Some(tool)) =
            (first(&[&details["server"]]), first(&[&details["tool"]]))
        {
            display_name = format!("{}.{}", server.trim(), tool.trim());
        } else if let Some(tool) = first(&[&args["tool"]]) {
            if let Some(server) = first(&[&args["server"]]) {
                let prefix = format!("{}_", server.trim());
                display_name = format!(
                    "{}.{}",
                    server.trim(),
                    tool.trim()
                        .strip_prefix(prefix.as_str())
                        .unwrap_or(tool.trim())
                );
            } else if let Some((server, tool)) = tool.trim().split_once('_') {
                display_name = format!("{server}.{tool}");
            }
        }
    }
    let mut metadata = Value::Null;
    let detail = detail(
        family, name, &display_name, args, result, status == "failed", &mut metadata,
    );
    let mut item = json!({"type":"tool_call","callId":call_id,"name":display_name,"status":status,"detail":detail,"error":if status == "failed" {error.clone()} else {Value::Null}});
    if !metadata.is_null() {
        item["metadata"] = metadata;
    }
    item
}
/// `failed`: the result's text is the row's error, which the client shows beside the detail.
fn detail(
    family: &str,
    name: &str,
    display_name: &str,
    args: &Value,
    result: &Value,
    failed: bool,
    metadata: &mut Value,
) -> Value {
    let omp = family == "omp";
    let details = &result["details"];
    if name == "edit" && let Some(edit) = edit_detail(omp, args, details, metadata) {
        return edit;
    }
    let output = text(result);
    if omp {
        if name == "write"
            && string(&args["path"]).starts_with("xd://")
            && (opaque(display_name) || display_name == "ast_grep")
        {
            let decoded =
                serde_json::from_str::<Value>(string(&args["content"])).unwrap_or(Value::Null);
            return detail(family, display_name, display_name, &decoded, result, failed, metadata);
        }
        match name {
            "task" => {
                let task = array(&args["tasks"])
                    .iter()
                    .find(|v| v.is_object())
                    .unwrap_or(&Value::Null);
                let mut d =
                    json!({"type":"sub_agent","log":output.as_deref().unwrap_or("").trim()});
                put(
                    &mut d,
                    "subAgentType",
                    first(&[
                        &task["name"],
                        &args["name"],
                        &args["agent"],
                        &args["subAgentType"],
                        &args["agentType"],
                        &args["type"],
                    ]),
                );
                let instruction = string(&task["task"])
                    .lines()
                    .map(|l| {
                        cached_regex!(r"(?i)^#+\s*(?:Target|Goal|Task)\s*")
                            .replace(l, "")
                            .trim()
                            .to_owned()
                    })
                    .find(|l| !l.is_empty());
                put(
                    &mut d,
                    "description",
                    first(&[&args["i"]]).or(instruction.as_deref()).or(first(&[
                        &args["description"],
                        &args["task"],
                        &args["prompt"],
                        &args["assignment"],
                    ])),
                );
                if let Some(id) = first(&[
                    &details["sessionFile"],
                    &details["session_file"],
                    &details["childSessionId"],
                ]) {
                    d["childSessionId"] = json!(id);
                } else if let Some(s) = output.as_deref()
                    && let Some(c) =
                        cached_regex!(r"(?i)(?:session|transcript)(?: file)?:\s*(/\S+\.jsonl)")
                            .captures(s)
                {
                    d["childSessionId"] = json!(&c[1]);
                }
                return d;
            }
            "yield" => return plain("Submitted subagent result", output.as_deref()),
            "wait" => {
                let job = array(&details["jobs"])
                    .iter()
                    .find(|v| v.is_object())
                    .unwrap_or(&Value::Null);
                // A shell job's `label` is its whole command line; OMP 19.5 also names the
                // step that is running, or the last one of a settled command.
                let label = if let (Some(t), Some(s), Some(l)) = (
                    first(&[&job["type"]]),
                    first(&[&job["status"]]),
                    first(&[&job["step"], &job["label"], &job["id"]]),
                ) {
                    format!("{t} {s}: {l}")
                } else {
                    output
                        .as_deref()
                        .map(str::trim)
                        .and_then(|s| s.lines().next())
                        .unwrap_or("Waiting for background work")
                        .to_owned()
                };
                return plain(
                    &label,
                    first(&[&job["resultText"], &job["errorText"]])
                        .or(output.as_deref().map(str::trim)),
                );
            }
            "web_search" | "glob" | "ast_grep" => {
                let mut d = json!({"type":"search","query":first(&[&args["query"],&args["pattern"],&args["pat"]]).unwrap_or(if name == "web_search" {"Web search"} else {name})});
                if name != "ast_grep" {
                    d["toolName"] = json!(name);
                }
                put(&mut d, "content", output.as_deref());
                return d;
            }
            "think" => return plain("Thinking", first(&[&args["thoughts"]])),
            "ask" | "ask_user" => {
                // The record shows what was asked even when nothing was answered. A failed
                // call's text (cancelled, interrupted) is the row's error, not a reply.
                let reply = output.as_deref().filter(|_| !failed);
                // One HTML form: every field's question, each followed by its answer.
                if let Some((title, mut text)) = args["html"]
                    .as_str()
                    .and_then(|html| super::ask_form::record(html, array(&details["answers"])))
                {
                    if array(&details["answers"]).is_empty()
                        && let Some(reply) = reply
                    {
                        text = format!("{text}\n\n{reply}");
                    }
                    return plain(&title, Some(&text));
                }
                let answers = details["results"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(std::slice::from_ref(details));
                let mut lines: Vec<String> = answers
                    .iter()
                    .filter_map(|a| {
                        let q = first(&[&a["question"]])?;
                        let mut choices: Vec<&str> = array(&a["selectedOptions"])
                            .iter()
                            .filter_map(Value::as_str)
                            .collect();
                        if let Some(c) = first(&[&a["customInput"]]) {
                            choices.push(c);
                        }
                        Some(format!(
                            "{}\n{}",
                            q,
                            if choices.is_empty() {
                                "No selection".into()
                            } else {
                                choices.join(", ")
                            }
                        ))
                    })
                    .collect();
                // A form this parse found no field in still answers `{name, question, answer}`.
                if lines.is_empty() {
                    lines = array(&details["answers"])
                        .iter()
                        .filter_map(|a| {
                            let q = first(&[&a["question"], &a["name"]])?;
                            Some(format!(
                                "{q}\n{}",
                                first(&[&a["answer"]]).unwrap_or("No selection")
                            ))
                        })
                        .collect();
                }
                let label = first(&[
                    &details["question"],
                    &args["questions"][0]["question"],
                    &args["question"],
                    &args["title"],
                ])
                .unwrap_or("Question");
                if !lines.is_empty() {
                    return plain(label, Some(&lines.join("\n\n")));
                }
                let mut asked: Vec<&str> = array(&args["questions"])
                    .iter()
                    .filter_map(|q| first(&[&q["question"]]))
                    .chain(first(&[&args["question"]]))
                    .collect();
                if asked.is_empty() {
                    return plain(label, output.as_deref());
                }
                asked.extend(reply);
                return plain(label, Some(&asked.join("\n\n")));
            }
            "eval" => return json!({"type":"unknown","input":args,"output":result}),
            _ if opaque(name) => {
                let label = [
                    first(&[
                        &args["action"],
                        &args["op"],
                        &args["operation"],
                        &args["command"],
                    ]),
                    first(&[
                        &args["name"],
                        &args["goal"],
                        &args["path"],
                        &args["query"],
                        &args["id"],
                        &args["report"],
                    ]),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
                let label = if label.is_empty() {
                    name.replace('_', " ")
                } else {
                    label
                };
                return plain(&label, output.as_deref());
            }
            _ => {}
        }
    }
    let mut d = match name {
        "bash" if args["command"].is_string() => {
            let mut d = json!({"type":"shell","command":args["command"]});
            put(&mut d, "output", output.as_deref());
            if result.is_object() {
                d["exitCode"] = exit_code(result).cloned().unwrap_or(Value::Null);
            }
            d
        }
        "read" if args["path"].is_string() => {
            let path = string(&args["path"]);
            if omp && path.starts_with("xd://") {
                return plain(display_name, output.as_deref());
            }
            if omp && (path.starts_with("https://") || path.starts_with("http://")) {
                let mut d = json!({"type":"fetch","url":path});
                put(&mut d, "result", output.as_deref());
                return d;
            }
            if omp {
                put(metadata, "readRevision", first(&[&details["rev"], &args["rev"]]));
            }
            let mut d = json!({"type":"read","filePath":path});
            put(
                &mut d,
                "content",
                if omp {
                    first(&[&details["displayContent"]["text"]]).or(output.as_deref())
                } else {
                    output.as_deref()
                },
            );
            for k in ["offset", "limit"] {
                if let Some(v) = args.get(k) {
                    d[k] = v.clone();
                }
            }
            d
        }
        "write" if args["path"].is_string() && args["content"].is_string() => {
            if omp && details.get("xdev").is_some() {
                let x = &details["xdev"];
                if x["mode"] == "execute" && first(&[&x["tool"]]).is_some() {
                    let mut r = result.clone();
                    r["details"] = x["inner"].clone();
                    return json!({"type":"unknown","input":x["args"],"output":r});
                }
                return json!({"type":"unknown","input":args,"output":result});
            }
            if omp && string(&args["path"]).starts_with("xd://") {
                return plain(display_name, output.as_deref());
            }
            json!({"type":"write","filePath":args["path"],"content":args["content"]})
        }
        "find" | "grep" if args["pattern"].is_string() => {
            let mut d = json!({"type":"search","query":args["pattern"],"toolName":if name=="grep"{"grep"}else{"search"}});
            put(&mut d, "content", result.as_str());
            d
        }
        "ls" if args.is_object() => {
            let mut d = json!({"type":"search","query":args["path"].as_str().unwrap_or("ls")});
            put(&mut d, "content", result.as_str());
            d
        }
        _ => json!({"type":"unknown","input":args,"output":result}),
    };
    if !omp
        && name == "ask_user_question"
        && details["answers"].is_array()
        && details["cancelled"].is_boolean()
    {
        let lines = array(&details["answers"])
            .iter()
            .map(|a| {
                format!(
                    "{}: {}",
                    string(&a["question"]),
                    if a["kind"] == "multi" {
                        array(&a["selected"])
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    } else {
                        string(&a["answer"]).into()
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        return plain(
            "Questions",
            Some(
                details["error"]
                    .as_str()
                    .unwrap_or(if details["cancelled"] == true {
                        "Cancelled"
                    } else {
                        &lines
                    }),
            ),
        );
    }
    if !omp
        && ((name == "subagent"
            && args["action"].is_null()
            && first(&[&args["agent"]]).is_some()
            && first(&[&args["task"]]).is_some())
            || (matches!(name, "subagent" | "Agent")
                && first(&[&args["subagent_type"]]).is_some()
                && first(&[&args["prompt"]]).is_some()))
    {
        d = json!({"type":"sub_agent","subAgentType":first(&[&args["agent"],&args["subagent_type"]]),"description":first(&[&args["description"],&args["task"],&args["prompt"]]),"log":output.as_deref().unwrap_or("").trim()});
    }
    d
}
fn edit_detail(omp: bool, args: &Value, details: &Value, metadata: &mut Value) -> Option<Value> {
    use std::fmt::Write as _;

    let (files, result_path) = if omp {
        (array(&details["perFileResults"]), first(&[&details["path"], &details["filePath"]]))
    } else {
        (&[][..], None)
    };
    // While running, use the requested paths. Once OMP reports results, use the paths
    // actually applied (including move destinations), not the requested or failed paths.
    let input_paths = if omp && result_path.is_none() && files.is_empty() {
        edit_input_paths(string(&args["input"]))
    } else {
        Vec::new()
    };
    let mut applied = files
        .iter()
        .filter(|file| file["isError"] != true)
        .filter_map(|file| first(&[&file["path"]]));
    let override_path = applied.next().or(result_path)
        .or_else(|| input_paths.first().map(String::as_str));
    let first_edit = &args["edits"][0];
    let old = first_edit["oldText"].as_str()
        .or(args["old_string"].as_str()).or(args["oldString"].as_str());
    let new = first_edit["newText"].as_str()
        .or(args["new_string"].as_str()).or(args["newString"].as_str());
    let path = override_path.or_else(|| {
        if args["edits"].is_array() || (old.is_some_and(|s| !s.is_empty()) && new.is_some()) {
            args["path"].as_str()
        } else {
            None
        }
    })?;
    let mut d = json!({"type":"edit","filePath":path});
    if override_path.is_some() {
        put(&mut d, "oldString", first(&[&details["oldText"], &details["old_string"]]));
        put(&mut d, "newString", first(&[&details["newText"], &details["new_string"]]));
    } else {
        put(&mut d, "oldString", old);
        put(&mut d, "newString", new);
    }
    if input_paths.len() > 1 {
        metadata["additionalEditPaths"] = input_paths.into_iter().skip(1).collect::<Value>();
    } else if let Some(next) = applied.next() {
        let mut seen = std::collections::HashSet::from([path]);
        let extra: Vec<Value> = std::iter::once(next)
            .chain(applied)
            .filter(|p| seen.insert(*p))
            .map(Value::from)
            .collect();
        if !extra.is_empty() {
            metadata["additionalEditPaths"] = Value::Array(extra);
        }
    }
    let mut sections = String::new();
    if files.len() > 1 {
        for file in files {
            let Some(path) = first(&[&file["path"]]) else { continue };
            let failed = file["isError"] == true;
            let key = if failed { "errorText" } else { "diff" };
            let Some(body) = file[key].as_str().filter(|s| !s.is_empty()) else { continue };
            if !sections.is_empty() {
                sections.push('\n');
            }
            let prefix = if failed { "Not applied: " } else { "" };
            write!(sections, "@@ {path} @@\n{prefix}{body}").unwrap();
        }
    }
    if sections.is_empty() {
        put(&mut d, "unifiedDiff", details["diff"].as_str());
    } else {
        d["unifiedDiff"] = Value::String(sections);
    }
    Some(d)
}

/// The files an OMP `edit` payload names, in order. Its first section selects the syntax:
/// `@@:open path` (the default since OMP 19.5), `*** Edit File: path` (the earlier sloppy
/// headers), apply-patch `*** Add|Update|Delete File: path`, otherwise hashline `[path#tag]`.
/// Rows of another syntax further down are file content, not headers.
pub(super) fn edit_input_paths(input: &str) -> Vec<String> {
    fn decode(raw: &str) -> Option<String> {
        if raw.starts_with('"') {
            return serde_json::from_str::<String>(raw)
                .ok()
                .filter(|path| !path.is_empty());
        }
        (!raw.is_empty()).then(|| raw.to_owned())
    }
    // The header before a trailing `all` word, when it has one.
    fn before_all(raw: &str) -> Option<&str> {
        raw.rsplit_once(char::is_whitespace)
            .filter(|(_, last)| last.eq_ignore_ascii_case("all"))
            .map(|(path, _)| path.trim_end())
    }
    let lines = || {
        input
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
    };
    let starred =
        cached_regex!(r"(?i)^\*{3}[ \t]+(?:(Edit|Add|Update|Delete)[ \t]+File:|Move[ \t]+to:)[ \t]*(.*)$");
    let mut head = lines().filter(|line| !line.trim_matches([' ', '\t']).is_empty());
    let mut first_line = head.next().unwrap_or("");
    if cached_regex!(r"(?i)^\*{3}[ \t]+Begin Patch[ \t]*$").is_match(first_line) {
        first_line = head.next().unwrap_or("");
    }
    let mut paths: Vec<String> = Vec::new();
    let mut push = |path: Option<String>| {
        if let Some(path) = path.filter(|path| !paths.contains(path)) {
            paths.push(path);
        }
    };
    if first_line == "@@:begin" || first_line == "@@:open" || first_line.starts_with("@@:open ") {
        for line in lines().take_while(|line| *line != "@@:end") {
            if let Some(raw) = line.strip_prefix("@@:open ") {
                let raw = raw.trim();
                // OMP reads a header ending in `all` as a directive, not as a file.
                if before_all(raw).is_none() && !raw.eq_ignore_ascii_case("all") {
                    push(decode(raw));
                }
            }
        }
    } else if let Some(header) = starred.captures(first_line) {
        let sloppy = header
            .get(1)
            .is_some_and(|kind| kind.as_str().eq_ignore_ascii_case("edit"));
        for line in lines() {
            let Some(found) = starred.captures(line) else {
                continue;
            };
            let edit = found
                .get(1)
                .is_some_and(|kind| kind.as_str().eq_ignore_ascii_case("edit"));
            let raw = found[2].trim();
            if sloppy && edit {
                // `path all` replaced every match; the word is not part of the path.
                push(decode(before_all(raw).unwrap_or(raw)));
            } else if !sloppy && !edit {
                push((!raw.is_empty()).then(|| raw.to_owned()));
            }
        }
    } else {
        let hashline = cached_regex!(r"^\[(.+?)#[^\]\n]+\]");
        for line in lines() {
            push(hashline.captures(line).map(|found| found[1].to_owned()));
        }
    }
    paths
}
pub fn plain(label: &str, text: Option<&str>) -> Value {
    let mut d = json!({"type":"plain_text","label":label});
    put(&mut d, "text", text);
    d
}
fn opaque(name: &str) -> bool {
    matches!(
        name,
        "ast_edit"
            | "debug"
            | "eval"
            | "github"
            | "gitlab"
            | "checkpoint"
            | "rewind"
            | "context_notes"
            | "new_context"
            | "security_scan"
            | "memory_edit"
            | "retain"
            | "recall"
            | "reflect"
            | "learn"
            | "manage_skill"
            | "yield"
            | "goal"
    )
}
