use super::{payload_error, request, require_feature};
use crate::{
    mcp::workspace_tools::{TerminalFilter, terminal_summary},
    transport::hosts::HostClient,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(super) async fn execute(client: &HostClient, name: &str, input: &Value) -> Result<Value> {
    match name {
        "list_terminals" => {
            require_feature(
                client,
                "workspaceTerminals",
                "The destination does not support terminal listing.",
            )?;
            let all = input["all"] == true;
            let cwd = input.get("cwd").and_then(Value::as_str);
            ensure!(
                all != cwd.is_some(),
                "For a peer choose either an absolute destination cwd or all:true"
            );
            let mut message = json!({"type":"list_terminals_request"});
            if let Some(cwd) = cwd {
                // Validate spelling for either destination OS without resolving against the origin.
                let p = cwd.as_bytes();
                ensure!(
                    cwd.starts_with('/')
                        || cwd.starts_with(r"\\")
                        || (p.len() >= 3
                            && p[0].is_ascii_alphabetic()
                            && p[1] == b':'
                            && matches!(p[2], b'/' | b'\\')),
                    "Expected an absolute destination cwd"
                );
                message["cwd"] = json!(cwd);
            }
            let response = request(client, message, "list_terminals_response").await?;
            payload_error(&response)?;
            let terminals = response["terminals"]
                .as_array()
                .context("Missing destination terminals")?;
            Ok(json!({"terminals":terminals.iter().map(terminal_summary).collect::<Vec<_>>() }))
        }
        "capture_terminal" => {
            require_feature(
                client,
                "workspaceTerminals",
                "The destination does not support terminal capture.",
            )?;
            let filter = TerminalFilter::parse(input)?;
            let id = super::required(input, "terminalId")?;
            let mut message = json!({"type":"capture_terminal_request","terminalId":id,"stripAnsi":input["stripAnsi"]});
            for key in ["start", "end"] {
                if key == "start" && input["scrollback"] == true {
                    message[key] = json!(0);
                } else if let Some(v) = input.get(key) {
                    let n = v.as_f64().context("Expected a row index")?;
                    ensure!(
                        n.fract() == 0. && n.abs() <= 9_007_199_254_740_991.,
                        "Remote {key} must be a safe integer row index"
                    );
                    message[key] = json!(n as i64);
                }
            }
            let start = message["start"].as_f64();
            let mut p = request(client, message, "capture_terminal_response").await?;
            payload_error(&p)?;
            ensure!(
                p["terminalId"] == id,
                "Destination returned another terminal's capture"
            );
            let total = p["totalLines"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .context("Missing destination row count")?;
            // Legacy destinations return zero rows/count on a missing or unreadable PTY. A live screen has at least one physical row.
            ensure!(
                total != 0,
                "Terminal {id} was not found or could not be read on the destination"
            );
            if let Some(filter) = filter {
                let lines = serde_json::from_value(p["lines"].take())?;
                Ok(filter.capture(id, lines, total, start))
            } else {
                p.as_object_mut().unwrap().remove("requestId");
                Ok(p)
            }
        }
        "create_terminal" | "kill_terminal" | "send_terminal_keys" | "run_remote_command" => {
            require_feature(
                client,
                "peerTerminalReview",
                "Update the destination daemon to support reviewed terminal operations. No command was sent.",
            )?;
            let (kind, fields): (&str, &[&str]) = match name {
                "create_terminal" => (name, &["cwd", "name"]),
                "kill_terminal" => (name, &["terminalId"]),
                "send_terminal_keys" => (name, &["terminalId", "keys", "literal"]),
                _ => ("run_command", &["cwd", "command", "timeoutSeconds"]),
            };
            if matches!(kind, "create_terminal" | "run_command") {
                super::required(input, "cwd")?;
            }
            // Construct only the reviewed action; never relay caller-supplied RPCs or replay on errors.
            let mut action = json!({"kind":kind});
            for &field in fields {
                if let Some(v) = input.get(field) {
                    action[field] = v.clone();
                }
            }
            let mut p = request(
                client,
                json!({"type":"terminal.peer.perform.request", "action":action}),
                "terminal.peer.perform.response",
            )
            .await?;
            payload_error(&p)?;
            let value = p["result"].take();
            ensure!(
                value.is_object(),
                "No reviewed terminal result from destination"
            );
            Ok(value)
        }
        _ => anyhow::bail!("Unknown peer terminal operation: {name}"),
    }
}
