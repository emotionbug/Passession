use super::{Mapper, array, first, put, string};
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
    if name == "edit" && first(&[&result["details"]["rejected"]]).is_some() {
        // OMP 19.7 puts the applied diff first, not the cause of the failure.
        return "Edit partially applied".into();
    }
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
pub(super) fn tool_item(
    mapper: &Mapper,
    call_id: &str,
    name: &str,
    args: &Value,
    status: &str,
    result: &Value,
    error: &Value,
) -> Value {
    let family = mapper.family.as_str();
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
    // OMP reports touchesNoFiles only on return. Keep the verbatim message as
    // input from the start, separate from progress, receipts and failures.
    let detail = if family == "omp"
        && name == "write"
        && let Some(target) = agent_target(&args["path"])
    {
        let mut d = json!({"type":"unknown","input":args,"output":null});
        if !result.is_null() {
            // Even an error-only result must replace the earlier Writing… update.
            let message = &result["details"]["message"];
            let recipient = first(&[&message["toLabel"], &message["to"]]).unwrap_or(target);
            d["output"] = json!({"recipient":recipient});
            if let Some(reply) = text(result).filter(|s| error.as_str() != Some(s.trim())) {
                d["output"]["text"] = Value::String(reply);
            }
        }
        d
    } else {
        detail(
            mapper,
            name,
            &display_name,
            args,
            result,
            status == "failed",
            &mut metadata,
        )
    };
    let mut item = json!({"type":"tool_call","callId":call_id,"name":display_name,"status":status,"error":if status == "failed" {error} else {&Value::Null}});
    item["detail"] = detail;
    if !metadata.is_null() {
        item["metadata"] = metadata;
    }
    item
}

fn agent_target(path: &Value) -> Option<&str> {
    let (scheme, target) = string(path).split_once("://")?;
    scheme.eq_ignore_ascii_case("agent").then_some(target)
}

/// OMP has already paired moves and bounded these previews. Keep them on the
/// originating call so a parallel tool or a later job frame cannot split the run.
fn file_changes(details: &Value, metadata: &mut Value) {
    let mut changes = Vec::new();
    for change in array(&details["changes"]) {
        let args = &change["args"];
        let inner = &change["inner"];
        if !args.is_object() {
            continue;
        }
        let mut facts = Value::Null;
        let detail = match string(&change["tool"]) {
            "edit" => {
                let Some(edit) = edit_detail(true, args, inner, &mut facts) else {
                    continue;
                };
                edit
            }
            "write" => {
                if agent_target(&args["path"]).is_some() {
                    continue;
                }
                let Some(path) = first(&[&inner["resolvedPath"], &args["path"]]) else {
                    continue;
                };
                let Some(content) = args["content"].as_str() else {
                    continue;
                };
                json!({"type":"write","filePath":path,"content":content})
            }
            _ => continue,
        };
        let mut card = json!({"name":change["tool"]});
        card["detail"] = detail;
        if !facts.is_null() {
            card["metadata"] = facts;
        }
        changes.push(card);
    }
    if !changes.is_empty() {
        metadata["ompFileChanges"] = Value::Array(changes);
    }
    if let Some(count) = details["changesOmitted"].as_u64().filter(|n| *n > 0) {
        metadata["ompChangesOmitted"] = Value::from(count);
    }
}

fn ask_record(label: &str, mut text: String, notes: &[Value]) -> Value {
    use std::fmt::Write as _;

    for note in notes {
        let (Some(question), Some(option), Some(body)) = (
            first(&[&note["question"], &note["name"]]),
            first(&[&note["option"]]),
            first(&[&note["text"]]),
        ) else {
            continue;
        };
        let qualifier = if note["unchosen"] == true {
            " (not selected)"
        } else {
            ""
        };
        write!(text, "\n\n{question} · {option}{qualifier}\n{body}").unwrap();
    }
    let mut detail = plain(label, None);
    detail["text"] = Value::String(text);
    detail
}

