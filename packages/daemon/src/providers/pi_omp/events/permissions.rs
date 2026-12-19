use super::ask_form::{CardAnswer, CardAnswers, RpcForm, submitted};
use super::{array, first, put, string};
use psess_protocol::providers::OMP_TOOL_APPROVAL;
use serde_json::{Value, json};
use std::collections::HashMap;
const FREEFORM: &str = "✏️ Type custom response...";
#[derive(Default)]
pub struct Permissions {
    requests: Vec<Value>,
    responses: Vec<Value>,
    pi_ask: Value,
    pi_pending: Option<(String, Option<String>)>,
    rpiv: Option<Rpiv>,
    rpc_forms: HashMap<String, RpcForm>,
    /// The agent's working directory: `ask` form image paths are relative to it.
    cwd: Option<std::path::PathBuf>,
}
struct Rpiv {
    id: String,
    questions: Vec<Value>,
    answers: Option<Value>,
    cancelled: bool,
    index: usize,
    custom: bool,
    deferred: Option<Value>,
}
pub fn frame(id: &str, body: Value) -> Value {
    let mut v = body;
    v["type"] = json!("extension_ui_response");
    v["id"] = json!(id);
    v
}
fn optional(s: &str) -> bool {
    cached_regex!(r"(?i)\b(optional|skip)\b").is_match(s)
}
impl Permissions {
    /// The agent's working directory, which `ask` form image paths are relative to.
    pub fn set_cwd(&mut self, cwd: &str) {
        self.cwd = (!cwd.is_empty()).then(|| cwd.into());
    }
    pub fn pending(&self) -> Vec<Value> {
        self.requests.clone()
    }
    pub fn has_pending(&self) -> bool {
        !self.requests.is_empty()
    }
    pub(super) fn withdraw_all(&mut self) {
        self.requests.clear();
        self.rpc_forms.clear();
    }
    pub fn drain(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.responses)
    }
    pub fn start(
        &mut self,
        family: &str,
        provider: &str,
        id: &str,
        name: &str,
        args: &Value,
    ) -> Option<Value> {
        if family != "omp" {
            self.pi_ask = if name == "ask_user" {
                args.clone()
            } else {
                Value::Null
            };
            if name == "ask_user_question" && valid_rpiv(args) {
                let questions = array(&args["questions"]).to_vec();
                self.rpiv = Some(Rpiv {
                    id: id.into(),
                    questions: questions.clone(),
                    answers: None,
                    cancelled: false,
                    index: 0,
                    custom: false,
                    deferred: None,
                });
                let normalized:Vec<Value>=questions.iter().map(|q|json!({"question":q["question"],"header":q["header"],"options":q["options"],"multiSelect":q["multiSelect"].as_bool().unwrap_or(false),"allowOther":true})).collect();
                let req = json!({"id":format!("rpiv-question:{id}"),"provider":provider,"name":"Pi ask_user_question","kind":"question","title":questions[0]["question"],"input":{"questions":normalized}});
                self.requests.push(req.clone());
                return Some(req);
            }
        }
        None
    }
    pub fn finish(&mut self, id: &str, name: &str) {
        if name == "ask_user" {
            self.pi_ask = Value::Null;
            self.pi_pending = None;
        }
        if self.rpiv.as_ref().is_some_and(|r| r.id == id) {
            self.rpiv = None;
        }
    }
    pub fn dialog(
        &mut self,
        family: &str,
        provider: &str,
        turn: Option<&str>,
        event: &Value,
    ) -> Option<Value> {
        let method = string(&event["method"]);
        // Status/widget updates share this channel but must not advance or discard a form.
        if !matches!(method, "select" | "input" | "editor" | "confirm" | "form") {
            return None;
        }
        let id = string(&event["id"]);
        if method == "form" {
            return self.form_dialog(family, provider, event);
        }
        if family != "omp" {
            if let Some(r) = self.rpiv.as_mut()
                && matches!(method, "select" | "input")
            {
                if r.answers.is_none() && !r.cancelled {
                    r.deferred = Some(event.clone());
                } else {
                    self.responses.push(frame(id, rpiv_reply(r, event)));
                }
                return None;
            }
            if method == "input"
                && let Some((comment, freeform)) = self.pi_pending.as_mut()
            {
                if optional(string(&event["placeholder"])) {
                    self.responses.push(frame(id, json!({"value":comment})));
                    self.pi_pending = None;
                    return None;
                }
                if let Some(value) = freeform.take() {
                    self.responses.push(frame(id, json!({"value":value})));
                    return None;
                }
            }
        }
        let mut req = if family == "omp" {
            approval(event, provider, turn).or_else(|| generic(event, provider, "OMP"))
        } else {
            generic(event, provider, "Pi")
        }?;
        if family != "omp"
            && method == "select"
            && self.pi_ask["allowComment"] == true
            && self.pi_ask["allowMultiple"] != true
        {
            let options: Vec<&str> = array(&event["options"])
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| *s != FREEFORM)
                .collect();
            let allow = self.pi_ask["allowFreeform"] != false
                || options.len() != array(&event["options"]).len();
            req["name"] = json!("Pi ask_user");
            req["input"]["questions"][0]["options"] = json!(
                options
                    .iter()
                    .map(|s| json!({"label":s}))
                    .collect::<Vec<_>>()
            );
            if allow {
                req["input"]["questions"][0]["allowOther"] = json!(true);
            }
            req["input"]["questions"].as_array_mut().unwrap().push(json!({"question":"Optional comment","header":"Comment","options":[],"multiSelect":false,"placeholder":"Optional comment (press Enter to skip)...","allowEmpty":true}));
            req["metadata"]["combinedAskUser"] = json!("ask_user_select_optional_comment");
            req["metadata"]["commentHeader"] = json!("Comment");
            req["metadata"]["selectOptions"] = json!(options);
            if allow {
                req["metadata"]["freeformSentinel"] = json!(FREEFORM);
            }
        }
        self.requests.push(req.clone());
        Some(req)
    }
    fn form_dialog(&mut self, family: &str, provider: &str, event: &Value) -> Option<Value> {
        let id = string(&event["id"]);
        let form = if family == "omp" {
            RpcForm::new(string(&event["html"]), self.cwd.as_deref(), provider, id)
        } else {
            None
        };
        let Some((form, request)) = form else {
            // OMP waits for an answer to every dialog; one PSESS cannot show is cancelled.
            tracing::warn!(family, "cancelling a form dialog PSESS cannot show");
            self.cancel_unshown(id);
            return None;
        };
        self.rpc_forms.insert(id.to_owned(), form);
        self.requests.push(request.clone());
        Some(request)
    }
    pub fn respond(&mut self, id: &str, response: &Value) -> anyhow::Result<Value> {
        let pos = self
            .requests
            .iter()
            .position(|r| r["id"] == id)
            .ok_or_else(|| anyhow::anyhow!("No pending permission request with id '{id}'"))?;
        if let Some(form) = self.rpc_forms.get(id) {
            // A malformed answer must leave the form pending so the user can correct it.
            let body = form.submit(response).map_err(anyhow::Error::msg)?;
            self.rpc_forms.remove(id);
            self.requests.remove(pos);
            return Ok(frame(id, body));
        }
        let req = &self.requests[pos];
        if req["metadata"]["toolApproval"] == OMP_TOOL_APPROVAL {
            let behavior = match response["behavior"].as_str() {
                Some(behavior @ ("allow" | "deny")) => behavior,
                _ => anyhow::bail!("Invalid OMP approval behavior"),
            };
            let action = match response.get("selectedActionId") {
                Some(action) => action.as_str(),
                None if behavior == "allow" => Some("approve"),
                None => Some("deny"),
            };
            let choice = action
                .and_then(|id| {
                    array(&req["actions"])
                        .iter()
                        .find(|a| a["id"] == id && a["behavior"] == behavior)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("OMP approval action does not exist or does not match behavior")
                })?;
            // Validate before removing the request so a rejected answer can be corrected.
            let reply = frame(id, json!({"value":choice["label"]}));
            self.requests.remove(pos);
            return Ok(reply);
        }
        if req["metadata"]["ompExtensionUi"] == true {
            let body = omp_reply(req, response).map_err(anyhow::Error::msg)?;
            self.requests.remove(pos);
            return Ok(frame(id, body));
        }
        let req = self.requests.remove(pos);
        let allow = response["behavior"] == "allow";
        let answers = &response["updatedInput"]["answers"];
        let answer = answers
            .as_object()
            .and_then(|m| m.values().find_map(Value::as_str));
        if id.starts_with("rpiv-question:")
            && let Some(r) = self.rpiv.as_mut()
        {
            r.answers = if allow && answers.is_object() {
                Some(answers.clone())
            } else {
                None
            };
            r.cancelled = !allow || r.answers.is_none();
            if let Some(dialog) = r.deferred.take() {
                return Ok(frame(string(&dialog["id"]), rpiv_reply(r, &dialog)));
            }
            return Ok(Value::Null);
        }
        if req["metadata"]["combinedAskUser"] == "ask_user_select_optional_comment" {
            let Some(selected) = answers["Response"].as_str().filter(|_| allow) else {
                self.pi_pending = None;
                return Ok(frame(id, json!({"cancelled":true})));
            };
            let custom = req["metadata"]["freeformSentinel"].is_string()
                && !array(&req["metadata"]["selectOptions"])
                    .iter()
                    .any(|v| v == selected);
            self.pi_pending = Some((
                string(&answers["Comment"]).into(),
                custom.then(|| selected.into()),
            ));
            return Ok(frame(
                id,
                json!({"value":if custom{FREEFORM}else{selected}}),
            ));
        }
        Ok(frame(
            id,
            match answer.filter(|_| allow) {
                Some(answer) if req["metadata"]["extensionUiMethod"] == "confirm" => {
                    json!({"confirmed":answer.trim().eq_ignore_ascii_case("yes")})
                }
                Some(answer) => json!({"value":answer}),
                None => json!({"cancelled":true}),
            },
        ))
    }
    pub(super) fn cancel_unshown(&mut self, id: &str) {
        self.responses.push(frame(id, json!({"cancelled":true})));
    }

    /// OMP withdrew a dialog (timeout or abort): drops the card shown for it.
    pub fn cancel(&mut self, event: &Value) -> Option<String> {
        let target = event["targetId"].as_str()?;
        let index = self.requests.iter().position(|r| r["id"] == target)?;
        self.requests.remove(index);
        self.rpc_forms.remove(target);
        Some(target.to_owned())
    }
}
fn omp_reply(request: &Value, response: &Value) -> Result<Value, String> {
    if !submitted(response)? {
        return Ok(json!({"cancelled":true}));
    }
    let header = string(&request["metadata"]["answerHeader"]);
    let answers = CardAnswers::new(response, |key| key == header)?;
    let answer = answers
        .get(header)?
        .ok_or_else(|| format!("Missing answer for “{header}”"))?;
    let method = string(&request["metadata"]["extensionUiMethod"]);
    match method {
        "input" | "editor" => Ok(json!({"value":answer.text(header)?})),
        "confirm" | "select" => {
            let invalid = || format!("Choose one option for “{}”", string(&request["title"]));
            let label = match answer {
                CardAnswer::Legacy(label) => label,
                CardAnswer::Selection {
                    options: [Value::String(label)],
                    other,
                } if other.is_none_or(|text| text.trim().is_empty()) => label,
                _ => return Err(invalid()),
            };
            if method == "confirm" {
                let label = label.trim();
                if label.eq_ignore_ascii_case("yes") {
                    return Ok(json!({"confirmed":true}));
                }
                if label.eq_ignore_ascii_case("no") {
                    return Ok(json!({"confirmed":false}));
                }
            } else if array(&request["input"]["questions"][0]["options"])
                .iter()
                .any(|option| option["label"] == label)
            {
                return Ok(json!({"value":label}));
            }
            Err(invalid())
        }
        _ => unreachable!("only answerable extension dialogs have ompExtensionUi metadata"),
    }
}

