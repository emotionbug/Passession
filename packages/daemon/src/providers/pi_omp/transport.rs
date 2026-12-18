use crate::providers::jsonl::{LineError, LineReader};
use anyhow::{Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use psess_client::process::{CommandSpec, ManagedProcess, WriteError};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_REASSEMBLED: usize = 64 * 1024 * 1024;
const MAX_FRAME: usize = 1024 * 1024;
/// After exit, stdout may stay open through a descendant. Frames already written
/// still precede process_exit, but an inherited pipe cannot postpone it forever.
const STDOUT_DRAIN_GRACE: Duration = Duration::from_secs(2);
struct Assembly {
    id: String,
    count: usize,
    length: usize,
    index: usize,
    bytes: Vec<u8>,
}
#[derive(Default)]
struct Decoder {
    assembly: Option<Assembly>,
}
impl Decoder {
    fn decode(&mut self, line: &[u8]) -> Result<Option<Value>> {
        let frame: Value = serde_json::from_slice(line)?;
        if !frame.is_object() {
            return Ok(None);
        }
        if frame["type"] != "rpc_chunk" {
            return Ok(Some(frame));
        }
        let result = self.chunk(&frame);
        if result.is_err() {
            self.assembly = None;
        }
        result
    }
    fn chunk(&mut self, frame: &Value) -> Result<Option<Value>> {
        let id = frame["chunkId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 128)
            .ok_or_else(|| anyhow!("invalid-chunk"))?;
        let index = frame["index"]
            .as_u64()
            .ok_or_else(|| anyhow!("invalid-chunk"))? as usize;
        let count = frame["count"]
            .as_u64()
            .ok_or_else(|| anyhow!("invalid-chunk"))? as usize;
        let length = frame["byteLength"]
            .as_u64()
            .ok_or_else(|| anyhow!("invalid-chunk"))? as usize;
        let data = frame["data"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 349528)
            .ok_or_else(|| anyhow!("invalid-base64"))?;
        if !(2..=256).contains(&count)
            || index >= count
            || !(MAX_FRAME..=MAX_REASSEMBLED).contains(&length)
        {
            bail!("invalid-chunk");
        }
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| anyhow!("invalid-base64"))?;
        if bytes.len() > 256 * 1024 {
            bail!("invalid-base64");
        }
        if self.assembly.is_none() {
            if index != 0 {
                bail!("out-of-order-chunk");
            }
            self.assembly = Some(Assembly {
                id: id.into(),
                count,
                length,
                index: 0,
                bytes: Vec::new(),
            });
        }
        let assembly = self.assembly.as_mut().unwrap();
        if assembly.id != id
            || assembly.count != count
            || assembly.length != length
            || assembly.index != index
        {
            bail!("out-of-order-chunk");
        }
        if assembly.bytes.len() + bytes.len() > length {
            bail!("chunk-length-mismatch");
        }
        assembly.bytes.extend(bytes);
        assembly.index += 1;
        if assembly.index != count {
            return Ok(None);
        }
        let assembly = self.assembly.take().unwrap();
        if assembly.bytes.len() != length {
            bail!("chunk-length-mismatch");
        }
        let frame: Value = serde_json::from_slice(&assembly.bytes)
            .map_err(|_| anyhow!("invalid-chunk-payload"))?;
        if !frame.is_object() {
            bail!("invalid-chunk-payload");
        }
        Ok(Some(frame))
    }
}

#[derive(Debug)]
pub struct CommandError(pub String);
impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CommandError {}

#[derive(Clone, Debug, thiserror::Error)]
#[error("OMP: {detail}. Select an available model to continue this same session.")]
pub(crate) struct SavedModelUnavailable {
    pub(super) detail: String,
}

#[derive(Clone)]
enum StartupError {
    SavedModel(SavedModelUnavailable),
    Transport(String),
}

/// Transport failure evidence, not a provider acceptance/rejection. Once stdin
/// I/O starts, retrying a mutation can execute it twice even if no ACK arrived.
#[derive(Debug, thiserror::Error)]
#[error("JSONL request {request_id} failed (may_have_been_sent={may_have_been_sent}): {source}")]
pub struct RequestError {
    pub request_id: String,
    pub may_have_been_sent: bool,
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync + 'static>,
}

struct PendingReply {
    command: String,
    sender: oneshot::Sender<Reply>,
}

struct PendingRequest<'a> {
    pending: &'a Mutex<HashMap<String, PendingReply>>,
    id: &'a str,
}
impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(self.id);
    }
}

fn request_failure(id: &str, source: anyhow::Error, may_have_been_sent: bool) -> anyhow::Error {
    if source.is::<CommandError>() {
        // An explicit native response is different from a lost transport ACK.
        source
    } else {
        RequestError {
            request_id: id.to_owned(),
            may_have_been_sent,
            source: source.into(),
        }
        .into()
    }
}
type Reply = Result<Value>;

/// OMP's bundled extension registers before ready. Keep its announcement
/// separate from replay frames, which a mode handoff deliberately discards.
pub(super) struct OmpStartup {
    pub controls: Value,
    pub account: oneshot::Receiver<Value>,
}