fn wait_detail(details: &Value, output: Option<&str>, metadata: &mut Value) -> Value {
    use std::fmt::Write as _;

    let jobs = array(&details["jobs"]);
    // A poll carrying new lines, cancellation or a settled result closes the run.
    // An interrupted poll can still be followed by the notice that woke it.
    if !jobs.is_empty()
        || details["interrupted"] == true
        || details["hasNewOutput"] == true
        || !array(&details["cancelled"]).is_empty()
    {
        let open = details["interrupted"] == true
            || (!jobs.is_empty()
                && details["hasNewOutput"] != true
                && array(&details["cancelled"]).is_empty()
                && jobs.iter().all(|job| job["status"] == "running"));
        metadata["ompWaitOpen"] = Value::Bool(open);
    }
    if jobs.iter().any(|job| job["status"] == "failed") {
        metadata["ompWaitFailed"] = Value::Bool(true);
    }
    let mut label = None;
    let mut body = String::new();
    for job in jobs {
        let (Some(kind), Some(status), Some(step)) = (
            first(&[&job["type"]]),
            first(&[&job["status"]]),
            first(&[&job["step"], &job["label"], &job["id"]]),
        ) else {
            continue;
        };
        let title = format!("{kind} {status}: {step}");
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&title);
        if let Some(id) = first(&[&job["id"]]).filter(|id| *id != step) {
            write!(body, " ({id})").unwrap();
        }
        for extra in [&job["intent"], &job["stage"], &job["label"]] {
            if let Some(text) = first(&[extra]).filter(|text| *text != step) {
                write!(body, "\n{text}").unwrap();
            }
        }
        if label.is_none() || status == "failed" {
            label = Some(title);
        }
        for text in [&job["resultText"], &job["errorText"]]
            .into_iter()
            .filter_map(Value::as_str)
        {
            if !text.is_empty() {
                body.push('\n');
                body.push_str(text);
            }
        }
    }
    let output = output.map(str::trim).unwrap_or("");
    let label = label.unwrap_or_else(|| {
        output
            .lines()
            .next()
            .unwrap_or("Waiting for background work")
            .to_owned()
    });
    if output.contains(&body) {
        return plain(&label, Some(output));
    }
    if !output.is_empty() && !body.contains(output) {
        write!(body, "\n\n{output}").unwrap();
    }
    let mut detail = plain(&label, None);
    detail["text"] = Value::String(body);
    detail
}

