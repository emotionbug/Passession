use crate::cli::{
    Context, flag, option,
    output::{Format, Output},
    positional, required, string, strings, switch,
};
use anyhow::{Result, anyhow, bail, ensure};
use clap::{ArgAction, ArgMatches, Command};
use paseo_client::{ClientError, DaemonClient};
use paseo_protocol::wire::{Direction, validate_session};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::{self, BufRead, IsTerminal, Read, Write as _};
use std::time::Duration;
const TIMEOUT: Duration = Duration::from_secs(30);
const TERMINALS: &[(&str, &str)] = &[("ID", "id"), ("NAME", "name"), ("CWD", "cwd")];
const REVIEW_REQUEST: &str = "terminal.peer.review.request";
const REVIEW_RESPONSE: &str = "terminal.peer.review.response";
const SCRIPTS: &[(&str, &str)] = &[
    ("NAME", "scriptName"),
    ("TYPE", "type"),
    ("LIFECYCLE", "lifecycle"),
    ("HEALTH", "health"),
    ("PORT", "port"),
    ("PROXY URL", "proxyUrl"),
    ("TERMINAL", "terminalId"),
];
pub fn commands() -> Vec<Command> {
    let terminal = Command::new("terminal")
        .about("Manage terminals")
        .subcommand(
            Command::new("ls")
                .arg(switch("all", "all").conflicts_with_all(["cwd", "agent"]))
                .arg(option("agent", "agent").conflicts_with("cwd"))
                .arg(option("cwd", "cwd")),
        )
        .subcommand(
            Command::new("create")
                .arg(option("agent", "agent").conflicts_with("cwd"))
                .arg(option("cwd", "cwd"))
                .arg(option("name", "name")),
        )
        .subcommand(Command::new("kill").arg(positional("terminal-id", true)))
        .subcommand(
            Command::new("review")
                .about("List pending remote terminal requests, or review one exact request")
                .arg(positional("review-id", false).value_name("ID")),
        )
        .subcommand(
            Command::new("capture")
                .arg(positional("terminal-id", true))
                .arg(option("start", "start").allow_hyphen_values(true))
                .arg(option("end", "end").allow_hyphen_values(true))
                .arg(switch("scrollback", "scrollback").short('S'))
                .arg(switch("ansi", "ansi")),
        )
        .subcommand(
            Command::new("send-keys")
                .arg(positional("terminal-id", true))
                .arg(
                    positional("keys", true)
                        .num_args(1..)
                        .action(ArgAction::Append),
                )
                .arg(switch("literal", "literal").short('l')),
        );
    let mut script = Command::new("script").about("Manage configured directory scripts");
    for action in ["ls", "start", "stop"] {
        let mut child = Command::new(action)
            .arg(option("cwd", "cwd"))
            .arg(option("agent", "agent").conflicts_with("cwd"));
        if action != "ls" {
            child = child.arg(positional("name", true));
        }
        script = script.subcommand(child);
    }
    vec![terminal, script]
}
pub async fn execute(path: &[&str], m: &ArgMatches, context: &Context) -> Result<Option<Output>> {
    if path.len() != 2 || !matches!(path[0], "terminal" | "script") {
        return Ok(None);
    }
    if path == ["terminal", "review"] {
        return terminal_review(m, context).await.map(Some).map_err(|error| {
            let message = serde_json::to_string(&error.to_string()).expect("string serializes");
            anyhow!("Terminal review: {}", review_ascii_json(message))
        });
    }
    let client = context.connect().await?;
    let result = if path[0] == "terminal" {
        terminal(path[1], m, &client, context).await
    } else {
        script(path[1], m, &client, context).await
    };
    client.close().await;
    result.map(Some)
}
async fn request(
    client: &DaemonClient,
    message: Value,
    response: &str,
    context: &Context,
) -> Result<Value> {
    client
        .request_cancellable(message, response, TIMEOUT, context.cancel.clone())
        .await
}