pub struct Transport {
    pub process: Arc<ManagedProcess>,
    pending: Mutex<HashMap<String, PendingReply>>,
    sequence: AtomicU64,
    closed: AtomicBool,
    exited: AtomicBool,
    ready: watch::Sender<Option<std::result::Result<Value, StartupError>>>,
    cancel: CancellationToken,
    timeout: Duration,
    host_tools: Mutex<Weak<super::host_tools::Router>>,
    child_messages: OnceLock<bool>,
    omp_startup: Mutex<Option<OmpStartup>>,
}
impl Transport {
    pub async fn spawn(
        spec: CommandSpec,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(Arc<Self>, mpsc::Receiver<Value>)> {
        Self::spawn_session(spec, timeout, cancel, None).await
    }

    pub(super) async fn spawn_session(
        spec: CommandSpec,
        timeout: Duration,
        cancel: CancellationToken,
        extension: Option<String>,
    ) -> Result<(Arc<Self>, mpsc::Receiver<Value>)> {
        if cancel.is_cancelled() {
            bail!("JSONL provider startup cancelled");
        }
        let (process, stdout) = ManagedProcess::spawn(spec).await?;
        let (ready, _) = watch::channel(None);
        let transport = Arc::new(Self {
            process,
            pending: Mutex::new(HashMap::new()),
            sequence: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            ready,
            cancel,
            timeout,
            host_tools: Mutex::new(Weak::new()),
            child_messages: OnceLock::new(),
            omp_startup: Mutex::new(None),
        });
        // Cancellation means "stop the process", never "discard its output": the
        // reader drains stdout to EOF and the event queue delivers every accepted
        // frame, then the waiter's terminal process_exit.
        let (events, receiver) = super::event_queue::channel(Arc::downgrade(&transport));
        let reader = transport.clone();
        let exit_events = events.clone();
        let stop_reading = CancellationToken::new();
        let reader_stop = stop_reading.clone();
        let (reader_done, mut drained) = oneshot::channel::<Option<String>>();
        tokio::spawn(async move {
            let mut input = LineReader::new(stdout);
            let mut decoder = Decoder::default();
            let mut account_reply: Option<oneshot::Sender<Value>> = None;
            let mut announced = false;
            loop {
                let result = tokio::select! {
                    _ = reader_stop.cancelled() => break,
                    result = input.next_line() => result,
                };
                match result {
                    Ok(false) => break,
                    Err(error) => {
                        reader.closed.store(true, Ordering::Release);
                        drop(input);
                        // A crashing provider can close stdout before the supervisor
                        // observes its exit. Do not replace its native status with
                        // our own termination signal or expose the partial payload.
                        let (message, stop) = if matches!(error, LineError::Unterminated) {
                            match tokio::time::timeout(STDOUT_DRAIN_GRACE, reader.process.wait_status()).await {
                                Ok(Ok(status)) => (format!("Pi/OMP exited mid-message ({status}); the incomplete output was discarded."), false),
                                Ok(Err(_)) => ("Pi/OMP output closed mid-message; process exit status unavailable.".into(), true),
                                Err(_) => ("Pi/OMP output closed mid-message without a timely exit status; stopping the provider.".into(), true),
                            }
                        } else {
                            (
                                format!("Invalid JSONL provider stdout frame: {error}"),
                                true,
                            )
                        };
                        reader.fail(&message);
                        reader.finish_startup(|| Err(StartupError::Transport(message.clone())));
                        let _ = reader_done.send(Some(message));
                        if stop {
                            let _ = reader.process.terminate(Duration::from_secs(2)).await;
                        }
                        return;
                    }
                    Ok(true) => {}
                }
                let line = input.line();
                let decoded = if line.iter().all(u8::is_ascii_whitespace) {
                    Ok(None)
                } else {
                    decoder.decode(line)
                };
                input.clear_line();
                match decoded {
                    Ok(Some(mut frame)) => {
                        if (!announced || account_reply.is_some())
                            && frame["type"] == "extension_ui_request"
                            && frame["method"] == "notify"
                            && let Some(key) = extension.as_deref()
                            && let Some(payload) = frame["message"]
                                .as_str()
                                .and_then(|text| text.strip_prefix("PSESS_COMMAND_RESULT "))
                            && payload.contains(key)
                            && let Ok(value) = serde_json::from_str::<Value>(payload)
                            && value["requestId"] == key
                        {
                            if !announced && value["controls"].is_object() {
                                announced = true;
                                let (send, account) = oneshot::channel();
                                account_reply = Some(send);
                                *reader.omp_startup.lock().unwrap() = Some(OmpStartup {
                                    controls: value,
                                    account,
                                });
                            } else if value.get("result").is_some()
                                && let Some(reply) = account_reply.take()
                            {
                                let _ = reply.send(value);
                            }
                            continue;
                        }
                        if frame["type"] == "psess_omp_child" {
                            let Some(key) = extension.as_deref() else {
                                continue;
                            };
                            if frame["key"] != key {
                                continue;
                            }
                            if frame["ready"] == true {
                                reader.child_messages.get_or_init(|| true);
                                continue;
                            }
                            if reader.child_messages.get() != Some(&true) {
                                continue;
                            }
                            // Only a completed child message can enter the normal
                            // event FIFO, never an arbitrary embedded RPC frame.
                            frame["type"] = json!("subagent_event");
                            frame.as_object_mut().unwrap().remove("key");
                        }
                        if frame["type"] == "subagent_event"
                            && frame["payload"]["event"]["type"] != "message_end"
                        {
                            // Native fallback: do not spill unused cumulative
                            // child snapshots behind a slow transcript consumer.
                            continue;
                        }
                        if frame["type"] == "ready" {
                            reader.finish_startup(|| Ok(frame.clone()));
                        } else if frame["type"] == "notice"
                            && frame["level"] == "error"
                            && frame["source"] == "session-model-restore"
                            && let Some(detail) =
                                frame["message"].as_str().filter(|s| !s.is_empty())
                        {
                            // OMP emits this stdout frame and exits without `ready`.
                            // Keep it ahead of generic exit/stderr shutdown evidence.
                            reader.finish_startup(|| {
                                Err(StartupError::SavedModel(SavedModelUnavailable {
                                    detail: detail.to_owned(),
                                }))
                            });
                        }
                        // Control receipts fence the preceding queue, turn and child
                        // frames. In particular a steer may be read before its ACK.
                        if frame["type"] == "response"
                            && matches!(
                                frame["command"].as_str(),
                                Some(
                                    "abort_and_restore_queue"
                                        | "steer"
                                        | "get_subagents"
                                        | "cancel_subagent"
                                        | "btw"
                                        | "btw_cancel"
                                )
                            )
                            && frame["success"] == true
                        {
                            if events.send(frame).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if frame["type"] == "response"
                            && let Some(reply) = reader.take_reply(&frame)
                        {
                            let result = if frame["success"] == true {
                                // A synchronous local command has no prompt_result. Queue its
                                // completion behind command_output, never on the racing ACK task.
                                if frame["command"] == "prompt"
                                    && frame["data"]["agentInvoked"] == false
                                    && events
                                        .send(json!({"type":"prompt_result","id":frame["id"],
                                        "agentInvoked":false,"status":"completed"}))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                                Ok(frame
                                    .get_mut("data")
                                    .map(Value::take)
                                    .unwrap_or(Value::Null))
                            } else {
                                Err(CommandError(
                                    frame["error"]
                                        .as_str()
                                        .unwrap_or("JSONL request failed")
                                        .to_string(),
                                )
                                .into())
                            };
                            let _ = reply.send(result);
                        } else {
                            let router = reader.host_tools.lock().unwrap().upgrade();
                            if router.is_some_and(|router| router.handle(&frame)) {
                                continue;
                            }
                            // The spool never waits for the consumer, so this push is
                            // bounded; abandoning it could drop an accepted frame.
                            if events.send(frame).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error, "Ignoring invalid JSONL provider frame"),
                }
            }
            let _ = reader_done.send(None);
        });
        let waiter = transport.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                result = waiter.process.wait() => result,
                _ = waiter.cancel.cancelled() => {
                    let _ = waiter.process.terminate(Duration::from_secs(2)).await;
                    waiter.process.wait().await
                }
            };
            waiter.exited.store(true, Ordering::Release);
            let message = format!(
                "JSONL process exited: {result:?}\n{}",
                waiter.process.stderr_tail()
            );
            // Replies and events written before exit stay ahead of the terminal
            // frame; pending requests may still resolve from that drained output.
            let drained = match tokio::time::timeout(STDOUT_DRAIN_GRACE, &mut drained).await {
                Ok(result) => result,
                Err(_) => {
                    stop_reading.cancel();
                    drained.await
                }
            };
            let message = drained.ok().flatten().unwrap_or(message);
            waiter.finish_startup(|| Err(StartupError::Transport(message.clone())));
            waiter.fail(&message);
            let _ = exit_events
                .send(json!({"type":"process_exit","error":message}))
                .await;
        });
        Ok((transport, receiver))
    }
    /// Freeze this process's route before subscribing. A late extension
    /// announcement must not duplicate messages already sent by native events.
    pub(super) fn use_child_messages(&self) -> bool {
        *self.child_messages.get_or_init(|| false)
    }

