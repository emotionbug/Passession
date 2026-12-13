use super::{LIMIT, project::Snapshot, tools::Language};
use anyhow::{Context, Result, ensure};
use psess_client::process::ManagedProcess;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader},
    process::ChildStdout,
};
use url::Url;

const FRAME: usize = 3 << 20;
const MALFORMED: &str = "symbols.protocol";
const CLOSED: &str = "symbols.closed";

pub(super) struct Client {
    process: Arc<ManagedProcess>,
    stream: BufReader<ChildStdout>,
    folders: Value,
    settings: Value,
    caps: Value,
    seq: u32,
    bytes: usize,
    frames: usize,
    ready: bool,
    progress: Vec<Value>,
    pub(super) partial: bool,
}

async fn read_frame(stream: &mut (impl AsyncBufRead + Unpin), budget: &mut usize) -> Result<Value> {
    let mut line = Vec::new();
    let mut length = None;
    let mut remaining = 4096;
    loop {
        line.clear();
        let n = (&mut *stream)
            .take(remaining)
            .read_until(b'\n', &mut line)
            .await
            .context(CLOSED)?;
        ensure!(n > 0, CLOSED);
        remaining -= n as u64;
        ensure!(remaining > 0 && line.ends_with(b"\r\n"), MALFORMED);
        if line == b"\r\n" {
            break;
        }
        let (key, value) = std::str::from_utf8(&line)
            .context(MALFORMED)?
            .split_once(':')
            .context(MALFORMED)?;
        if key.eq_ignore_ascii_case("Content-Length") {
            ensure!(
                length.is_none() && value.trim().bytes().all(|c| c.is_ascii_digit()),
                MALFORMED
            );
            length = Some(value.trim().parse::<usize>().context(MALFORMED)?);
        }
    }
    let size = length.context(MALFORMED)?;
    ensure!(size > 0 && size <= FRAME && size <= *budget, LIMIT);
    *budget -= size;
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await.context(CLOSED)?;
    let value: Value = serde_json::from_slice(&body).context(MALFORMED)?;
    ensure!(value["jsonrpc"] == "2.0", MALFORMED);
    Ok(value)
}

fn server_response(
    method: &str,
    id: &Value,
    params: &Value,
    settings: &Value,
    folders: &Value,
) -> Value {
    let result = match method {
        "workspace/configuration" => {
            let Some(items) = params["items"].as_array().filter(|v| v.len() <= 32) else {
                return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"Invalid configuration request"}});
            };
            Value::Array(
                items
                    .iter()
                    .map(|item| {
                        let Some(section) = item["section"].as_str() else {
                            return settings.clone();
                        };
                        section
                            .split('.')
                            .fold(settings, |v, part| &v[part])
                            .clone()
                    })
                    .collect(),
            )
        }
        "workspace/workspaceFolders" => folders.clone(),
        "window/workDoneProgress/create" | "window/showMessageRequest" => Value::Null,
        "workspace/applyEdit" => json!({"applied":false}),
        _ => {
            return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not supported"}});
        }
    };
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