async fn terminal_review(m: &ArgMatches, context: &Context) -> Result<Output> {
    let id = string(m, "review-id");
    if let Some(id) = id {
        ensure!(
            context.output.format == Format::Table && !context.output.quiet,
            "A review decision requires normal interactive output."
        );
        ensure_review_terminal()?;
        ensure!(
            uuid::Uuid::parse_str(id).is_ok(),
            "Supply the full review ID."
        );
    }
    let client = crate::client::connect_local_owner(
        crate::client::ConnectOptions::new(context.target.clone()),
        context.cancel.clone(),
    )
    .await?;
    let result = review_with_client(id, &client, context).await;
    client.close().await;
    result
}

async fn review_with_client(
    id: Option<&str>,
    client: &DaemonClient,
    context: &Context,
) -> Result<Output> {
    client.require_feature(
        "peerTerminalReview",
        "Update the local daemon to review remote terminal requests.",
    )?;
    let listing = review_request(client, context, json!({"type": REVIEW_REQUEST})).await?;
    let pending = listing["pending"]
        .as_array()
        .ok_or_else(|| anyhow!("Invalid pending review response."))?;
    let Some(id) = id else {
        return review_listing(pending);
    };
    let mut matches = pending.iter().filter(|row| row["id"] == id);
    let entry = matches
        .next()
        .ok_or_else(|| anyhow!("This review is no longer pending or the ID does not match."))?;
    ensure!(matches.next().is_none(), "Duplicate pending review ID.");
    let decision = prompt_review(render_review(entry)?, client, context).await?;
    let result = review_request(
        client,
        context,
        json!({"type": REVIEW_REQUEST, "id": id, "decision": decision}),
    )
    .await?;
    ensure!(result["accepted"] == true, "Invalid review decision response.");
    let message = if decision == "approve" {
        "Approved this request."
    } else {
        "Denied this request."
    };
    Ok(Output::new(json!({"id": id, "decision": decision, "accepted": true})).human(message))
}

async fn review_request(
    client: &DaemonClient,
    context: &Context,
    message: Value,
) -> Result<Value> {
    let payload = request(client, message, REVIEW_RESPONSE, context).await?;
    let mut response = Value::Object(serde_json::Map::from_iter([
        ("type".into(), REVIEW_RESPONSE.into()),
        ("payload".into(), payload),
    ]));
    validate_session(&response, Direction::Outbound)?;
    Ok(response["payload"]["result"].take())
}