fn generic(event: &Value, provider: &str, label: &str) -> Option<Value> {
    let method = string(&event["method"]);
    let mut options = Vec::new();
    let mut extra = json!({});
    let title = match method {
        "select" => {
            options = array(&event["options"])
                .iter()
                .enumerate()
                .filter_map(|(i, v)| {
                    v.as_str().map(|s| {
                        let mut o = json!({"label":s});
                        if label == "OMP" {
                            put(
                                &mut o,
                                "description",
                                first(&[&event["optionDetails"][i]["description"]]),
                            );
                        }
                        o
                    })
                })
                .collect();
            event["title"].as_str().unwrap_or("Select an option").into()
        }
        "input" => {
            let p = string(&event["placeholder"]);
            if !p.is_empty() {
                extra["placeholder"] = json!(p);
            }
            if label == "OMP" {
                extra["allowEmpty"] = json!(true);
                if optional(p) {
                    extra["dismissLabel"] = json!("Skip");
                }
                event["title"].as_str().unwrap_or("Enter a value").into()
            } else if optional(p) {
                extra["allowEmpty"] = json!(true);
                extra["dismissLabel"] = json!("Skip");
                if cached_regex!(r"(?i)\bcomment\b")
                    .is_match(&format!("{}\n{p}", string(&event["title"])))
                {
                    "Optional comment".into()
                } else {
                    "Optional response".into()
                }
            } else {
                event["title"].as_str().unwrap_or("Enter a value").into()
            }
        }
        "editor" => {
            if label == "OMP" {
                extra["allowEmpty"] = json!(true);
                put(&mut extra, "defaultText", event["prefill"].as_str());
            }
            event["title"].as_str().unwrap_or("Edit text").into()
        }
        "confirm" => {
            options = vec![json!({"label":"Yes"}), json!({"label":"No"})];
            [event["title"].as_str(), event["message"].as_str()]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        }
        _ => return None,
    };
    let mut q = json!({"question":title,"header":"Response","options":options,"multiSelect":false});
    q.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let mut request = json!({"id":event["id"],"provider":provider,"name":format!("{label} {method}"),"kind":"question","title":title,"input":{"questions":[q]},"metadata":{"extensionUiMethod":method,"answerHeader":"Response"}});
    if label == "OMP" {
        let metadata = &mut request["metadata"];
        metadata["ompExtensionUi"] = json!(true);
        if method == "select" {
            // OMP's plan review is still a single-choice dialog. Keep its preview
            // and exact answers; only an explicit user action should read the file.
            if event["approval"] == true
                && let Some(path) = event["planFilePath"].as_str()
                && std::path::Path::new(path).is_absolute()
                && !path.contains(char::is_control)
            {
                metadata["planFilePath"] = json!(path);
            }
            // These describe the cursor and markers, not answers. Even a checkbox
            // select returns one exact label; OMP sends a fresh dialog after each toggle.
            for field in [
                "initialIndex",
                "selectionMarker",
                "checkedIndices",
                "markableCount",
                "approval",
            ] {
                if let Some(value) = event.get(field) {
                    metadata[field] = value.clone();
                }
            }
        }
    }
    Some(request)
}
/// OMP's tool approval select (`approvalChoiceLabels`): optional grants (a file,
/// a directory, or a plain "Approve" for another target), "Approve" (or
/// "Approve Once" beside grants), an optional "Approve <subject> for this
/// session", then "Deny". OMP 19.5.1 marks the request with `approval`; before
/// it only the tool's own rows tell an approval from a question.
fn approval(e: &Value, provider: &str, turn: Option<&str>) -> Option<Value> {
    if e["method"] != "select" {
        return None;
    }
    let options = array(&e["options"])
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let (&"Deny", choices) = options.split_last()? else {
        return None;
    };
    let title = e["title"].as_str()?;
    let (line, body) = title.split_once('\n').unwrap_or((title, ""));
    let name = line.trim().strip_prefix("Allow tool: ")?.trim();
    let marked = e["approval"] == true;
    let (choices, session) = match choices.split_last()? {
        (&choice, before)
            if choice
                .strip_prefix("Approve ")
                .and_then(|subject| subject.strip_suffix(" for this session"))
                == Some(name) =>
        {
            (before, Some(choice))
        }
        _ => (choices, None),
    };
    let (&once, grants) = choices.split_last()?;
    // Beside remembered grants a plain "Approve" is one of them, not the per-call answer.
    let expected_once = if grants.is_empty() {
        "Approve"
    } else {
        "Approve Once"
    };
    if once != expected_once
        || !grants.iter().all(|choice| {
            matches!(
                *choice,
                "Approve" | "Always Approve" | "Approve File" | "Always Approve File"
            ) || choice.starts_with("Approve Directory: ")
                || choice.starts_with("Always Approve Directory: ")
        })
    {
        return None;
    }
    // OMP appends a folder listing after the tool's own rows when it offers a
    // directory grant. Use the grant as evidence: a file can itself contain "Folder:".
    let has_folder = grants
        .iter()
        .any(|choice| choice.starts_with("Approve Directory: "));
    let (details, footer) = if has_folder && let Some(i) = body.rfind("\nFolder: ") {
        (&body[..i], &body[i + 1..])
    } else {
        (body, "")
    };
    // Everything OMP wrote about the call, as text.
    let plain = || {
        // Text clients show only the description. A first-line summary can
        // omit the actual operation after a reason, or an entire safety check.
        let text = body.trim();
        let summary = if text.starts_with("Reason:")
            || text.starts_with("Origin:")
            || text.contains("Provider safety checks:")
            || !footer.is_empty()
        {
            text
        } else {
            text.lines().next().unwrap_or_default()
        };
        (
            json!({}),
            json!({"type":"plain_text","label":name,"text":text}),
            summary.to_owned(),
        )
    };
    let (args, detail, description) = match name {
        "bash" => {
            let command = cached_regex!(r"(?s)(?:^|\r?\n)[\t ]*Command:[\t ]?(.*)$")
                .captures(details)
                .and_then(|captures| captures.get(1))
                .map(|command| command.as_str())
                .filter(|command| !command.is_empty());
            match command {
                Some(command) => (
                    json!({"command":command}),
                    json!({"type":"shell","command":command}),
                    body.trim().to_owned(),
                ),
                None if marked => plain(),
                None => return None,
            }
        }
        "edit" => {
            let targets: Vec<&str> = details
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("File:") || l.starts_with("Move:"))
                .collect();
            match targets.as_slice() {
                [row] => match row
                    .strip_prefix("File:")
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                {
                    Some(path) => (
                        json!({"path":path}),
                        json!({"type":"edit","filePath":path}),
                        body.trim().to_owned(),
                    ),
                    None if marked => plain(),
                    None => return None,
                },
                [] if marked => plain(),
                [] => return None,
                // One call can change several files: the request names each of them.
                _ => {
                    let summary = if body.lines().count() == targets.len() {
                        targets.join(", ")
                    } else {
                        body.trim().to_owned()
                    };
                    (
                        json!({}),
                        json!({"type":"plain_text","label":name,"text":body.trim()}),
                        summary,
                    )
                }
            }
        }
        "write" => {
            let rows = || {
                let marker = cached_regex!(
                    r"(?ms)^[\t ]*Path:[^\r\n]*\r?\n.*?(^[\t ]*Content:[\t ]*(?:\r?\n|\z))"
                )
                .captures(details)?
                .get(1)?;
                let header = details[..marker.start()].trim();
                let path = header
                    .lines()
                    .rev()
                    .find_map(|line| line.trim().strip_prefix("Path:"))?
                    .trim();
                (!path.is_empty()).then_some((path, header, &details[marker.end()..]))
            };
            match rows() {
                Some((path, header, content)) => (
                    json!({"path":path}),
                    json!({"type":"write","filePath":path,"content":content}),
                    if footer.is_empty() {
                        header.to_owned()
                    } else {
                        format!("{header}\n{footer}")
                    },
                ),
                None if marked => plain(),
                None => return None,
            }
        }
        _ => plain(),
    };
    // Deny, this call only, then OMP's wider approvals in its own order.
    let mut actions = vec![
        json!({"id":"deny","label":"Deny","behavior":"deny","variant":"danger","intent":"dismiss"}),
        json!({"id":"approve","label":once,"behavior":"allow","variant":"primary"}),
    ];
    for (index, choice) in grants.iter().enumerate() {
        actions.push(json!({"id":format!("approve_grant_{index}"),"label":choice,"behavior":"allow","variant":"secondary"}));
    }
    if let Some(choice) = session {
        actions.push(
            json!({"id":"approve_session","label":choice,"behavior":"allow","variant":"secondary"}),
        );
    }
    let mut metadata = json!({"extensionUiMethod":"select","toolApproval":OMP_TOOL_APPROVAL,
        "toolName":name,"toolArgs":args});
    // Call IDs locate the owning timeline entry, never the dialog to answer.
    // An eval/bash child has no execution row of its own.
    if marked && let Some(id) = first(&[&e["toolCallId"]]) {
        metadata["toolCallId"] = json!(id);
        put(
            &mut metadata,
            "parentToolCallId",
            first(&[&e["parentToolCallId"]]),
        );
        put(&mut metadata, "turnId", turn);
    }
    Some(
        json!({"id":e["id"],"provider":provider,"name":name,"kind":"tool",
        "title":format!("Allow tool: {name}"),"description":description,
        "detail":detail,"actions":actions,"metadata":metadata}),
    )
}
fn valid_rpiv(args: &Value) -> bool {
    let qs = array(&args["questions"]);
    if qs.is_empty() || qs.len() > 4 {
        return false;
    }
    let mut seen = std::collections::HashSet::new();
    qs.iter().all(|q| {
        if !q["question"].is_string()
            || !q["header"].is_string()
            || !seen.insert(string(&q["question"]))
        {
            return false;
        }
        let os = array(&q["options"]);
        let mut labels = std::collections::HashSet::new();
        (2..=4).contains(&os.len())
            && os.iter().all(|o| {
                o["label"].is_string()
                    && o["description"].is_string()
                    && !matches!(string(&o["label"]), "Other" | "Type something." | "Next")
                    && labels.insert(string(&o["label"]))
            })
    })
}
fn rpiv_reply(r: &mut Rpiv, event: &Value) -> Value {
    if r.cancelled {
        return json!({"cancelled":true});
    }
    let Some(q) = r.questions.get(r.index) else {
        return json!({"cancelled":true});
    };
    let Some(answer) = r
        .answers
        .as_ref()
        .and_then(|a| a[string(&q["header"])].as_str())
    else {
        return json!({"cancelled":true});
    };
    if r.custom {
        r.custom = false;
        r.index += 1;
        return json!({"value":answer});
    }
    let options = array(&q["options"]);
    if q["multiSelect"] == true {
        let indices: Option<Vec<usize>> = answer
            .split(", ")
            .map(|s| options.iter().position(|o| o["label"] == s).map(|i| i + 1))
            .collect();
        r.index += 1;
        return json!({"value":indices.map(|v|v.iter().map(usize::to_string).collect::<Vec<_>>().join(",")).unwrap_or_else(||answer.into())});
    }
    if let Some(i) = options.iter().position(|o| o["label"] == answer) {
        r.index += 1;
        return json!({"value":event["options"][i].as_str().map(str::to_owned).unwrap_or_else(||format!("{}. {} — {}",i+1,answer,string(&options[i]["description"]))) });
    }
    r.custom = true;
    json!({"value":event["options"][options.len()].as_str().map(str::to_owned).unwrap_or_else(||format!("{}. Type something.",options.len()+1))})
}