impl Client {
    pub(super) async fn open(snapshot: &Snapshot, uri: &str) -> Result<Self> {
        let tool = &snapshot.plan.tool;
        let root = Url::from_directory_path(&snapshot.root)
            .map_err(|_| anyhow::anyhow!("symbols.snapshot"))?;
        let options = match tool.language {
            Language::Rust => json!({
                "linkedProjects":[snapshot.root.join("rust-project.json")],
                "cargo":{"buildScripts":{"enable":false},"autoreload":false},
                "procMacro":{"enable":false},"checkOnSave":false,"diagnostics":{"enable":false},
                "numThreads":2
            }),
            Language::TypeScript => {
                json!({"disableAutomaticTypingAcquisition":true,"plugins":[],"tsserver":{"path":tool.tsserver(),"useSyntaxServer":"never"}})
            }
            Language::Cpp => json!({}),
        };
        let settings = if tool.language == Language::Rust {
            json!({"rust-analyzer":options})
        } else {
            json!({})
        };
        let folders = json!([{"uri":root,"name":"sources"}]);
        let params = json!({"processId":std::process::id(),"clientInfo":{"name":"PSESS"},
        "rootUri":root,"workspaceFolders":folders,"initializationOptions":options,
        "capabilities":{
            "general":{"positionEncodings":["utf-16"]},
            "experimental":{"serverStatusNotification":true},
            "workspace":{"applyEdit":false,"configuration":true,"workspaceFolders":true},
            "window":{"workDoneProgress":true},
            "textDocument":{"synchronization":{"dynamicRegistration":false},
                "documentSymbol":{"hierarchicalDocumentSymbolSupport":true},
                "definition":{"linkSupport":true},"typeDefinition":{"linkSupport":true},
                "references":{},"hover":{"contentFormat":["plaintext","markdown"]},"callHierarchy":{}}
        }});
        let (process, stdout) =
            ManagedProcess::spawn(tool.command(&snapshot.root, &snapshot.plan.checkout)?)
                .await
                .context("symbols.startFailed")?;
        let mut client = Self {
            process,
            stream: BufReader::new(stdout),
            folders,
            settings,
            caps: Value::Null,
            seq: 0,
            bytes: 16 << 20,
            frames: 2048,
            ready: tool.language != Language::Rust,
            progress: Vec::new(),
            partial: false,
        };
        let mut response = client.request("initialize", params).await?;
        client.caps = response
            .pointer_mut("/result/capabilities")
            .filter(|caps| caps.is_object())
            .context("symbols.initialize")?
            .take();
        ensure!(
            client
                .caps
                .get("positionEncoding")
                .is_none_or(|enc| *enc == "utf-16"),
            "symbols.encoding"
        );
        client
            .send(json!({"jsonrpc":"2.0","method":"initialized","params":{}}))
            .await?;
        client.send(json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"version":1,"languageId":tool.language.id(&snapshot.plan.path),"text":snapshot.source}}})).await?;
        // rust-analyzer acknowledges initialize before loading its crate graph.
        client.settle().await?;
        Ok(client)
    }

    pub(super) fn supports(&self, capability: &str) -> bool {
        self.caps[capability] == true || self.caps[capability].is_object()
    }

    pub(super) async fn settle(&mut self) -> Result<()> {
        while !self.ready || !self.progress.is_empty() {
            ensure!(self.next().await?.is_none(), MALFORMED);
        }
        Ok(())
    }

    async fn send(&self, value: Value) -> Result<()> {
        let body = serde_json::to_vec(&value)?;
        ensure!(body.len() <= FRAME, LIMIT);
        self.process
            .write_bytes(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await
            .context(CLOSED)?;
        self.process.write_bytes(&body).await.context(CLOSED)
    }

    async fn next(&mut self) -> Result<Option<Value>> {
        ensure!(self.frames > 0, LIMIT);
        self.frames -= 1;
        let event = read_frame(&mut self.stream, &mut self.bytes).await?;
        let Some(method) = event["method"].as_str() else {
            return Ok(Some(event));
        };
        let params = &event["params"];
        if let Some(id) = event.get("id") {
            ensure!(
                id.is_number() || id.as_str().is_some_and(|s| s.len() <= 256),
                MALFORMED
            );
            self.send(server_response(
                method,
                id,
                params,
                &self.settings,
                &self.folders,
            ))
            .await?;
        } else if method == "experimental/serverStatus" {
            self.ready = params["quiescent"] == true;
            self.partial |= params["health"] != "ok";
        } else if method == "$/progress" {
            match params["value"]["kind"].as_str() {
                Some("begin") => {
                    ensure!(self.progress.len() < 64, LIMIT);
                    self.progress.push(params["token"].clone());
                }
                Some("end") => self.progress.retain(|t| *t != params["token"]),
                _ => (),
            }
        } else if method == "window/showMessage" && matches!(params["type"].as_u64(), Some(1 | 2)) {
            self.partial = true;
        }
        Ok(None)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params,"id":self.seq}))
            .await?;
        loop {
            if let Some(result) = self.next().await? {
                ensure!(
                    result["id"] == self.seq
                        && (result.get("result").is_some() != result["error"].is_object()),
                    MALFORMED
                );
                return Ok(result);
            }
        }
    }

    pub(super) async fn lookup(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<std::result::Result<Value, &'static str>> {
        let mut reply = self.request(method, params).await?;
        Ok(if reply["error"]["code"] == -32601 {
            Err("unsupported")
        } else if reply["error"].is_object() {
            Err("failed")
        } else {
            Ok(reply["result"].take())
        })
    }

    pub(super) async fn close(mut self) {
        // A server that ignores shutdown must not retain the checkout snapshot.
        let _ = tokio::time::timeout(Duration::from_millis(750), async {
            self.request("shutdown", Value::Null).await?;
            self.send(json!({"jsonrpc":"2.0","method":"exit"})).await?;
            self.process.wait_status().await
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn symbols_frame_limits_apply_before_allocation_and_across_messages() {
        let mut budget = 256;
        for frame in [
            "Content-Length: 3000000000\r\n\r\n",
            "Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            "Content-Length: 4\r\n\r\n{}",
        ] {
            assert!(
                read_frame(&mut frame.as_bytes(), &mut budget)
                    .await
                    .is_err()
            );
        }
        let body = r#"{"jsonrpc":"2.0","result":"한글","id":1}"#;
        let frames = format!("content-length: {}\r\n\r\n{body}", body.len()).repeat(2);
        let mut input = frames.as_bytes();
        budget = body.len();
        assert_eq!(
            read_frame(&mut input, &mut budget).await.unwrap()["result"],
            "한글"
        );
        assert!(read_frame(&mut input, &mut budget).await.is_err());
    }

    #[test]
    fn symbols_denies_edits_and_server_commands() {
        let reply =
            |method| server_response(method, &json!(7), &json!({}), &Value::Null, &Value::Null);
        assert_eq!(reply("workspace/applyEdit")["result"]["applied"], false);
        assert_eq!(reply("workspace/executeCommand")["error"]["code"], -32601);
    }
}