fn review_listing(pending: &[Value]) -> Result<Output> {
    let rows = pending
        .iter()
        .map(|row| {
            let id = row["id"]
                .as_str()
                .ok_or_else(|| anyhow!("Invalid pending review ID."))?;
            ensure!(uuid::Uuid::parse_str(id).is_ok(), "Invalid pending review ID.");
            Ok(json!({
                "id": id,
                "source": review_ascii_json(serde_json::to_string(&row["source"])?),
                "kind": row["action"]["kind"],
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    if rows.is_empty() {
        return Ok(Output::new(json!(rows)).human("No pending remote terminal requests."));
    }
    Ok(Output::new(json!(rows)).columns(&[("ID", "id"), ("SOURCE", "source"), ("ACTION", "kind")]))
}

fn render_review(entry: &Value) -> Result<String> {
    let action = &entry["action"];
    let defaults = match action["kind"].as_str() {
        Some("run_command") if action.get("timeoutSeconds").is_none() => {
            "Default timeout: 30 seconds.\n"
        }
        Some("send_terminal_keys") if action.get("literal").is_none() => {
            "Default literal: false.\n"
        }
        _ => "",
    };
    Ok(format!(
        "Request ID: {}\nSource: {}\nExact action (JSON-escaped; \\n denotes a newline in a string):\n{}\n{defaults}",
        review_ascii_json(serde_json::to_string(&entry["id"])?),
        review_ascii_json(serde_json::to_string(&entry["source"])?),
        review_ascii_json(serde_json::to_string_pretty(action)?),
    ))
}

fn review_ascii_json(json: String) -> String {
    if json.bytes().all(|byte| byte < 127) {
        return json;
    }
    // JSON handles C0 controls; escape DEL and non-ASCII as well so bidi, NEL,
    // invisible Unicode, and terminal C1 controls cannot affect the review.
    let mut escaped = String::with_capacity(json.len());
    for unit in json.encode_utf16() {
        if unit < 127 {
            escaped.push(char::from(unit as u8));
        } else {
            write!(escaped, "\\u{unit:04x}").expect("writing to String succeeds");
        }
    }
    escaped
}

fn ensure_review_terminal() -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "A review decision requires an interactive terminal; redirected input or output is not allowed."
    );
    #[cfg(unix)]
    {
        let foreground = unsafe {
            let group = libc::getpgrp();
            libc::tcgetpgrp(libc::STDIN_FILENO) == group
                && libc::tcgetpgrp(libc::STDOUT_FILENO) == group
        };
        ensure!(foreground, "Run the review in your foreground terminal.");
    }
    Ok(())
}

fn flush_review_input() -> io::Result<()> {
    // Discard typeahead entered before the exact request was displayed.
    #[cfg(unix)]
    let flushed = unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) == 0 };
    #[cfg(windows)]
    let flushed = unsafe {
        use windows_sys::Win32::System::Console::{
            FlushConsoleInputBuffer, GetStdHandle, STD_INPUT_HANDLE,
        };
        FlushConsoleInputBuffer(GetStdHandle(STD_INPUT_HANDLE)) != 0
    };
    if flushed {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

async fn prompt_review(
    detail: String,
    client: &DaemonClient,
    context: &Context,
) -> Result<&'static str> {
    // A blocking stdin read on the async runtime would prevent shutdown on Ctrl-C.
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("paseo-terminal-review".into())
        .spawn(move || {
            let _ = send.send(read_review_decision(&detail));
        })?;
    let disconnected = client.cancellation();
    tokio::select! {
        biased;
        _ = context.cancel.cancelled() => bail!("Review cancelled without a decision."),
        _ = disconnected.cancelled() => bail!("Daemon disconnected without a decision."),
        result = receive => result?,
    }
}

fn read_review_decision(detail: &str) -> Result<&'static str> {
    ensure_review_terminal()?;
    {
        let mut output = io::stdout().lock();
        output.write_all(detail.as_bytes())?;
        output.flush()?;
        flush_review_input()?;
        write!(output, "Approve this exact action? Type yes to approve or no to deny: ")?;
        output.flush()?;
    }
    let mut answer = Vec::with_capacity(6);
    io::stdin().lock().take(6).read_until(b'\n', &mut answer)?;
    review_decision(&answer)
}

fn review_decision(line: &[u8]) -> Result<&'static str> {
    match line {
        b"yes\n" | b"yes\r\n" => Ok("approve"),
        b"no\n" | b"no\r\n" => Ok("deny"),
        _ => bail!("No decision submitted. Type exactly yes or no at the prompt."),
    }
}

