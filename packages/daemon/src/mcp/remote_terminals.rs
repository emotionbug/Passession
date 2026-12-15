use super::{payload_error, request, require_feature};
use crate::{
    files::peer,
    mcp::workspace_tools::{TerminalFilter, resolve_scoped_cwd, terminal_summary},
    state::AppState,
    transport::hosts::HostClient,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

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
        "create_terminal" | "kill_terminal" | "send_terminal_keys" => {
            require_perform(client)?;
            let fields: &[&str] = match name {
                "create_terminal" => {
                    super::required(input, "cwd")?;
                    &["cwd", "name"]
                }
                "kill_terminal" => &["terminalId"],
                _ => &["terminalId", "keys", "literal"],
            };
            perform(client, name, fields, input).await
        }
        _ => anyhow::bail!("Unknown peer terminal operation: {name}"),
    }
}

fn require_perform(client: &HostClient) -> Result<()> {
    require_feature(
        client,
        "peerTerminalReview",
        "Update the destination daemon to support remote terminal operations. No command was sent.",
    )
}

// Send only known action fields; never relay file paths as shell text or replay on errors.
async fn perform(client: &HostClient, kind: &str, fields: &[&str], input: &Value) -> Result<Value> {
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
    ensure!(value.is_object(), "No terminal result from destination");
    Ok(value)
}

#[derive(Debug, thiserror::Error)]
#[error("{stage}: {source:#}")]
pub(super) struct PartialRun {
    stage: String,
    pub(super) completed: Value,
    source: anyhow::Error,
}

pub(super) async fn run_command(
    app: &Arc<AppState>,
    caller: Option<&str>,
    client: &HostClient,
    input: &Value,
) -> Result<Value> {
    let cwd = super::required(input, "cwd")?;
    let command = input.get("command").is_some();
    let run = || {
        perform(
            client,
            "run_command",
            &["cwd", "command", "timeoutSeconds"],
            input,
        )
    };
    if command {
        require_perform(client)?;
    }
    let uploads = input["uploads"].as_array();
    let downloads = input["downloads"].as_array();
    if uploads.is_none() && downloads.is_none() {
        return run().await;
    }
    require_feature(
        client,
        "peerFileTransfer",
        "Update the destination daemon to transfer files. No files or command were sent.",
    )?;
    let root = match caller {
        Some(id) => Some(resolve_scoped_cwd(app, Some(id), None).await?),
        None => None,
    };
    let mut completed = json!({});
    if let Some(files) = uploads {
        Transfer::Upload
            .copy(client, root.as_deref(), cwd, files, &mut completed)
            .await?;
    }
    if command {
        let mut output = run().await.map_err(|source| PartialRun {
            stage: "command".into(),
            completed: completed.take(),
            source,
        })?;
        if let Some(sent) = completed.get_mut("uploads") {
            output["uploads"] = sent.take();
        }
        completed = output;
    }
    if let Some(files) = downloads {
        // A failed command may have left a stale or truncated output on the peer.
        if command && (completed["exitCode"] != 0 || completed["timedOut"] != false) {
            completed["downloadsSkipped"] = json!(true);
            completed["downloads"] = json!([]);
            return Ok(completed);
        }
        Transfer::Download
            .copy(client, root.as_deref(), cwd, files, &mut completed)
            .await?;
    }
    Ok(completed)
}

enum Transfer {
    Upload,
    Download,
}

impl Transfer {
    async fn copy(
        self,
        client: &HostClient,
        root: Option<&Path>,
        cwd: &str,
        files: &[Value],
        completed: &mut Value,
    ) -> Result<()> {
        let field = match self {
            Self::Upload => "uploads",
            Self::Download => "downloads",
        };
        let mut receipts = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            match self.copy_one(client, root, cwd, file).await {
                Ok(receipt) => receipts.push(receipt),
                Err(source) => {
                    completed[field] = Value::Array(receipts);
                    return Err(PartialRun {
                        stage: format!("{field}[{index}]"),
                        completed: completed.take(),
                        source,
                    }
                    .into());
                }
            }
        }
        completed[field] = Value::Array(receipts);
        Ok(())
    }

    async fn copy_one(
        &self,
        client: &HostClient,
        root: Option<&Path>,
        cwd: &str,
        file: &Value,
    ) -> Result<Value> {
        let local = super::required(file, "localPath")?;
        let remote = super::required(file, "remotePath")?;
        let overwrite = file["overwrite"] == true;
        let path = peer::resolve(root, local).await?;
        let size = match self {
            Self::Upload => {
                let (source, size) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let source = peer::open(&path)?;
                    let metadata = source.metadata()?;
                    ensure!(metadata.is_file(), "Expected a regular file");
                    let size = metadata.len();
                    ensure!(
                        size <= psess_protocol::FILE_UPLOAD_MAX_BYTES,
                        "File exceeds 1 GiB"
                    );
                    Ok((tokio::fs::File::from_std(source), size))
                })
                .await??;
                client
                    .upload_peer_file(cwd, remote, overwrite, source, size)
                    .await?;
                size
            }
            Self::Download => {
                let (mut output, destination) = peer::Destination::prepare(path, overwrite).await?;
                let received = client.download_peer_file(cwd, remote, &mut output).await;
                // Finish pending writes and close the handle before renaming on Windows.
                drop(output.into_std().await);
                let size = received?;
                destination.persist().await?;
                size
            }
        };
        Ok(json!({"localPath":local,"remotePath":remote,"size":size}))
    }
}