    pub(super) fn take_omp_startup(&self) -> Option<OmpStartup> {
        self.omp_startup.lock().unwrap().take()
    }

    pub(super) fn set_host_tools(&self, router: Weak<super::host_tools::Router>) {
        *self.host_tools.lock().unwrap() = router;
    }
    pub(super) fn event_queue_failed(&self, message: &str) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        tracing::error!(%message, "Provider output spool failed");
        self.fail(message);
        let process = self.process.clone();
        tokio::spawn(async move {
            let _ = process.terminate(Duration::from_secs(2)).await;
        });
    }
    fn fail(&self, error: &str) {
        for (_, reply) in self.pending.lock().unwrap().drain() {
            let _ = reply.sender.send(Err(anyhow!(error.to_owned())));
        }
    }
    fn finish_startup(&self, outcome: impl FnOnce() -> std::result::Result<Value, StartupError>) {
        self.ready.send_if_modified(|ready| {
            if ready.is_some() {
                return false;
            }
            *ready = Some(outcome());
            true
        });
    }
    pub fn is_running(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && !self.exited.load(Ordering::Acquire)
            && !self.cancel.is_cancelled()
    }
    pub async fn negotiate(&self, timeout: Duration) -> Result<()> {
        let mut ready = self.ready.subscribe();
        let frame = tokio::time::timeout(timeout, async {
            loop {
                if let Some(frame) = ready.borrow().clone() {
                    return frame.map_err(|error| match error {
                        StartupError::SavedModel(error) => error.into(),
                        StartupError::Transport(message) => anyhow::Error::msg(message),
                    });
                }
                tokio::select! {
                    _ = self.cancel.cancelled() => bail!("OMP startup cancelled"),
                    result = ready.changed() => result.map_err(|_| anyhow!("OMP ready channel closed"))?,
                }
            }
        }).await.map_err(|_| anyhow!("Timed out waiting for OMP to become ready"))??;
        if frame["supportedProtocolVersions"]
            .as_array()
            .is_some_and(|v| v.contains(&json!(2)))
            && frame["maxFrameBytes"] == MAX_FRAME
            && frame["maxReassembledFrameBytes"] == MAX_REASSEMBLED
        {
            let reply = self
                .request(json!({"type":"negotiate_protocol","protocolVersion":2}))
                .await?;
            if reply["protocolVersion"] != 2 {
                bail!("OMP did not accept RPC protocol v2");
            }
        }
        Ok(())
    }
    pub async fn request(&self, command: Value) -> Result<Value> {
        self.request_with_timeout(command, Some(self.timeout))
            .await
            .map(|(_, value)| value)
    }
    pub async fn request_with_timeout(
        &self,
        command: Value,
        timeout: Option<Duration>,
    ) -> Result<(String, Value)> {
        self.request_admitted(command, timeout, None).await
    }

    /// Release the caller's admission gate after the complete frame is written,
    /// before waiting for a command that itself may need operator input.
    pub(super) async fn request_admitted(
        &self,
        command: Value,
        timeout: Option<Duration>,
        admission: Option<tokio::sync::MutexGuard<'_, ()>>,
    ) -> Result<(String, Value)> {
        let id = format!("req_{}", self.sequence.fetch_add(1, Ordering::Relaxed));
        self.request_with_id(
            id,
            command,
            timeout,
            admission.map(|guard| move || drop(guard)),
        )
        .await
    }

    /// Foreground prompts use their turn UUID so results can be correlated
    /// before the acknowledgement task runs. Other requests use `req_N`.
    pub(super) async fn request_with_id(
        &self,
        id: String,
        mut command: Value,
        timeout: Option<Duration>,
        admission: Option<impl FnOnce()>,
    ) -> Result<(String, Value)> {
        let started = Instant::now();
        let deadline = timeout
            .map(|timeout| {
                started.checked_add(timeout).ok_or_else(|| {
                    request_failure(
                        &id,
                        anyhow!("JSONL request deadline exceeds clock range"),
                        false,
                    )
                })
            })
            .transpose()?;
        command["id"] = json!(id);
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if self.closed.load(Ordering::Acquire) || self.exited.load(Ordering::Acquire) {
                return Err(request_failure(
                    &id,
                    anyhow!("JSONL provider process is closed"),
                    false,
                ));
            }
            // Exit drains this same map after setting exited; never install a
            // waiter behind that drain.
            pending.insert(
                id.clone(),
                PendingReply {
                    command: command["type"].as_str().unwrap_or_default().to_owned(),
                    sender,
                },
            );
        }
        let pending = PendingRequest {
            pending: &self.pending,
            id: &id,
        };
        let result = async {
            let write_deadline = deadline.or_else(|| {
                admission.as_ref().and_then(|_| started.checked_add(self.timeout))
            });
            self.send_with_deadline(&command, write_deadline)
                .await
                .map_err(|error| {
                    let attempted = error.downcast_ref::<WriteError>()
                        .is_none_or(|error| error.attempted);
                    request_failure(&id, error, attempted)
                })?;
            if let Some(admitted) = admission {
                admitted();
            }
            let result = tokio::select! {
                biased;
                result = receiver => result.unwrap_or_else(|_| Err(anyhow!("JSONL request channel closed"))),
                _ = self.cancel.cancelled() => Err(anyhow!("JSONL request cancelled")),
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => Err(anyhow!("JSONL request timed out phase={}\n{}", command["type"], self.process.stderr_tail())),
            };
            result.map_err(|error| request_failure(&id, error, true))
        }.await;
        drop(pending);
        result.map(|value| (id, value))
    }
    pub(super) fn take_reply(&self, frame: &Value) -> Option<oneshot::Sender<Reply>> {
        let id = frame["id"].as_str()?;
        let mut pending = self.pending.lock().unwrap();
        // Some Pi responses omit the command. An explicit mismatch cannot
        // acknowledge this request, even if the id happens to match.
        if let Some(command) = frame.get("command")
            && command.as_str() != Some(pending.get(id)?.command.as_str())
        {
            return None;
        }
        pending.remove(id).map(|reply| reply.sender)
    }

    pub async fn stop_work(&self, command: Value) -> Result<Value> {
        if self.exited.load(Ordering::Acquire) {
            return Ok(Value::Null);
        }
        let result = self.request(command).await;
        if self.exited.load(Ordering::Acquire) {
            Ok(Value::Null)
        } else {
            result
        }
    }
    pub async fn send(&self, value: &Value) -> Result<()> {
        self.send_with_deadline(value, None).await
    }
    async fn send_with_deadline(&self, value: &Value, deadline: Option<Instant>) -> Result<()> {
        if self.closed.load(Ordering::Acquire) || self.exited.load(Ordering::Acquire) {
            return Err(WriteError {
                attempted: false,
                written: 0,
                total: 0,
                source: std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "JSONL process is closed",
                ),
            }
            .into());
        }
        match self
            .process
            .write_json_with_deadline(value, deadline, &self.cancel)
            .await
        {
            Ok(()) => Ok(()),
            Err(error)
                if error
                    .downcast_ref::<WriteError>()
                    .is_some_and(|error| !error.attempted) =>
            {
                // Waiting for another writer is not an attempted mutation and
                // cannot justify killing that writer's healthy process.
                Err(error)
            }
            Err(error) => {
                self.closed.store(true, Ordering::Release);
                self.fail(&error.to_string());
                self.cancel.cancel();
                // The partial-write guard and process supervisor own cleanup;
                // waiting here would extend the caller's absolute RPC deadline.
                Err(error)
            }
        }
    }
    /// On EOF, OMP flushes the journal, finishes copying local:// spills and
    /// releases the writer lease. A forced stop is not proof of persistence.
    pub(super) async fn finish_omp(&self) -> Result<()> {
        self.process.close_stdin().await?;
        match tokio::time::timeout(self.timeout, self.process.wait()).await {
            Ok(Ok(0)) => Ok(()),
            Ok(Ok(code)) => bail!("OMP failed to save the session (exit {code})"),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                self.close().await?;
                bail!("OMP did not finish saving the session in time")
            }
        }
    }

    pub async fn close(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.fail("JSONL provider session is closed");
        self.cancel.cancel();
        self.process.close_stdin().await.ok();
        self.process.terminate(Duration::from_secs(2)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mid_request_exit_preserves_the_provider_status_not_the_partial_reply() {
        #[cfg(unix)]
        let (program, args) = (
            "/bin/sh",
            vec![
                "-c",
                r#"read -r request; printf '%s\n' '{"type":"row"}'; printf '%s' '{"type":"response","id":"req_1","data":"private'; exec 1>&-; sleep 0.1; exit 23"#,
            ],
        );
        #[cfg(windows)]
        let (program, args) = (
            "powershell.exe",
            vec![
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                r#"$null = [Console]::ReadLine(); [Console]::WriteLine('{"type":"row"}'); [Console]::Write('{"type":"response","id":"req_1","data":"private'); exit 23"#,
            ],
        );
        let (transport, mut events) = Transport::spawn(
            CommandSpec {
                program: program.into(),
                args: args.into_iter().map(String::from).collect(),
                cwd: None,
                env: Default::default(),
                clear_env: false,
            },
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let error = transport
            .request(json!({"type":"get_state"}))
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<RequestError>()
                .unwrap()
                .may_have_been_sent
        );
        let expected = transport.process.wait_status().await.unwrap();
        assert_eq!(expected.code(), Some(23));
        assert_eq!(events.recv().await.unwrap()["type"], "row");
        let terminal = events.recv().await.unwrap();
        assert_eq!(terminal["type"], "process_exit");
        let diagnostic = terminal["error"].as_str().unwrap();
        assert!(diagnostic.contains(&expected.to_string()));
        assert!(error.to_string().contains(diagnostic));
        assert!(!diagnostic.contains("private"));
        assert!(events.recv().await.is_none());
    }

    #[tokio::test]
    async fn legacy_large_then_small_lines_preserve_payloads() {
        let expected = json!({"type":"message_update","text":"a€".repeat(MAX_FRAME)});
        let mut input = serde_json::to_vec(&expected).unwrap();
        input.extend_from_slice(b"\n{\"type\":\"small\",\"data\":[null,42,\"ok\"]}\n");
        let mut input = LineReader::new(input.as_slice());
        let mut decoder = Decoder::default();
        assert!(input.next_line().await.unwrap());
        assert_eq!(decoder.decode(input.line()).unwrap(), Some(expected));
        assert!(input.next_line().await.unwrap());
        assert_eq!(
            decoder.decode(input.line()).unwrap(),
            Some(json!({"type":"small","data":[null,42,"ok"]}))
        );
    }

    #[test]
    fn noncanonical_and_oversized_base64_reset_pending_assembly() {
        let expected = json!({"type":"message_update","text":"x".repeat(MAX_FRAME)});
        let frames = chunks(&expected);
        let decoded_oversize = STANDARD.encode(vec![b'x'; 256 * 1024 + 1]);
        assert_eq!(decoded_oversize.len(), 349528);
        let invalid = [
            "Zg".to_owned(),
            "Zg=".to_owned(),
            "Zg===".to_owned(),
            "Zh==".to_owned(),
            "Zm9=".to_owned(),
            "Z g==".to_owned(),
            String::new(),
            decoded_oversize,
            "A".repeat(349532),
        ];
        let mut decoder = Decoder::default();
        for data in invalid {
            assert!(decoder.decode(&frames[0]).unwrap().is_none());
            let mut frame: Value = serde_json::from_slice(&frames[1]).unwrap();
            frame["data"] = json!(data);
            let error = decoder
                .decode(&serde_json::to_vec(&frame).unwrap())
                .unwrap_err();
            assert_eq!(error.to_string(), "invalid-base64");
            assert!(decoder.assembly.is_none());
            assert_eq!(
                decoder.decode(&frames[1]).unwrap_err().to_string(),
                "out-of-order-chunk"
            );
        }
        for frame in &frames[..frames.len() - 1] {
            assert!(decoder.decode(frame).unwrap().is_none());
        }
        assert_eq!(
            decoder.decode(frames.last().unwrap()).unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn invalid_chunk_bounds_and_metadata_reset_pending_assembly() {
        let expected = json!({"type":"message_update","text":"x".repeat(MAX_FRAME)});
        let frames = chunks(&expected);
        let invalid = [
            ("count", json!(1), "invalid-chunk"),
            ("count", json!(257), "invalid-chunk"),
            ("byteLength", json!(MAX_FRAME - 1), "invalid-chunk"),
            ("byteLength", json!(MAX_REASSEMBLED + 1), "invalid-chunk"),
            ("index", json!(frames.len()), "invalid-chunk"),
            ("chunkId", json!("different"), "out-of-order-chunk"),
            ("count", json!(frames.len() + 1), "out-of-order-chunk"),
            ("byteLength", json!(MAX_FRAME + 100), "out-of-order-chunk"),
        ];
        let mut decoder = Decoder::default();
        for (field, value, message) in invalid {
            assert!(decoder.decode(&frames[0]).unwrap().is_none());
            let mut frame: Value = serde_json::from_slice(&frames[1]).unwrap();
            frame[field] = value;
            assert_eq!(
                decoder
                    .decode(&serde_json::to_vec(&frame).unwrap())
                    .unwrap_err()
                    .to_string(),
                message
            );
            assert!(decoder.assembly.is_none());
        }
        for frame in &frames[..frames.len() - 1] {
            assert!(decoder.decode(frame).unwrap().is_none());
        }
        assert_eq!(
            decoder.decode(frames.last().unwrap()).unwrap(),
            Some(expected)
        );
    }

    fn chunks(value: &Value) -> Vec<Vec<u8>> {
        let bytes = serde_json::to_vec(value).unwrap();
        let count = bytes.len().div_ceil(256 * 1024);
        bytes.chunks(256*1024).enumerate().map(|(index,part)|serde_json::to_vec(&json!({"type":"rpc_chunk","chunkId":"fixture","index":index,"count":count,"byteLength":bytes.len(),"data":STANDARD.encode(part)})).unwrap()).collect()
    }

    #[test]
    fn reassembles_large_native_frames_across_utf8_boundaries() {
        let expected = json!({"type":"response","id":"req_41","success":true,"data":{"text":"a€".repeat(MAX_FRAME/3)}});
        let frames = chunks(&expected);
        let mut decoder = Decoder::default();
        for frame in &frames[..frames.len() - 1] {
            assert!(decoder.decode(frame).unwrap().is_none());
        }
        assert_eq!(
            decoder.decode(frames.last().unwrap()).unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn nonchunk_frames_and_malformed_json_do_not_discard_pending_assembly() {
        let expected = json!({"type":"message_update","text":"x".repeat(MAX_FRAME)});
        let frames = chunks(&expected);
        let mut decoder = Decoder::default();
        assert!(decoder.decode(&frames[0]).unwrap().is_none());
        assert!(decoder.decode(b"{broken").is_err());
        assert_eq!(
            decoder.decode(b"{\"type\":\"ready\"}").unwrap(),
            Some(json!({"type":"ready"}))
        );
        for frame in &frames[1..frames.len() - 1] {
            assert!(decoder.decode(frame).unwrap().is_none());
        }
        assert_eq!(
            decoder.decode(frames.last().unwrap()).unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn invalid_sequence_resets_assembly_without_poisoning_next_message() {
        let expected =
            json!({"type":"response","id":"req_2","success":true,"data":"x".repeat(MAX_FRAME)});
        let frames = chunks(&expected);
        let mut decoder = Decoder::default();
        assert!(decoder.decode(&frames[1]).is_err());
        assert!(decoder.decode(&frames[0]).unwrap().is_none());
        assert!(decoder.decode(&frames[2]).is_err());
        for frame in &frames[..frames.len() - 1] {
            assert!(decoder.decode(frame).unwrap().is_none());
        }
        assert_eq!(
            decoder.decode(frames.last().unwrap()).unwrap(),
            Some(expected)
        );
    }
}

#[cfg(all(test, unix))]
mod request_tests {
    use super::*;

    async fn fixture(script: &str) -> (Arc<Transport>, mpsc::Receiver<Value>) {
        Transport::spawn(
            CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: Default::default(),
                clear_env: false,
            },
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn omp_startup_preserves_typed_missing_saved_model_notice_through_exit() {
        let (transport, _events) = fixture(
            r#"printf '%s\n' '{"type":"notice","level":"error","source":"session-model-restore","message":"Could not restore model old/gone"}'; exit 1"#,
        )
        .await;
        let error = transport
            .negotiate(Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(error.is::<SavedModelUnavailable>());
        assert!(error.to_string().contains("old/gone"));
        assert!(
            error
                .to_string()
                .contains("Select an available model to continue this same session")
        );
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn omp_startup_only_classifies_the_exact_pre_ready_error_notice() {
        for notice in [
            json!({"type":"notice","level":"error","source":"extension","message":"Could not restore model old/gone"}),
            json!({"type":"notice","level":"warning","source":"session-model-restore","message":"Could not restore model old/gone"}),
            json!({"type":"notice","level":"error","source":"session-model-restore"}),
        ] {
            let script = format!("printf '%s\\n' '{notice}'; exit 1");
            let (transport, _events) = fixture(&script).await;
            let error = transport
                .negotiate(Duration::from_secs(2))
                .await
                .unwrap_err();
            assert!(!error.is::<SavedModelUnavailable>());
            assert!(error.to_string().contains("JSONL process exited"));
            transport.close().await.unwrap();
        }

        let (transport, _events) = fixture(
            r#"printf '%s\n' '{"type":"ready"}' '{"type":"notice","level":"error","source":"session-model-restore","message":"Could not restore a switched session model"}'"#,
        )
        .await;
        transport.negotiate(Duration::from_secs(2)).await.unwrap();
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn successful_native_replies_preserve_missing_null_and_all_data_types() {
        let (transport, _events) = fixture("cat").await;
        assert_eq!(
            transport
                .request(json!({"type":"response","success":true}))
                .await
                .unwrap(),
            Value::Null
        );
        let values = [
            Value::Null,
            json!(false),
            json!(42),
            json!(-1.5),
            json!("hello €"),
            json!([null, true, {"text":"nested"}]),
            json!({"text":"a€".repeat(MAX_FRAME), "nested":{"values":[1,2,3]}}),
            json!({"small":"after the large legacy reply"}),
        ];
        for expected in values {
            let reply = transport
                .request(json!({
                    "type":"response","success":true,"data":expected,
                }))
                .await
                .unwrap();
            assert_eq!(reply, expected);
        }
        assert!(transport.pending.lock().unwrap().is_empty());
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn unmatched_responses_and_matching_id_events_keep_complete_frames() {
        let (transport, mut events) = fixture(
            "IFS= read -r first; \
             printf '%s\\n' \
             '{\"type\":\"message_update\",\"id\":\"req_1\",\"success\":true,\"data\":{\"text\":\"event\"}}' \
             '{\"type\":\"response\",\"id\":\"unknown\",\"success\":true,\"data\":[null,{\"text\":\"unsolicited\"}]}' \
             '{\"type\":\"response\",\"id\":\"unknown\",\"success\":false,\"error\":\"unmatched rejection\",\"data\":{\"detail\":42}}' \
             '{\"type\":\"response\",\"id\":\"req_1\",\"success\":true,\"data\":{\"reply\":true}}'; \
             cat >/dev/null"
        ).await;
        assert_eq!(
            transport
                .request(json!({"type":"get_state"}))
                .await
                .unwrap(),
            json!({"reply":true})
        );
        assert_eq!(
            next(&mut events).await.unwrap(),
            json!({
                "type":"message_update","id":"req_1","success":true,"data":{"text":"event"},
            })
        );
        assert_eq!(
            next(&mut events).await.unwrap(),
            json!({
                "type":"response","id":"unknown","success":true,"data":[null,{"text":"unsolicited"}],
            })
        );
        assert_eq!(
            next(&mut events).await.unwrap(),
            json!({
                "type":"response","id":"unknown","success":false,
                "error":"unmatched rejection","data":{"detail":42},
            })
        );
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn request_deadline_includes_blocked_stdin_and_cleans_waiter() {
        let (transport, _events) = fixture("sleep 30").await;
        let command = json!({"type":"prompt", "text":"x".repeat(2 * 1024 * 1024)});
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            transport.request_with_timeout(command, Some(Duration::from_millis(300))),
        )
        .await
        .expect("the deadline must include a full stdin pipe")
        .unwrap_err();
        let error = error.downcast_ref::<RequestError>().unwrap();
        assert!(error.may_have_been_sent);
        assert_eq!(error.request_id, "req_1");
        assert!(transport.pending.lock().unwrap().is_empty());
        tokio::time::timeout(Duration::from_secs(3), transport.process.wait())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn dropping_request_removes_waiter_without_breaking_next_native_reply() {
        let (transport, mut events) = fixture(
            "IFS= read -r first; printf '{\"type\":\"input_seen\"}\\n'; \
             IFS= read -r second; printf '{\"type\":\"response\",\"id\":\"req_2\",\"success\":true,\"data\":{\"value\":42}}\\n'; \
             cat >/dev/null"
        ).await;
        let owner = transport.clone();
        let request = tokio::spawn(async move {
            owner
                .request_with_timeout(json!({"type":"prompt"}), None)
                .await
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), events.recv())
                .await
                .unwrap()
                .unwrap()["type"],
            "input_seen"
        );
        assert_eq!(transport.pending.lock().unwrap().len(), 1);
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(transport.pending.lock().unwrap().is_empty());
        assert_eq!(
            transport
                .request(json!({"type":"get_state"}))
                .await
                .unwrap(),
            json!({"value":42})
        );
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn native_rejection_is_distinct_from_transport_outcome_unknown() {
        let (transport, _events) = fixture(
            "IFS= read -r first; printf '{\"type\":\"response\",\"id\":\"req_1\",\"success\":false,\"error\":\"denied\"}\\n'; cat >/dev/null"
        ).await;
        let error = transport
            .request(json!({"type":"prompt"}))
            .await
            .unwrap_err();
        assert_eq!(error.downcast_ref::<CommandError>().unwrap().0, "denied");
        assert!(error.downcast_ref::<RequestError>().is_none());
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_request_before_io_is_not_delivery_ambiguity() {
        let (transport, _events) = fixture("sleep 30").await;
        transport.cancel.cancel();
        let error = transport
            .request(json!({"type":"prompt"}))
            .await
            .unwrap_err();
        assert!(
            !error
                .downcast_ref::<RequestError>()
                .unwrap()
                .may_have_been_sent
        );
        assert!(transport.pending.lock().unwrap().is_empty());
        tokio::time::timeout(Duration::from_secs(3), transport.process.wait())
            .await
            .unwrap()
            .unwrap();
    }

    async fn next(events: &mut mpsc::Receiver<Value>) -> Option<Value> {
        tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("event delivery must not stall")
    }

    #[tokio::test]
    async fn stdin_failure_cancellation_delivers_spooled_output_then_process_exit() {
        let (transport, mut events) = fixture(
            "exec 0<&-; printf '{\"type\":\"stdin_closed\"}\\n'; i=0; \
             while [ $i -lt 64 ]; do printf '{\"type\":\"tail\",\"index\":%d}\\n' $i; i=$((i+1)); done; \
             sleep 30"
        ).await;
        assert_eq!(next(&mut events).await.unwrap()["type"], "stdin_closed");
        // Nobody consumes while the reader accepts the tail into the spool.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let error = transport
            .request(json!({"type":"prompt"}))
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<RequestError>()
                .unwrap()
                .may_have_been_sent
        );
        assert!(transport.cancel.is_cancelled());
        let mut tail = 0;
        let terminal = loop {
            let event = next(&mut events)
                .await
                .expect("the stream must not end before process_exit");
            if event["type"] != "tail" {
                break event;
            }
            assert_eq!(event["index"], tail);
            tail += 1;
        };
        assert_eq!(tail, 64);
        assert_eq!(terminal["type"], "process_exit");
        assert!(next(&mut events).await.is_none());
    }

    #[tokio::test]
    async fn truncated_stdout_preserves_accepted_rows_and_the_terminal_protocol_error() {
        let (transport, mut events) =
            fixture(r#"printf '%s\n' '{"type":"row","index":1}'; printf '%s' '{"type":"ready"}'"#)
                .await;
        let error = transport
            .negotiate(Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            transport.process.wait_status().await.unwrap().code(),
            Some(0)
        );
        assert_eq!(next(&mut events).await.unwrap()["index"], 1);
        let terminal = next(&mut events).await.unwrap();
        assert_eq!(terminal["type"], "process_exit");
        assert_eq!(terminal["error"], error.to_string());
        assert!(next(&mut events).await.is_none());
    }

    #[tokio::test]
    async fn partial_stdout_closed_by_a_live_provider_does_not_stall_the_session() {
        let (transport, mut events) = fixture("printf partial; exec 1>&-; exec sleep 30").await;
        let error = transport
            .negotiate(Duration::from_secs(8))
            .await
            .unwrap_err();
        let terminal = next(&mut events).await.unwrap();
        assert_eq!(terminal["type"], "process_exit");
        assert_eq!(terminal["error"], error.to_string());
        assert!(next(&mut events).await.is_none());
    }

    #[tokio::test]
    async fn frames_written_before_natural_exit_precede_process_exit() {
        let (_transport, mut events) = fixture(
            "i=0; while [ $i -lt 200 ]; do printf '{\"type\":\"row\",\"index\":%d}\\n' $i; i=$((i+1)); done"
        ).await;
        for index in 0..200 {
            let event = next(&mut events).await.unwrap();
            assert_eq!(
                (event["type"].as_str(), event["index"].as_u64()),
                (Some("row"), Some(index))
            );
        }
        assert_eq!(next(&mut events).await.unwrap()["type"], "process_exit");
        assert!(next(&mut events).await.is_none());
    }
}