fn project_terminal(value: &Value) -> Result<Value> {
    for key in ["id", "cwd", "name"] {
        ensure!(value[key].is_string(), "Invalid terminal metadata: {key}");
    }
    Ok(json!({"id":value["id"],"cwd":value["cwd"],"name":value["name"]}))
}
async fn terminal(
    action: &str,
    m: &ArgMatches,
    client: &DaemonClient,
    context: &Context,
) -> Result<Output> {
    client.require_feature(
        "workspaceTerminals",
        "Update the host to use terminals through the SDK.",
    )?;
    if action == "ls" {
        let mut message = json!({"type":"list_terminals_request"});
        if let Some(id) = string(m, "agent") {
            let agent = session(client, context, id).await?;
            message["workspaceId"] = agent["workspaceId"].clone();
        } else if !flag(m, "all") {
            message["cwd"] = string(m, "cwd")
                .map(str::to_owned)
                .unwrap_or(std::env::current_dir()?.to_string_lossy().into_owned())
                .into();
        }
        let result = request(client, message, "list_terminals_response", context).await?;
        let rows = result["terminals"]
            .as_array()
            .ok_or_else(|| anyhow!("Invalid terminal listing"))?
            .iter()
            .map(project_terminal)
            .collect::<Result<Vec<_>>>()?;
        return Ok(terminal_output(json!(rows)));
    }
    if action == "create" {
        let (workspace, directory) = directory_owner(m, client, context).await?;
        let mut message =
            json!({"type":"create_terminal_request","workspaceId":workspace,"cwd":directory});
        if let Some(name) = string(m, "name") {
            message["name"] = name.into();
        }
        let result = request(client, message, "create_terminal_response", context).await?;
        return Ok(terminal_output(project_terminal(&result["terminal"])?));
    }
    let selector = required(m, "terminal-id")?;
    let rows = request(
        client,
        json!({"type":"list_terminals_request"}),
        "list_terminals_response",
        context,
    )
    .await?;
    let id=resolve_terminal(selector,rows["terminals"].as_array().ok_or_else(||anyhow!("Invalid terminal list"))?).ok_or_else(||ClientError::new("TERMINAL_NOT_FOUND",format!("No terminal found matching: {selector}. Use `paseo terminal ls --all` to list available terminals.")))?;
    match action {
        "kill" => {
            let result = request(
                client,
                json!({"type":"kill_terminal_request","terminalId":id}),
                "kill_terminal_response",
                context,
            )
            .await?;
            ensure!(result["success"] == true, "Failed to kill terminal {id}");
            Ok(Output::new(json!({"terminalId":id,"success":true}))
                .table_data(
                    json!({"terminalId":id.chars().take(8).collect::<String>(),"success":true}),
                )
                .id("terminalId")
                .columns(&[("ID", "terminalId"), ("SUCCESS", "success")])
                .widths(&[8, 8]))
        }
        "capture" => {
            let mut message = json!({"type":"capture_terminal_request","terminalId":id,"stripAnsi":!flag(m,"ansi")});
            if flag(m, "scrollback") {
                message["start"] = 0.into();
            } else if let Some(value) = string(m, "start") {
                message["start"] = parse_line(value, "--start")?.into();
            }
            if let Some(value) = string(m, "end") {
                message["end"] = parse_line(value, "--end")?.into();
            }
            let result = request(client, message, "capture_terminal_response", context).await?;
            let lines = result["lines"]
                .as_array()
                .ok_or_else(|| anyhow!("Invalid terminal capture"))?;
            let text = lines
                .iter()
                .map(|line| {
                    line.as_str()
                        .ok_or_else(|| anyhow!("Invalid terminal capture line"))
                })
                .collect::<Result<Vec<_>>>()?
                .join("\n");
            Ok(Output::new(json!({"terminalId":result["terminalId"],"lines":lines,"totalLines":result["totalLines"]})).human(text))
        }
        "send-keys" => {
            let keys = strings(m, "keys");
            let data = if flag(m, "literal") {
                keys.join("")
            } else {
                keys.iter().map(|key| key_token(key)).collect::<String>()
            };
            let count = data.encode_utf16().count();
            client.send(json!({"type":"terminal_input","terminalId":id,"message":{"type":"input","data":data}})).await?;
            client.flush().await?;
            Ok(Output::new(json!({"terminalId":id,"keysSent":count})).human(""))
        }
        _ => bail!("Unknown terminal command {action}"),
    }
}
fn resolve_terminal<'a>(selector: &str, rows: &'a [Value]) -> Option<&'a str> {
    if selector.is_empty() {
        return None;
    }
    if let Some(row) = rows.iter().find(|r| r["id"] == selector) {
        return row["id"].as_str();
    }
    let query = selector.to_lowercase();
    let prefix: Vec<_> = rows
        .iter()
        .filter(|r| {
            r["id"]
                .as_str()
                .is_some_and(|id| id.to_lowercase().starts_with(&query))
        })
        .collect();
    if prefix.len() == 1 {
        return prefix[0]["id"].as_str();
    }
    if prefix.len() > 1 {
        return None;
    }
    let exact: Vec<_> = rows
        .iter()
        .filter(|r| {
            r["name"]
                .as_str()
                .is_some_and(|s| s.to_lowercase() == query)
        })
        .collect();
    if exact.len() == 1 {
        return exact[0]["id"].as_str();
    }
    let partial: Vec<_> = rows
        .iter()
        .filter(|r| {
            r["name"]
                .as_str()
                .is_some_and(|s| s.to_lowercase().contains(&query))
        })
        .collect();
    if partial.len() == 1 {
        partial[0]["id"].as_str()
    } else {
        None
    }
}
fn parse_line(value: &str, flag: &str) -> Result<i64> {
    let value = value.trim_start();
    let digits = value
        .strip_prefix('-')
        .or_else(|| value.strip_prefix('+'))
        .unwrap_or(value)
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    ensure!(digits > 0, "Invalid {flag} value: {value}");
    let end = digits + usize::from(value.starts_with(['-', '+']));
    value[..end].parse().map_err(Into::into)
}
fn key_token(key: &str) -> &str {
    match key {
        "Enter" => "\r",
        "Tab" => "\t",
        "Escape" => "\u{1b}",
        "Space" => " ",
        "BSpace" => "\u{7f}",
        "C-c" => "\u{3}",
        "C-d" => "\u{4}",
        "C-z" => "\u{1a}",
        "C-l" => "\u{c}",
        "C-a" => "\u{1}",
        "C-e" => "\u{5}",
        _ => key,
    }
}
async fn script(
    action: &str,
    m: &ArgMatches,
    client: &DaemonClient,
    context: &Context,
) -> Result<Output> {
    client.require_feature(
        "workspaceScriptManagement",
        "Update the host to use script management.",
    )?;
    let (workspace, _) = directory_owner(m, client, context).await?;
    let (kind, response) = match action {
        "ls" => (
            "workspace.script.list.request",
            "workspace.script.list.response",
        ),
        "start" => (
            "workspace.script.start.request",
            "workspace.script.start.response",
        ),
        "stop" => (
            "workspace.script.stop.request",
            "workspace.script.stop.response",
        ),
        _ => bail!("Unknown script command {action}"),
    };
    let mut message = json!({"type":kind,"workspaceId":workspace});
    if action != "ls" {
        message["scriptName"] = required(m, "name")?.into();
    }
    let result = request(client, message, response, context).await?;
    let data = if action == "ls" {
        result.get("scripts").cloned().unwrap_or(json!([]))
    } else {
        ensure!(
            result["script"].is_object(),
            "Script did not return status metadata"
        );
        result["script"].clone()
    };
    Ok(script_output(data))
}
fn terminal_output(data: Value) -> Output {
    let mut table = data.clone();
    let shorten = |row: &mut Value| {
        if let Some(id) = row["id"].as_str() {
            row["id"] = id.chars().take(8).collect::<String>().into();
        }
    };
    if let Some(rows) = table.as_array_mut() {
        for row in rows {
            shorten(row);
        }
    } else {
        shorten(&mut table);
    }
    Output::new(data)
        .table_data(table)
        .columns(TERMINALS)
        .widths(&[8, 24, 48])
}
fn script_output(data: Value) -> Output {
    let mut table = data.clone();
    let defaults = |row: &mut Value| {
        for key in ["health", "port", "proxyUrl", "terminalId"] {
            if row[key].is_null() {
                row[key] = "-".into();
            }
        }
    };
    if let Some(rows) = table.as_array_mut() {
        for row in rows {
            defaults(row);
        }
    } else {
        defaults(&mut table);
    }
    Output::new(data)
        .table_data(table)
        .id("scriptName")
        .columns(SCRIPTS)
        .widths(&[20, 9, 10, 10, 7, 42, 12])
}