/// `failed`: the result's text is the row's error, which the client shows beside the detail.
fn detail(
    mapper: &Mapper,
    name: &str,
    display_name: &str,
    args: &Value,
    result: &Value,
    failed: bool,
    metadata: &mut Value,
) -> Value {
    let omp = mapper.family == "omp";
    let details = &result["details"];
    if name == "edit"
        && let Some(edit) = edit_detail(omp, args, details, metadata)
    {
        return edit;
    }
    if omp && matches!(name, "bash" | "eval") {
        file_changes(details, metadata);
    }
    if omp && name == "eval" {
        let mut d = json!({"type":"unknown","input":args});
        let changes_projected = !metadata["ompFileChanges"].is_null()
            && array(&metadata["ompFileChanges"]).len() == array(&details["changes"]).len();
        d["output"] = super::super::eval_images::output(
            result,
            mapper.eval_images.as_ref(),
            changes_projected,
        );
        return d;
    }
    let output = text(result);
    if omp && name == "read" && !failed {
        // Keep the resolved filename separate from the spelling of the call
        // (selectors, local://, vision questions). A journal may have no pixels.
        put(
            metadata,
            "ompReadMediaPath",
            first(&[&details["mediaPath"]]),
        );
        let images: Vec<_> = array(&result["content"])
            .iter()
            .filter(|part| part["type"] == "image")
            .map(|part| super::super::eval_images::image(part, mapper.eval_images.as_ref()))
            .collect();
        if !images.is_empty() {
            metadata["ompReadImages"] = Value::Array(images);
        }
    }
    if omp {
        if name == "write"
            && string(&args["path"]).starts_with("xd://")
            && (opaque(display_name) || display_name == "ast_grep")
        {
            let decoded =
                serde_json::from_str::<Value>(string(&args["content"])).unwrap_or(Value::Null);
            return detail(
                mapper,
                display_name,
                display_name,
                &decoded,
                result,
                failed,
                metadata,
            );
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
            "wait" => return wait_detail(details, output.as_deref(), metadata),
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
                let notes = array(&details["notes"]);
                // One HTML form: every field's question, each followed by its answer.
                if let Some((title, mut text)) = args["html"]
                    .as_str()
                    .and_then(|html| super::ask_form::record(html, array(&details["answers"])))
                {
                    if array(&details["answers"]).is_empty()
                        && notes.is_empty()
                        && let Some(reply) = reply
                    {
                        text = format!("{text}\n\n{reply}");
                    }
                    return ask_record(&title, text, notes);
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
                    return ask_record(label, lines.join("\n\n"), notes);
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
        // A resumed history page can begin with the result, without its
        // invocation. Never display the raw journal or its inline bytes.
        "read" if omp && !args["path"].is_string() && !metadata["ompReadMediaPath"].is_string() => {
            plain(display_name, output.as_deref())
        }
        "read" if args["path"].is_string() || metadata["ompReadMediaPath"].is_string() => {
            let path = args["path"]
                .as_str()
                .unwrap_or_else(|| string(&details["mediaPath"]));
            if omp && path.starts_with("xd://") {
                return plain(display_name, output.as_deref());
            }
            if omp && (path.starts_with("https://") || path.starts_with("http://")) {
                let mut d = json!({"type":"fetch","url":path});
                put(&mut d, "result", output.as_deref());
                return d;
            }
            if omp {
                put(
                    metadata,
                    "readRevision",
                    first(&[&details["rev"], &args["rev"]]),
                );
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
            if omp && details["touchesNoFiles"] == true {
                return plain(
                    string(&args["path"]),
                    output.as_deref().or(args["content"].as_str()),
                );
            }
            let path = if omp {
                first(&[&details["resolvedPath"], &args["path"]]).unwrap_or("")
            } else {
                string(&args["path"])
            };
            json!({"type":"write","filePath":path,"content":args["content"]})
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
        (
            array(&details["perFileResults"]),
            first(&[&details["path"], &details["filePath"]]),
        )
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
    let first_edit = &args["edits"][0];
    let single = if files.len() == 1 { &files[0] } else { details };
    let input_move = if input_paths.is_empty() {
        None
    } else {
        edit_move_target(string(&args["input"]), &input_paths)
    };
    let source = first(&[&args["path"], &args["file_path"], &first_edit["path"]])
        .or_else(|| input_paths.first().map(String::as_str));
    let rename = if omp && files.len() <= 1 {
        first(&[
            &single["move"],
            &args["rename"],
            &first_edit["rename"],
            &first_edit["move"],
        ])
        .or(input_move)
    } else {
        None
    };
    let override_path = applied
        .next()
        .or(result_path)
        .or(rename)
        .or_else(|| input_paths.first().map(String::as_str))
        .or_else(|| files.iter().find_map(|file| first(&[&file["path"]])));
    let old = first_edit["oldText"]
        .as_str()
        .or(args["old_string"].as_str())
        .or(args["oldString"].as_str());
    let new = first_edit["newText"]
        .as_str()
        .or(args["new_string"].as_str())
        .or(args["newString"].as_str());
    let path = override_path.or_else(|| {
        if omp {
            source
        } else if args["edits"].is_array() || (old.is_some_and(|s| !s.is_empty()) && new.is_some())
        {
            args["path"].as_str()
        } else {
            None
        }
    })?;
    let mut d = json!({"type":"edit","filePath":path});
    if override_path.is_some() {
        put(
            &mut d,
            "oldString",
            first(&[&details["oldText"], &details["old_string"]]),
        );
        put(
            &mut d,
            "newString",
            first(&[&details["newText"], &details["new_string"]]),
        );
    } else {
        put(&mut d, "oldString", old);
        put(&mut d, "newString", new);
    }
    if omp && files.len() <= 1 {
        let from = first(&[&single["sourcePath"]]).or(rename.and(source));
        put(metadata, "ompSourcePath", from.filter(|from| *from != path));
        put(
            metadata,
            "ompFileOp",
            first(&[&single["op"], &args["op"], &first_edit["op"]]),
        );
        if single["diffOmitted"] == true {
            metadata["ompDiffOmitted"] = Value::Bool(true);
        }
    }
    let rejected = first(&[&details["rejected"]]).filter(|_| omp);
    if rejected.is_some()
        || files
            .iter()
            .any(|file| file["isError"] == true || first(&[&file["rejected"]]).is_some())
    {
        metadata["ompPartialFailure"] = Value::Bool(true);
    }
    if input_paths.len() > 1 && input_move.is_none() {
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
    // Metadata merges through the call lifecycle. Clear requested extra paths
    // when just one file of the request could be applied.
    if !files.is_empty() && metadata["additionalEditPaths"].is_null() {
        metadata["additionalEditPaths"] = Value::Null;
    }
    let mut sections = String::new();
    if files.len() > 1 || files.first().is_some_and(|file| file["isError"] == true) {
        for file in files {
            let Some(path) = first(&[&file["path"]]) else {
                continue;
            };
            let failed = file["isError"] == true;
            if !sections.is_empty() {
                sections.push('\n');
            }
            sections.push_str("@@ ");
            if let Some(from) = first(&[&file["sourcePath"]]) {
                write!(sections, "{from} → ").unwrap();
            }
            write!(sections, "{path} @@").unwrap();
            if failed {
                let reason = first(&[&file["displayErrorText"], &file["errorText"]]).unwrap_or("");
                write!(sections, "\nNot applied: {reason}").unwrap();
            } else if let Some(diff) = first(&[&file["diff"]]) {
                write!(sections, "\n{diff}").unwrap();
            } else if let Some(op) = first(&[&file["op"]]) {
                write!(sections, "\n{op}").unwrap();
            }
            if let Some(reason) = first(&[&file["rejected"]]) {
                write!(sections, "\nNot applied: {reason}").unwrap();
            }
        }
    }
    if sections.is_empty() {
        let diff = single["diff"].as_str().or(details["diff"].as_str());
        if omp && let Some(reason) = first(&[&single["rejected"]]).or(rejected) {
            if let Some(diff) = diff.filter(|d| !d.is_empty()) {
                writeln!(sections, "{diff}").unwrap();
            }
            write!(sections, "Not applied: {reason}").unwrap();
        } else {
            put(&mut d, "unifiedDiff", diff);
        }
    }
    if !sections.is_empty() {
        d["unifiedDiff"] = Value::String(sections);
    }
    Some(d)
}

/// Skip apply_patch's optional heredoc and prologue, including previews
/// which don't have a closing EOF yet. Payload rows keep their indentation.
fn edit_lines(input: &str) -> impl Iterator<Item = &str> {
    let mut lines = input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .peekable();
    if lines
        .peek()
        .is_some_and(|line| matches!(line.trim(), "<<EOF" | "<<'EOF'" | "<<\"EOF\""))
    {
        lines.next();
    }
    if lines
        .peek()
        .is_some_and(|line| line.trim().eq_ignore_ascii_case("*** Begin Patch"))
    {
        lines.next();
    }
    lines
}

/// A single requested move is one file, not two edits. Only read directives in
/// their own dialect; the same words inside a replacement are ordinary text.
fn edit_move_target<'a>(input: &'a str, paths: &[String]) -> Option<&'a str> {
    let mut lines = edit_lines(input);
    let header = lines.next()?;
    if paths.len() == 2 && header.trim_start().starts_with("*** Update File:") {
        return lines
            .next()?
            .strip_prefix("*** Move to:")
            .map(str::trim)
            .filter(|target| *target == paths[1]);
    }
    if paths.len() == 1 && header.starts_with('[') {
        return lines
            .find_map(|line| line.strip_prefix("MV "))
            .map(str::trim)
            .filter(|target| !target.is_empty());
    }
    None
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
    let starred = cached_regex!(
        r"(?i)^\*{3}[ \t]+(?:(Edit|Add|Update|Delete)[ \t]+File:|Move[ \t]+to:)[ \t]*(.*)$"
    );
    let mut lines = edit_lines(input).peekable();
    let first_line = lines.peek().copied().unwrap_or("");
    let mut paths: Vec<String> = Vec::new();
    let mut push = |path: Option<String>| {
        if let Some(path) = path.filter(|path| !paths.contains(path)) {
            paths.push(path);
        }
    };
    if first_line == "@@:begin" || first_line == "@@:open" || first_line.starts_with("@@:open ") {
        for line in lines.take_while(|line| *line != "@@:end") {
            if let Some(raw) = line.strip_prefix("@@:open ") {
                let raw = raw.trim();
                // OMP reads a header ending in `all` as a directive, not as a file.
                if before_all(raw).is_none() && !raw.eq_ignore_ascii_case("all") {
                    push(decode(raw));
                }
            }
        }
    } else if let Some(header) = starred.captures(first_line.trim_start()) {
        let sloppy = header
            .get(1)
            .is_some_and(|kind| kind.as_str().eq_ignore_ascii_case("edit"));
        let mut in_update = false;
        for line in lines {
            let trimmed = line.trim_start_matches([' ', '\t']);
            let indented = trimmed.len() != line.len();
            // Indented rows in an update hunk are source context, not directives.
            if indented && (in_update || sloppy) {
                continue;
            }
            if !sloppy && trimmed == "*** End Patch" {
                break;
            }
            let Some(found) = starred.captures(trimmed) else {
                continue;
            };
            let kind = found.get(1).map(|m| m.as_str());
            let edit = kind.is_some_and(|k| k.eq_ignore_ascii_case("edit"));
            let raw = found[2].trim();
            if sloppy && edit {
                push(decode(before_all(raw).unwrap_or(raw)));
            } else if !sloppy && !edit {
                if let Some(kind) = kind {
                    in_update = kind.eq_ignore_ascii_case("update");
                } else if indented {
                    continue;
                }
                push((!raw.is_empty()).then(|| raw.to_owned()));
            }
        }
    } else {
        let hashline = cached_regex!(r"^\[(.+?)#[^\]\n]+\]");
        for line in lines {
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