async fn session(client: &DaemonClient, context: &Context, id: &str) -> Result<Value> {
    let response = request(
        client,
        json!({"type":"fetch_agent_request","agentId":id}),
        "fetch_agent_response",
        context,
    )
    .await?;
    let agent = &response["agent"];
    ensure!(
        agent["cwd"].is_string() && agent["workspaceId"].is_string(),
        "Agent not found: {id}"
    );
    Ok(agent.clone())
}

async fn directory_owner(
    m: &ArgMatches,
    client: &DaemonClient,
    context: &Context,
) -> Result<(String, String)> {
    let ambient = std::env::var("PASEO_AGENT_ID").ok();
    if let Some(id) = string(m, "agent").or_else(|| {
        string(m, "cwd")
            .is_none()
            .then_some(ambient.as_deref())
            .flatten()
    }) {
        let agent = session(client, context, id).await?;
        return Ok((
            agent["workspaceId"].as_str().unwrap().to_owned(),
            agent["cwd"].as_str().unwrap().to_owned(),
        ));
    }
    let cwd = string(m, "cwd")
        .map(str::to_owned)
        .unwrap_or(std::env::current_dir()?.to_string_lossy().into_owned());
    let opened = request(
        client,
        json!({"type":"open_project_request","cwd":cwd}),
        "open_project_response",
        context,
    )
    .await?;
    let owner = opened["workspace"]["id"]
        .as_str()
        .ok_or_else(|| anyhow!("Unable to open directory {cwd}"))?;
    Ok((owner.to_owned(), cwd))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn review_command_has_no_approval_flag_or_implicit_target() {
        let command = commands().remove(0);
        let listing = command.clone().try_get_matches_from(["terminal", "review"]).unwrap();
        assert!(string(listing.subcommand_matches("review").unwrap(), "review-id").is_none());
        let decision = command.clone().try_get_matches_from(["terminal", "review", "id"]).unwrap();
        assert_eq!(string(decision.subcommand_matches("review").unwrap(), "review-id"), Some("id"));
        assert!(command.clone().try_get_matches_from(["terminal", "review", "id", "--yes"]).is_err());
        assert!(command.try_get_matches_from(["terminal", "review", "id", "approve"]).is_err());
    }

    #[test]
    fn review_rejects_empty_or_nonexplicit_decisions() {
        assert_eq!(review_decision(b"yes\n").unwrap(), "approve");
        assert_eq!(review_decision(b"no\r\n").unwrap(), "deny");
        for answer in [b"".as_slice(), b"\n", b"yes", b"y\n", b" yes\n", b"yes \n", b"yes\x1b\n"] {
            assert!(review_decision(answer).is_err());
        }
    }

    #[test]
    fn review_renders_the_entire_action_as_safe_lossless_json() {
        let hostile = "\u{1b}]0;title\u{7}\u{7f}\u{85}\u{202e}\u{2028}💻\n\\n\r\tEND  ";
        for action in [
            json!({"kind":"run_command", "cwd":hostile, "command":hostile}),
            json!({"kind":"create_terminal", "cwd":hostile, "name":hostile}),
            json!({"kind":"send_terminal_keys", "terminalId":hostile, "keys":hostile, "literal":true}),
            json!({"kind":"kill_terminal", "terminalId":hostile}),
        ] {
            let encoded = review_ascii_json(serde_json::to_string_pretty(&action).unwrap());
            assert_eq!(serde_json::from_str::<Value>(&encoded).unwrap(), action);
            let entry = json!({"id":"f5d35f2a-240f-4377-b9d2-2776f33fc88a","source":hostile,"action":action});
            let rendered = render_review(&entry).unwrap();
            assert!(rendered.contains(&encoded));
            assert!(rendered.contains(r"\u001b"));
            assert!(rendered.contains(r"\u202e"));
            assert!(rendered.bytes().all(|byte| byte == b'\n' || (32..127).contains(&byte)));
            let listed = review_listing(&[entry]).unwrap();
            for format in [Format::Table, Format::Json, Format::Yaml] {
                let rendered = listed.render(&crate::cli::output::OutputOptions {
                    format,
                    ..Default::default()
                }).unwrap();
                assert!(rendered.bytes().all(|byte| byte == b'\n' || (32..127).contains(&byte)));
            }
        }
    }

    #[test]
    fn ambiguous_terminal_prefix_does_not_fall_back_to_title() {
        let rows = vec![
            json!({"id":"abc1","name":"abc"}),
            json!({"id":"abc2","name":"second"}),
        ];
        assert_eq!(resolve_terminal("abc", &rows), None);
        assert_eq!(resolve_terminal("abc1", &rows), Some("abc1"));
    }
    #[test]
    fn terminal_key_semantics_keep_unknown_tokens_literal() {
        assert_eq!(key_token("Enter"), "\r");
        assert_eq!(key_token("C-c"), "\u{3}");
        assert_eq!(key_token("C-x"), "C-x");
    }
}
